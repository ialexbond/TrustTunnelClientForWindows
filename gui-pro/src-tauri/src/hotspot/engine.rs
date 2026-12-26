//! The worker's logic. Everything it may do to the world goes through `Ports`, so the tests give it
//! a fake Windows and the order of steps is proven without touching one.
//!
//! The order that matters (D-21): the restore record is on disk before the first change of Windows,
//! and it is deleted only after the restore was read back from Windows and found right. After a
//! Windows call that ran out of time, the state is read again before anything is decided: the
//! state, not the outcome of the call, says what happened.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::adapters::{AdapterIds, Readings};
use super::codes::{ErrCode, TsWord};
use super::guard::{GuardFacts, GuardWord};
use super::lines::{self, Call, How, Rest};
use super::machine::{decide, guard_doubt, Doubt, Step};
use super::record::{plan_restore, Loaded, Record, Restore, Stage, Watch};
use super::verify::{Bytes, PathMeter};
use super::{Msg, Notice, Reason, Shared, Support, ViewData, SHARING_OFFERED};
use crate::commands::vpn::VpnStatus;

/// The one limit of a start: used by the call and by every wait for its result, so the engine can
/// never give up earlier than the operation.
pub(crate) const START_LIMIT: Duration = Duration::from_secs(15);
/// The same for a stop.
pub(crate) const STOP_LIMIT: Duration = Duration::from_secs(10);
/// How often the state is read while a wanted state is awaited.
const POLL: Duration = Duration::from_millis(250);
/// How long a sweep waits for the process that wrote the record to end.
pub(crate) const OWNER_LIMIT: Duration = Duration::from_secs(30);
/// How long a sweep goes on trying to read the record: another program can hold the file for a
/// moment. The start of the app waits for it. After that only the next move of a hotspot reads it
/// again: hours later one may be off because its user wants it off.
const RECORD_LIMIT: Duration = Duration::from_secs(5);
/// How long the forwarding flags may trail the hotspot state. They belong to another Windows
/// service, so the first `on` can be read before they follow. On a real PC they came within 0.3 s.
pub(crate) const FLAGS_SETTLE: Duration = Duration::from_secs(5);
/// How often a missing profile of the earlier connection is looked for again.
const PRIOR_RETRY: Duration = Duration::from_secs(1);
/// How often a running sharing looks at the VPN and at the hotspot.
const TICK: Duration = Duration::from_secs(1);
/// How long after an adapter event the hotspot is looked at. Events come in bursts, and the devices
/// of a hotspot go past the VPN until it is seen.
pub(crate) const LOOK_DELAY: Duration = Duration::from_millis(250);
/// How often a look that got no clear answer is tried before it waits for the next event, how often one
/// that found no hotspot (Windows may raise its flag behind the last event), and how long until the next.
const LOOK_TRIES: u8 = 10;
const LOOK_TRIES_WITHOUT: u8 = 4;
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// How long a hotspot is on before it is moved to the VPN: Windows may still be at its start.
const MOVE_DELAY: Duration = Duration::from_secs(1);
/// The moves of one period that may fail, and the wait between them. Each one costs the devices their
/// Wi-Fi for some seconds.
const MOVES: u8 = 3;
const MOVE_AGAIN: Duration = Duration::from_secs(10);
/// A sharing that lasted this long was no failed move, whatever ended it.
const LASTED: Duration = Duration::from_secs(60);
/// A hotspot that goes off right after its start twice within this time is no wish of its user: that is
/// how this computer answers the start.
const OFF_AGAIN: Duration = Duration::from_secs(600);
/// How long a connection has to be missing, with no other in its place, before it counts as gone: when a
/// cable is unplugged, the Wi-Fi of the computer needs some seconds.
const GONE_FOR: Duration = Duration::from_secs(5);
/// How long Windows may take to list the connection of a new tunnel.
const PROFILE_LIMIT: Duration = Duration::from_secs(20);
/// How long a hotspot without a Kill Switch waits off for the VPN while this computer is online. After
/// that its devices go on without it, as this computer does (D-19).
const AWAY_LIMIT: Duration = Duration::from_secs(30);
/// When a restore that did not work is tried again: after this, and then each time after twice as
/// long, at most `STUCK_LONGEST`.
const STUCK_AGAIN: Duration = Duration::from_secs(5);
const STUCK_LONGEST: Duration = Duration::from_secs(600);
/// So many of these tries Windows may refuse. One that failed for want of a network does not count: the
/// next follows after this at the latest, because nothing says when the internet behind a router is back.
const STUCK_TRIES: u32 = 4;
const STUCK_OFFLINE: Duration = Duration::from_secs(60);
/// How long a hotspot that the app turned off waits for a network. Windows itself turns a hotspot without
/// a connection off after about as long, and one that comes on by itself much later is a surprise.
const STUCK_LIMIT: Duration = Duration::from_secs(20 * 60);
/// How long the core may take to confirm the share guard, everything included.
pub(crate) const GUARD_LIMIT: Duration = Duration::from_secs(3);
/// How long a started hotspot may take to get an address of the usual range (D-26).
pub(crate) const RANGE_LIMIT: Duration = Duration::from_secs(5);
/// How long a returning VPN may take before the hotspot shows what it shares (D-12).
const REATTACH_WINDOW: Duration = Duration::from_secs(5);
/// The restarts of the hotspot one sharing may need before it gives up (one per Connected edge).
const RESTARTS_PER_SESSION: u8 = 3;
/// How long after its hotspot went off the tunnel is still kept: Windows takes the sharing of the
/// connection apart behind the state.
const FLAGS_GONE: Duration = Duration::from_secs(3);
/// How long after the VPN is back its hotspot is tried again: Windows may not list the new connection
/// yet, or see no internet in it.
const RESUME_LIMIT: Duration = Duration::from_secs(60);
/// The devices are without the hotspot, so for this long everything goes quickly.
const RESUME_QUICK: Duration = Duration::from_secs(10);
const RESUME_SOON: Duration = Duration::from_secs(1);
const RESUME_LATER: Duration = Duration::from_secs(5);
/// A core that was told to go may still be listed for this long.
const OLD_CORE: Duration = Duration::from_secs(5);
/// How often the sharing of a running hotspot is given its new source before the hotspot is restarted
/// instead (a call in the middle of Windows' own work may get lost), and how long its flags may take after
/// each.
const POINTS: u8 = 2;
const POINT_SETTLE: Duration = Duration::from_secs(3);
/// So many such changes in a row that Windows did not follow: the next hotspot is restarted at once.
const NOT_FOLLOWED: u8 = 2;
/// The calls that hold the devices at the hotspot, and how often Windows may let them go on again in one
/// wait for the VPN, before the hotspot is turned off instead.
const HOLDS: u8 = 3;
/// Cable windows in a row that end a sharing.
const CABLE_WINDOWS: u8 = 2;
/// Over the cable while the VPN is away or replaced: only a gap this old ends the sharing, so a
/// server switch or a quick reconnect is never cut short for what the devices do meanwhile.
const GAP_STOP_AFTER: Duration = Duration::from_secs(15);

/// What the VPN looks like right now, read fresh from the app's state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct VpnFacts {
    pub status: VpnStatus,
    /// The Kill Switch hold is up.
    pub held: bool,
    /// A server switch or «Переподключить сейчас» is under way.
    pub switching: bool,
    /// The user asked to disconnect and the connect that follows has not cleared it yet.
    pub user_disconnect: bool,
    /// The app is shutting the VPN down: a disconnect in flight, or the exit, which kills the core
    /// without writing any status (it stays `Connected`) and raises only this flag.
    pub disconnecting: bool,
}

/// The outcome of one Windows operation, as facts. Only a word of it ever reaches a line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct OpOutcome {
    pub timed_out: bool,
    /// The status Windows gave: 0 is success.
    pub status: Option<i32>,
    /// The code of a call that failed outright.
    pub code: Option<ErrCode>,
    pub ms: u32,
}

impl OpOutcome {
    /// The operation never began: no profile or adapter to start through, so no Windows call.
    pub(crate) fn not_started(&self) -> bool {
        !self.timed_out && self.status.is_none() && self.code.is_none()
    }

    /// timeout, ok (status 0), err (a code and no status) or refused (the rest).
    pub(crate) fn word(&self) -> &'static str {
        if self.timed_out {
            "timeout"
        } else if self.status == Some(0) {
            "ok"
        } else if self.code.is_some() && self.status.is_none() {
            "err"
        } else {
            "refused"
        }
    }
}

/// Where the sharing behind a hotspot is to get its internet from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Tunnel,
    /// The ordinary connection, by adapter GUID, in memory only.
    Ordinary(u128),
}

/// One end of the running sharing, as a word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum End {
    Tunnel,
    Uplink,
    Hotspot,
    Other,
    /// There is none, or it was not read.
    None,
}

/// A change of the source of the running sharing: the answer of Windows, and the two ends (the source and
/// the side of the devices) before and after it.
#[derive(Clone, Copy)]
pub(crate) struct Pointed {
    pub outcome: OpOutcome,
    pub before: (End, End),
    pub after: (End, End),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Off,
    /// The hotspot is on past the tunnel and is to share the VPN: it waits for the VPN or for the
    /// next try. Nothing was changed, so there is no record. A Kill Switch holds its devices back.
    Waiting,
    Starting,
    On,
    Ending,
    /// The VPN is away for now and the hotspot stays as it is.
    Gap,
    /// The Kill Switch holds: the hotspot stays on without internet (D-18).
    Held,
    /// Its tunnel goes, and the hotspot waits for the next one: it stays on and its devices are held
    /// (D-37), or the app turned it off.
    Parked,
    /// The restore did not succeed: the record is kept, and it is tried again by itself.
    Stuck,
}

/// The forwarding flag of the three adapters that matter. `None`: no such adapter, or unreadable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fwd {
    pub tunnel: Option<bool>,
    pub uplink: Option<bool>,
    pub hotspot: Option<bool>,
}

/// What Windows looks like now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Live {
    /// A stopped hotspot service reads as `Off`.
    pub ts: TsWord,
    pub devices: Option<u32>,
    pub fwd: Fwd,
    pub ids: AdapterIds,
    /// Another network of the computer uses the addresses of the hotspot.
    pub overlap: bool,
    /// The hotspot adapter has an address of the usual range; `None`: no such adapter.
    pub hs_in_range: Option<bool>,
}

/// What a look at the adapters and the policy shows without a question to the hotspot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Glance {
    /// The computer has Wi-Fi hardware.
    pub wifi: bool,
    /// A group policy forbids the sharing.
    pub policy: bool,
    pub hotspot_forwards: bool,
}

/// D-25: Windows shares another connection already, or the hotspot is on and shares nothing the
/// app can name.
fn foreign(hotspot_on: bool, uplink: bool, tunnel: bool) -> bool {
    if hotspot_on {
        !uplink
    } else {
        uplink || tunnel
    }
}

/// Another sharing of Windows, or a hotspot that was switched a moment ago and whose flags have not
/// followed it yet.
fn looks_foreign(live: &Live) -> bool {
    matches!(live.ts, TsWord::On | TsWord::Off)
        && foreign(
            live.ts == TsWord::On,
            live.fwd.uplink == Some(true),
            live.fwd.tunnel == Some(true),
        )
}

/// Whether this PC can share, from what a glance shows (D-07).
fn support_from(offered: bool, glance: &Glance) -> Support {
    if !offered {
        Support::Unsupported
    } else if glance.policy {
        Support::Policy
    } else if !glance.wifi {
        Support::NoAdapter
    } else {
        Support::Supported
    }
}

/// Everything the engine may do to the world.
pub(crate) trait Ports {
    /// The VPN, read fresh from the app's state.
    fn vpn(&mut self) -> VpnFacts;
    /// Starts the hotspot through the tunnel's connection, found by its adapter at every call.
    fn start_tunnel(&mut self) -> OpOutcome;
    fn line(&mut self, text: &str);
    fn live(&mut self) -> Live;
    fn stop(&mut self) -> OpOutcome;
    /// Starts the hotspot through the connection it shared before, by adapter GUID, in memory only.
    fn start_prior(&mut self, adapter: u128) -> OpOutcome;
    /// Does this Windows have the call that `point` makes?
    fn can_point(&mut self) -> bool;
    /// Gives the sharing behind a hotspot that stays on another source (D-37). `None`: this Windows does
    /// not have the call.
    fn point(&mut self, at: Source) -> Option<Pointed>;
    /// Holds the packets of the devices at the adapter of the hotspot, or lets them go on.
    fn pass(&mut self, on: bool) -> OpOutcome;
    /// Is there an adapter with this id in the adapter list now? `None`: the list cannot be read.
    fn adapter_exists(&mut self, guid: u128) -> Option<bool>;
    /// The byte counters of the three adapters; an adapter that cannot be read is `None`.
    fn octets(&mut self, ids: &AdapterIds) -> Readings;
    fn load(&mut self) -> Loaded;
    fn save(&mut self, record: &Record) -> bool;
    fn clear(&mut self) -> bool;
    /// Waits `wait`. The fake moves its own clock instead of sleeping.
    fn pause(&mut self, wait: Duration);
    fn now(&self) -> Instant;
    /// What the running core said about the share guard.
    fn guard(&mut self) -> GuardFacts;
    /// Listens for adapter changes, or stops listening.
    fn watch(&mut self, on: bool);
    /// Says on the desktop what a hotspot is left with that could not be moved or given back.
    fn notice(&mut self, notice: Notice);
    /// Takes that plate off the screen.
    fn notice_gone(&mut self);
    /// Sets or clears the signal that asks the core for the guard. False when that did not work.
    fn set_guard(&mut self, wanted: bool) -> bool;
    /// The adapters and the policy, without a question to the hotspot. `None`: unreadable.
    fn glance(&mut self) -> Option<Glance>;
    /// Windows' own word whether it can share through the tunnel; asked right before a move only.
    /// `None`: Windows lists no connection of the tunnel yet.
    fn capability(&mut self) -> Option<Support>;
    /// Is the process that wrote the record still this app, running (D-31)?
    fn owner_alive(&mut self, pid: u32, started: u64) -> bool;
}

/// The picture a sharing is meant to have: Windows forwards the tunnel and not the cable.
fn tunnel_only(fwd: &Fwd) -> bool {
    fwd.tunnel == Some(true) && fwd.uplink != Some(true)
}

/// Windows forwards the cable and not the tunnel, and takes the packets of the devices: only a guard keeps
/// them from going past the VPN.
fn cable_only(fwd: &Fwd) -> bool {
    fwd.uplink == Some(true) && fwd.tunnel != Some(true) && fwd.hotspot != Some(false)
}

/// A move is possible only on a connected VPN that is not held and not switching.
pub(crate) fn startable(vpn: &VpnFacts) -> bool {
    vpn.status == VpnStatus::Connected && !vpn.held && !vpn.switching
}

/// Why an attempt or a sharing ended: the word of the line and the reason it leaves behind.
#[derive(Clone, Copy)]
struct Cause {
    word: &'static str,
    reason: Option<Reason>,
}

impl Cause {
    /// The app is closing.
    const EXIT: Cause = Cause::without_reason("exit");
    /// The setting was switched off.
    const SETTING: Cause = Cause::without_reason("setting");
    /// The VPN stays away, and there is no Kill Switch to wait behind.
    const AWAY: Cause = Cause::without_reason("away");

    const fn without_reason(word: &'static str) -> Cause {
        Cause { word, reason: None }
    }

    fn of(reason: Reason) -> Cause {
        Cause {
            word: reason.word(),
            reason: Some(reason),
        }
    }
}

/// Does this reason leave a hotspot without the VPN that was to have it? The others are its user's own
/// doing or the end of the VPN.
fn is_a_failure(reason: Reason) -> bool {
    !matches!(
        reason,
        Reason::Vpn
            | Reason::Windows
            | Reason::VpnEnded
            | Reason::Restored
            | Reason::Left
            | Reason::PriorGone
            | Reason::StaysOff
    )
}

/// The next try would end the same way.
fn is_lasting(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::Record | Reason::Runaway | Reason::SubnetChanged
    )
}

/// The reason a refused start gives: Windows' own status says why.
fn refusal(op: &OpOutcome) -> Option<Reason> {
    match op.word() {
        "ok" | "timeout" => None,
        _ => Some(match op.status {
            Some(8) => Reason::Limited,
            Some(3) => Reason::Wifi,
            _ => Reason::Refused,
        }),
    }
}

/// What the running core said about the signal of this sharing.
enum Confirm {
    /// The core has no Kill Switch block: there is nothing to confirm.
    NoBlock,
    Armed,
    /// No answer within `GUARD_LIMIT`.
    Late,
    Failed,
    /// The VPN or its core went away, or the app is closing.
    Vpn,
}

/// What a move of the hotspot to the tunnel came to.
enum Moved {
    On(Live),
    /// Somebody switched it off: that stays (D-14). The word beside it: that was right after a change of
    /// the app, so it may have been Windows, and its user is told.
    SwitchedOff(Live, bool),
    /// Nothing is on the tunnel: the reason is why, and the hotspot is given back.
    GaveBack(Reason),
    /// Windows did not settle in time: nothing is decided, the record stays.
    Unknown,
}

/// What the check of the devices' path remembers while a sharing runs.
struct Proof {
    meter: PathMeter,
    /// Cable windows in a row.
    cable: u8,
    /// The last window that said anything was a flood.
    runaway: bool,
}

impl Proof {
    fn new() -> Self {
        Self {
            meter: PathMeter::new(),
            cable: 0,
            runaway: false,
        }
    }

    /// The proof begins anew: the window and the counts are gone.
    fn restart(&mut self) {
        self.meter.restart();
        self.cable = 0;
        self.runaway = false;
    }
}

/// How a hotspot that could not be given back reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    Off,
    /// On over its own connection, as it was before the sharing.
    AsBefore,
    /// On in any other way, or not readable.
    Other,
}

/// What the ticks after such a restore have seen and done.
#[derive(Default)]
struct StuckLog {
    /// The last reading, when it was made, and how long it has been the same without a break.
    last: Option<(Reading, Instant, Duration)>,
    /// The end of the VPN had its own try.
    ended: bool,
    /// This computer had no connection at the last look.
    offline: bool,
    /// The restores that did not work, those of them that count, since when, and when the next one is
    /// due.
    tries: u32,
    refused: u32,
    since: Option<Instant>,
    due: Option<Instant>,
    /// Why the sharing or the move ended that could not be given back.
    reason: Option<Reason>,
}

/// The moves of the user's hotspot to the VPN in this period: since it or the VPN is new, or since the
/// setting went on.
#[derive(Default)]
struct Moves {
    failed: u8,
    /// The next one is not due before this.
    due: Option<Instant>,
    /// What keeps the hotspot where it is and may pass by itself, and since when.
    hindered: Option<(Reason, Instant)>,
    /// The user has had the plate.
    told: bool,
}

/// A sharing whose hotspot is off, or whose devices are held, until the VPN is back.
struct Parked {
    since: Instant,
    /// Since when this computer has been online without the VPN.
    without: Instant,
    /// When its core was last seen being stopped.
    core_went: Instant,
    /// Since when the VPN is connected again.
    back: Option<Instant>,
    /// When the next try is due, and how many there were with this connection.
    due: Option<Instant>,
    tries: u32,
    /// How often the held devices could go on again.
    loose: u8,
}

/// What the last clear reading of the hotspot said about a way past the VPN.
#[derive(Clone, Copy)]
struct Look {
    at: Instant,
    /// Its flags, when it was past the tunnel.
    cable: Option<Fwd>,
    /// The core whose armed guard held the devices back.
    guard: Option<u32>,
}

pub(crate) struct Engine<P: Ports> {
    ports: P,
    shared: Arc<Shared>,
    /// The running number of the lines of this process.
    n: u32,
    phase: Phase,
    reason: Option<Reason>,
    /// Whether the VPN was connected at the last look: its two edges end old reasons.
    connected: bool,
    support: Support,
    /// Windows itself said that it cannot share: no glance overrides its answer.
    cannot: bool,
    /// What is on disk: the record of the sharing in progress or of the one left by an earlier run.
    record: Option<Record>,
    watch: Watch,
    /// What the hotspot shared when the sharing came up: the forwarding of the tunnel and the
    /// uplink. A VPN that comes back is compared with it.
    binding: (Option<bool>, Option<bool>),
    /// The core whose tunnel the hotspot shares.
    bound_core: u32,
    /// That tunnel is gone.
    tunnel_lost: bool,
    /// Since when the sharing waits for the VPN.
    gap_since: Option<Instant>,
    /// The same with the hotspot off.
    parked: Option<Parked>,
    /// Since when the VPN is down in the narrow sense (`Disconnecting`, `Disconnected`, `Error`).
    /// Any status that is on its way up restarts it, so a slow connect is not counted as a teardown.
    down_since: Option<Instant>,
    /// The restarts of the hotspot in this sharing.
    restarts: u8,
    proof: Proof,
    /// The last start had no clear end (it timed out, was `in progress` or failed without a
    /// status), so Windows may still be running it. A hotspot read as `off` is then not yet `nothing
    /// to give back`: one stop, which runs behind the start, comes first.
    start_unclear: bool,
    /// The changes of the source in a row that Windows did not follow.
    not_followed: u8,
    /// The disk did not take the word that the next `off` is its user's. The next start of the app would
    /// act on the older one, so it is written again.
    unsaved: bool,
    /// The app holds the packets of the devices at the hotspot.
    holding: bool,
    /// Windows took the change to the tunnel, and its flags have not shown it yet: it can still come.
    to_tunnel: bool,
    /// Windows was asked for the change that is going on, so an `off` during it can be its answer.
    asked: bool,
    /// The last restore found that the connection the hotspot shared before is gone, and no other is
    /// there.
    prior_gone: bool,
    /// It failed because this computer has no internet now.
    no_network: bool,
    /// The hotspot went off right after the app's own start: by its user, or by Windows.
    switched_off: bool,
    /// When that last happened with no sharing since.
    went_off: Option<Instant>,
    /// Since when this engine holds the signal that asks the core for the share guard.
    signal: Option<Instant>,
    /// What was seen since a restore did not work.
    stuck: StuckLog,
    /// A line spoke about this signal, so its clearing gets one too.
    signal_told: bool,
    /// A core of this sharing had its Kill Switch block, so the gap table applies.
    protected: bool,
    /// The rule of the gap table that holds now, and since when.
    doubt: Option<(Instant, Doubt)>,
    /// Since when the devices may go past the VPN although a Kill Switch is on.
    open_since: Option<Instant>,
    last_look: Option<Look>,
    /// The restore in progress ends a sharing that was really running (`On`, `Gap` or `Held`). An
    /// off hotspot after a `stuck` or a failed start is the user's, whatever the VPN does.
    from_session: bool,
    /// A hotspot is on in Windows past the tunnel, as the last clear look saw it.
    outside: bool,
    moves: Moves,
    /// Until then a waiting hotspot is looked at more often: it or the connection is new.
    soon_until: Option<Instant>,
    /// When the sharing came up.
    came_up: Option<Instant>,
    /// A plate of the hotspot is on the desktop.
    plate: bool,
    /// A hotspot was left off while no VPN was connected, and its user has had no plate about it.
    untold: bool,
    /// Adapter changes are listened to.
    registered: bool,
    /// When the hotspot is to be looked at.
    look_due: Option<Instant>,
    /// The looks in a row that got no clear answer.
    look_tries: u8,
    /// The line about a hotspot that cannot be read is written. The next clear answer ends it.
    unread: bool,
    /// The record of a process that still runs: giving back is its job, and the sweep waits for it
    /// to end (D-31).
    owner: Option<Record>,
    /// When that wait ends. A new writer of the record does not move it.
    owner_until: Option<Instant>,
    /// The wait ran out, or the file could not be read, and the record stayed: the next start looks at
    /// it before anything else.
    left_over: bool,
}

impl<P: Ports> Engine<P> {
    pub(crate) fn new(ports: P, shared: Arc<Shared>) -> Self {
        Self {
            ports,
            shared,
            n: 0,
            phase: Phase::Off,
            reason: None,
            connected: false,
            support: Support::Unknown,
            cannot: false,
            record: None,
            watch: Watch::Unknown,
            binding: (None, None),
            bound_core: 0,
            tunnel_lost: false,
            gap_since: None,
            parked: None,
            down_since: None,
            restarts: 0,
            proof: Proof::new(),
            start_unclear: false,
            not_followed: 0,
            unsaved: false,
            holding: false,
            to_tunnel: false,
            asked: false,
            prior_gone: false,
            no_network: false,
            switched_off: false,
            went_off: None,
            signal: None,
            stuck: StuckLog::default(),
            signal_told: false,
            protected: false,
            doubt: None,
            open_since: None,
            last_look: None,
            from_session: false,
            outside: false,
            moves: Moves::default(),
            soon_until: None,
            came_up: None,
            plate: false,
            untold: false,
            registered: false,
            look_due: None,
            look_tries: 0,
            unread: false,
            owner: None,
            owner_until: None,
            left_over: false,
        }
    }

    /// The app is closing: what is running is given back, once, and the exit may go on.
    fn exit(&mut self) {
        match self.phase {
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked => {
                self.finish(Some(Cause::EXIT));
            }
            // The last restore did not work: one more try, without a second end line.
            Phase::Stuck => self.finish(None),
            Phase::Waiting => self.show(Phase::Off, None),
            Phase::Off | Phase::Starting | Phase::Ending => {}
        }
        self.shared.mark_exit_done();
    }

    pub(crate) fn handle(&mut self, msg: Msg) {
        self.beat();
        match msg {
            Msg::Wake => {
                // The edge comes before the tick, so the reason of a sharing that this tick ends
                // stays until the next edge. A running sharing takes it inside its tick.
                if !self.has_session() {
                    let vpn = self.ports.vpn();
                    self.vpn_edge(&vpn);
                }
                self.tick();
            }
            Msg::Glance => {
                self.shared.glance_taken();
                let glance = self.take_glance();
                self.is_on_again(glance);
            }
            Msg::Exit => self.exit(),
            Msg::Setting => self.follow_the_setting(),
            // With a hotspot in hand nothing is looked at: the flag stays up, so a storm costs one
            // message, and the way back to `off` asks for a look itself.
            Msg::Look => {
                if self.phase == Phase::Off {
                    let soon = self.ports.now() + LOOK_DELAY;
                    self.look_due = Some(self.look_due.map_or(soon, |due| due.min(soon)));
                    self.look_tries = 0;
                }
            }
            // The message can be older than the stop it speaks about: a tick sees what came of that.
            Msg::Park if !self.shared.core_is_going() => {}
            Msg::Park => match self.phase {
                Phase::On | Phase::Gap | Phase::Held => self.park_before_the_core(),
                // The devices of a hotspot that could not be given back lose their tunnel too.
                Phase::Stuck => self.finish(None),
                Phase::Off | Phase::Waiting | Phase::Starting | Phase::Ending | Phase::Parked => {}
            },
        }
    }

    /// A hotspot that could not be given back gets another try, also where they were used up.
    fn once_more(&mut self, wait: Duration) {
        self.stuck.tries = self.stuck.tries.min(1);
        self.stuck.refused = self.stuck.refused.min(STUCK_TRIES);
        self.stuck.due = Some(self.ports.now() + wait);
        self.stuck.reason = None;
    }

    /// The user switched the setting. It is read here, so two quick changes are one.
    fn follow_the_setting(&mut self) {
        let wanted = self.shared.is_wanted();
        self.line(|n| lines::setting(n, wanted));
        // What it says about a failed move is over, and so is what a guard did to the devices.
        self.plate_off();
        if wanted {
            // A new period for a hotspot that is on already.
            self.moves = Moves::default();
            match self.phase {
                Phase::Off => self.look_after(Duration::ZERO),
                // Its user asks again, and so does the app.
                Phase::Stuck => self.once_more(Duration::ZERO),
                _ => {}
            }
            return;
        }
        match self.phase {
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked => {
                self.finish(Some(Cause::SETTING));
            }
            Phase::Waiting => self.show(Phase::Off, None),
            Phase::Stuck => self.finish(None),
            Phase::Off | Phase::Starting | Phase::Ending => {}
        }
    }

    /// The VPN is there, on its way, in a hold or between two servers: a hotspot beside it is to share
    /// it. A switch that stays down for too long was given up.
    fn runs(&mut self, vpn: &VpnFacts) -> bool {
        let now = self.ports.now();
        let age = self.down_for(vpn, now);
        decide(Phase::Waiting, vpn, age) != Step::End
    }

    /// Is a hotspot of the user to share the VPN now? Only then may the app touch one, and only then
    /// may a guard hold its devices back.
    fn is_to_share(&mut self, vpn: &VpnFacts) -> bool {
        SHARING_OFFERED
            && !self.cannot
            && self.shared.is_wanted()
            && !self.shared.is_exiting()
            && self.runs(vpn)
    }

    /// The worker is alive, and the window learns it.
    fn beat(&self) {
        self.shared.beat();
    }

    /// Writes one line; the running number is taken here, in one place.
    fn line(&mut self, make: impl FnOnce(u32) -> String) {
        self.n = self.n.wrapping_add(1);
        let text = make(self.n);
        self.ports.line(&text);
    }

    /// Remembers the state and tells the window.
    fn show(&mut self, phase: Phase, reason: Option<Reason>) {
        let became_off = phase == Phase::Off && self.phase != Phase::Off;
        self.phase = phase;
        self.reason = reason;
        // The hotspot shares the tunnel: nothing that was said about it before is left.
        if phase == Phase::On {
            self.outside = false;
            self.plate_off();
        }
        if phase != Phase::Parked {
            self.parked = None;
        }
        if matches!(phase, Phase::Off | Phase::Waiting | Phase::On) {
            self.stuck = StuckLog::default();
        }
        // What the sharing left behind is looked at.
        if became_off {
            self.look_after(LOOK_DELAY);
        }
        // The catch-all: no sharing, no signal.
        if phase == Phase::Off {
            self.let_go();
            self.came_up = None;
            self.doubt = None;
            self.open_is_over();
            // The next hotspot of a running VPN is promised the same, also between two servers, when no
            // core can say it. The Kill Switch of a VPN that has ended says nothing about the next one.
            let vpn = self.ports.vpn();
            if !self.runs(&vpn) {
                self.protected = false;
            }
        }
        self.publish_view();
    }

    /// The view as the engine holds it. Nothing is let go or reset here.
    fn publish_view(&mut self) {
        self.shared.publish(ViewData {
            phase: self.phase,
            reason: self.reason,
            support: self.support,
        });
    }

    /// The two edges of the VPN: each ends the old reason. A hotspot that is on when the VPN begins to
    /// run sends no event, so it is looked for.
    fn vpn_edge(&mut self, vpn: &VpnFacts) {
        // Listen first, so that no change falls between the look and the registrations.
        let listened = self.registered;
        let running = self.runs(vpn);
        self.follow_watch(running || self.untold);
        if self.registered && !listened {
            self.look_after(Duration::ZERO);
        }
        if !running && self.phase == Phase::Off {
            self.protected = false;
        }
        let connected = vpn.status == VpnStatus::Connected;
        if std::mem::replace(&mut self.connected, connected) == connected {
            return;
        }
        // That a hotspot was left off stays true until somebody turns it on.
        if matches!(self.phase, Phase::Off | Phase::Waiting) && !self.is_left_off() {
            self.reason = None;
        }
        if connected {
            let now = self.ports.now();
            // A new connection is worth one more try.
            self.moves.failed = self.moves.failed.min(MOVES - 1);
            self.moves.due = None;
            self.moves.hindered = None;
            self.soon_until = Some(now + RESUME_QUICK);
            self.look_after(Duration::ZERO);
            // So is a hotspot that could not be given back: there is a network again. The signal goes up
            // at once and the start follows a second later, behind the guard.
            self.once_more(MOVE_DELAY);
        } else {
            // The plate is about a hotspot beside a VPN that is connected.
            self.plate_off();
        }
        self.publish_view();
    }

    fn notify(&mut self, notice: Notice) {
        self.plate = true;
        self.ports.notice(notice);
    }

    fn plate_off(&mut self) {
        if std::mem::take(&mut self.plate) {
            self.ports.notice_gone();
        }
    }

    /// One glance, for the support word.
    fn take_glance(&mut self) -> Option<Glance> {
        let glance = self.ports.glance();
        if let Some(glance) = &glance {
            if !self.cannot {
                self.support = support_from(SHARING_OFFERED, glance);
            }
        }
        self.publish_view();
        glance
    }

    fn is_left_off(&self) -> bool {
        self.phase == Phase::Off
            && matches!(self.reason, Some(Reason::PriorGone | Reason::StaysOff))
    }

    /// The settings say of a hotspot that it was left off. Its user may have turned it on since.
    fn is_on_again(&mut self, glance: Option<Glance>) {
        if self.is_left_off()
            && glance.is_some_and(|glance| glance.hotspot_forwards)
            && self.live().ts == TsWord::On
        {
            self.reason = None;
            self.untold = false;
            self.plate_off();
            self.publish_view();
        }
    }

    /// Listens while the VPN runs. Without it only while a hotspot that was left off has not been told
    /// about: nothing is told about one that its user has turned on meanwhile.
    fn follow_watch(&mut self, running: bool) {
        if running != self.registered {
            self.registered = running;
            self.ports.watch(running);
        }
    }

    fn look_after(&mut self, wait: Duration) {
        self.look_due = Some(self.ports.now() + wait);
        self.look_tries = 0;
    }

    /// One more look, `tries` in a row at most.
    fn look_again(&mut self, tries: u8) {
        self.look_tries = self.look_tries.saturating_add(1);
        self.look_due = (self.look_tries < tries).then(|| self.ports.now() + LOOK_AGAIN);
    }

    /// Windows gave no clear answer: it is asked again, but not for ever. When the last try got none
    /// either, the log says so once.
    fn no_answer(&mut self) {
        self.look_again(LOOK_TRIES);
        if self.look_due.is_none() && !std::mem::replace(&mut self.unread, true) {
            self.windows_line(None);
        }
    }

    fn windows_line(&mut self, on: Option<bool>) {
        let wanted = self.shared.is_wanted();
        self.line(|n| lines::windows(n, on, wanted));
    }

    /// Is a hotspot on beside the VPN? Windows itself is asked only when an adapter or the memory gives
    /// a reason, so a user without a hotspot causes no question to it.
    fn look(&mut self) {
        // Cleared first: a change that comes during the reads asks for the next look.
        self.look_due = None;
        self.shared.take_look();
        if self.phase != Phase::Off || self.shared.is_exiting() {
            return;
        }
        let vpn = self.ports.vpn();
        if !self.runs(&vpn) {
            // Without the VPN it is its user's alone, and nobody watches it.
            self.outside = false;
            if self.untold {
                let glance = self.take_glance();
                self.is_on_again(glance);
            }
            if self.untold {
                self.look_again(LOOK_TRIES_WITHOUT);
            }
            return self.follow_watch(self.untold);
        }
        self.follow_protection(&vpn);
        let Some(glance) = self.take_glance() else {
            return self.no_answer();
        };
        // A forwarding flag is a reason to look, never an answer.
        if !glance.hotspot_forwards && !self.outside {
            self.unread = false;
            self.look_again(LOOK_TRIES_WITHOUT);
            return self.tell_it_is_off();
        }
        let live = self.live();
        if !self.note_outside(&live) {
            return self.no_answer();
        }
        self.unread = false;
        if live.ts == TsWord::Off {
            self.tell_it_is_off();
        } else if self.is_to_share(&vpn) {
            self.begin_to_wait();
        }
    }

    /// What a reading says about a hotspot past the tunnel: a change has its line in every build, and
    /// ends what was said about the one before. False: the reading is not clear.
    fn note_outside(&mut self, live: &Live) -> bool {
        let on = match live.ts {
            TsWord::Off => false,
            TsWord::On => !tunnel_only(&live.fwd),
            _ => return false,
        };
        if std::mem::replace(&mut self.outside, on) != on {
            self.windows_line(Some(on));
            self.plate_off();
            if self.phase == Phase::Off && self.reason.take().is_some() {
                self.publish_view();
            }
        }
        true
    }

    /// A hotspot of the user is on beside the VPN. From here on a core with a Kill Switch block holds its
    /// devices back.
    fn begin_to_wait(&mut self) {
        let now = self.ports.now();
        self.moves = Moves {
            due: Some(now + MOVE_DELAY),
            ..Moves::default()
        };
        self.soon_until = Some(now + RESUME_QUICK);
        self.raise_signal();
        self.show(Phase::Waiting, None);
    }

    /// While the hotspot waits: does it still, and can it be moved now?
    fn watch_waiting(&mut self) {
        self.beat();
        let vpn = self.ports.vpn();
        self.vpn_edge(&vpn);
        self.follow_protection(&vpn);
        let age = self.down_for(&vpn, self.ports.now());
        let step = decide(self.phase, &vpn, age);
        if step == Step::End || !self.is_to_share(&vpn) {
            return self.show(Phase::Off, None);
        }
        let live = self.live();
        if !self.note_outside(&live) {
            return;
        }
        if live.ts == TsWord::Off {
            return self.show(Phase::Off, None);
        }
        // Only when it could not be set before.
        self.raise_signal();
        if step == Step::Reattach && startable(&vpn) {
            self.take_over(live);
        }
    }

    /// One try to move the user's hotspot to the VPN (D-21): everything that can refuse comes before the
    /// first change of Windows, then record, change, verify.
    fn take_over(&mut self, live: Live) {
        let now = self.ports.now();
        if self.moves.failed >= MOVES
            || self.moves.due.is_some_and(|due| now < due)
            || self.shared.core_is_going()
            || !self.ports.guard().core
        {
            return;
        }
        // Its user chose the tunnel in Windows. Without a way back to give it, it is left as it is.
        let there = tunnel_only(&live.fwd);
        if there && live.ids.uplink_guid.is_none() {
            return;
        }
        let mut against = None;
        if live.overlap {
            // D-26: with such a network around, a device could not tell it from the hotspot.
            against = Some(Reason::SubnetOverlap);
        } else if !there && looks_foreign(&live) {
            // D-25: another sharing of Windows is not ours to touch. The flags of a hotspot that went on
            // a moment ago look the same.
            against = Some(Reason::Foreign);
        } else if !there {
            // Windows' own word, asked only now: the call can start the hotspot's service.
            match self.ports.capability() {
                None => against = Some(Reason::NoProfile),
                // No answer refuses nothing.
                Some(Support::Unknown) => {}
                Some(Support::Supported) => self.support = Support::Supported,
                Some(refused) => return self.cannot_share(refused),
            }
        }
        if let Some(reason) = against {
            return self.hindered(reason);
        }
        self.moves.hindered = None;
        if self.left_over && !self.settle_the_left_record() {
            return;
        }
        // The connection that forwards now is the one to give back. A hotspot that hangs on it can stay on,
        // and the record says so from the beginning: whatever ends the app, an `off` of such a hotspot is its
        // user's. A record that cannot be written means no move: nothing has been changed yet.
        let prior = live.ids.uplink_guid;
        let stays_on = !there && self.not_followed < NOT_FOLLOWED && self.ports.can_point();
        let record = prior.and_then(|_| Record::new(Stage::Intended, true, prior));
        let record = record.map(|record| record.with_place(stays_on));
        let Some(record) = record.filter(|record| self.ports.save(record)) else {
            return self.not_moved(Reason::Record);
        };
        self.record = Some(record);
        self.watch = Watch::Seen;
        self.line(|n| lines::start(n, live.ts, live.devices, live.fwd));
        self.show(Phase::Starting, None);

        // With Kill Switch on the hotspot is touched only after the core's word.
        if let Err(reason) = self.protect() {
            return self.call_off(reason);
        }
        // Its user may have switched it off meanwhile (D-14).
        let seen = self.settled(FLAGS_SETTLE);
        match seen.ts {
            TsWord::On => {}
            TsWord::Off => return self.call_off(Reason::Windows),
            _ => return self.call_off(Reason::Timeout),
        }
        if there && tunnel_only(&seen.fwd) {
            // The core of that tunnel may be going right now.
            return if self.shared.take_tunnel() {
                self.applied(now, live, seen)
            } else {
                self.call_off(Reason::Vpn)
            };
        }
        match self.move_to_tunnel(true) {
            Moved::On(now_live) => self.applied(now, live, now_live),
            Moved::SwitchedOff(now_live, told) => self.was_switched_off(&now_live, told),
            Moved::GaveBack(reason) => self.finish(Some(Cause::of(reason))),
            Moved::Unknown => self.stuck_unconfirmed(),
        }
    }

    /// Windows itself says that this computer cannot share the tunnel: the hotspot is its user's alone,
    /// also with a Kill Switch on.
    fn cannot_share(&mut self, refused: Support) {
        self.support = refused;
        self.cannot = true;
        self.line(|n| lines::standing(n, refused.word(), false));
        self.show(Phase::Off, None);
        self.notify(Notice::Unable);
    }

    /// Nothing was touched, and it may pass by itself: only what lasts is told.
    fn hindered(&mut self, reason: Reason) {
        let now = self.ports.now();
        let since = match self.moves.hindered {
            Some((same, since)) if same == reason => since,
            _ => now,
        };
        self.moves.hindered = Some((reason, since));
        let limit = if reason == Reason::NoProfile {
            PROFILE_LIMIT
        } else {
            FLAGS_SETTLE
        };
        if now.saturating_duration_since(since) >= limit {
            self.tell(reason);
        }
    }

    /// A try ends before anything was touched: its record goes, and there is nothing to give back.
    fn call_off(&mut self, reason: Reason) {
        if !self.ports.clear() {
            // It stays, so it has to say the same: a hotspot that is off is its user's.
            if let Some(record) = self.record.clone() {
                self.next_off_is_the_users(&record);
            }
            return self.finish(Some(Cause::of(reason)));
        }
        self.record = None;
        self.not_moved(reason);
    }

    fn not_moved(&mut self, reason: Reason) {
        self.line(|n| lines::end(n, reason.word()));
        self.leave_it(Some(reason));
    }

    /// The hotspot is its user's again. Beside a running VPN it waits for the next try, and a Kill Switch
    /// goes on holding its devices back.
    fn leave_it(&mut self, reason: Option<Reason>) {
        let vpn = self.ports.vpn();
        if reason == Some(Reason::Windows) || !self.is_to_share(&vpn) {
            return self.show(Phase::Off, reason);
        }
        let now = self.ports.now();
        // What ends a sharing that has lasted is no failed move.
        let lasted = self
            .came_up
            .take()
            .is_some_and(|at| !self.within(at, LASTED));
        if lasted {
            self.moves = Moves::default();
        }
        self.moves.hindered = None;
        self.moves.due = Some(now + MOVE_DELAY);
        self.soon_until = Some(now + RESUME_QUICK);
        self.outside = true;
        self.raise_signal();
        self.show(Phase::Waiting, None);
        let Some(reason) = reason.filter(|reason| is_a_failure(*reason)) else {
            return;
        };
        self.moves.due = Some(now + MOVE_AGAIN);
        self.moves.failed = if is_lasting(reason) {
            MOVES
        } else {
            self.moves.failed.saturating_add(1)
        };
        if self.moves.failed >= MOVES {
            self.tell(reason);
        }
    }

    /// The devices stay without the VPN that they were to have: the settings say why, and the desktop
    /// says it once.
    fn tell(&mut self, reason: Reason) {
        let guard = self.ports.guard();
        let held = guard.core && guard.block && guard.word == GuardWord::Armed;
        if self.reason.replace(reason) != Some(reason) {
            self.line(|n| lines::standing(n, reason.word(), held));
            self.publish_view();
        }
        // The plate of a connection that was lost meanwhile is not covered.
        if self.moves.told || !self.connected || self.ports.vpn().status != VpnStatus::Connected {
            return;
        }
        self.moves.told = true;
        self.notify(match reason {
            Reason::Foreign | Reason::SubnetOverlap => Notice::Hindered,
            _ if held => Notice::Blocked,
            _ => Notice::Direct,
        });
    }

    fn within(&self, since: Instant, limit: Duration) -> bool {
        self.ports.now().saturating_duration_since(since) < limit
    }

    fn ms_since(&self, began: Instant) -> u32 {
        let spent = self.ports.now().saturating_duration_since(began);
        u32::try_from(spent.as_millis()).unwrap_or(u32::MAX)
    }

    /// Writes the line of one Windows operation and hands the outcome back.
    fn logged(&mut self, call: Call, outcome: OpOutcome) -> OpOutcome {
        self.line(|n| lines::call(n, call, &outcome));
        outcome
    }

    fn stop_hotspot(&mut self) -> OpOutcome {
        let outcome = self.ports.stop();
        self.logged(Call::Stop, outcome)
    }

    fn start_through_tunnel(&mut self) -> OpOutcome {
        let outcome = self.ports.start_tunnel();
        self.logged(Call::StartTunnel, outcome)
    }

    /// Every reading of the hotspot goes through here, also those of a start and of a stop: a way past
    /// the VPN can open in the middle of one.
    fn live(&mut self) -> Live {
        let live = self.ports.live();
        // The next hotspot begins with its devices let through and a sharing of its own.
        self.holding &= live.ts != TsWord::Off;
        self.to_tunnel &= live.ts != TsWord::Off;
        self.note_open(&live);
        live
    }

    /// Reads the state every `POLL` until it is `want`, at most `limit` counted from now. The
    /// last state read is returned, wanted or not.
    fn wait_for(&mut self, want: TsWord, limit: Duration) -> Live {
        let deadline = self.ports.now() + limit;
        loop {
            let live = self.live();
            if live.ts == want || self.ports.now() >= deadline {
                return live;
            }
            self.ports.pause(POLL);
            self.beat();
        }
    }

    /// Reads the state after a start until the hotspot is on and its flags follow. The word beside it: the
    /// hotspot was on, or on its way after Windows had accepted the start, and is off again. A start does
    /// not end like that by itself.
    fn comes_up(&mut self, start: &OpOutcome, wanted: impl Fn(&Fwd) -> bool) -> (Live, bool) {
        let deadline = self.ports.now() + START_LIMIT;
        let mut stirred = false;
        let mut live = loop {
            let live = self.live();
            let over = live.ts == TsWord::On || stirred && live.ts == TsWord::Off;
            if over || self.ports.now() >= deadline {
                break live;
            }
            stirred |= live.ts == TsWord::Trans && start.word() == "ok";
            self.ports.pause(POLL);
            self.beat();
        };
        if live.ts == TsWord::On {
            stirred = true;
            live = self.settle_flags(live, FLAGS_SETTLE, wanted);
            if live.ts == TsWord::Trans {
                live = self.settled(STOP_LIMIT);
            }
        }
        (live, stirred && live.ts == TsWord::Off)
    }

    /// The state reads `on`, but its flags may follow later: reads again, up to `limit`, until
    /// `wanted` holds for them. The last reading is returned either way: after a start flags that never
    /// come are no failure by themselves, the byte check decides.
    fn settle_flags(
        &mut self,
        first: Live,
        limit: Duration,
        wanted: impl Fn(&Fwd) -> bool,
    ) -> Live {
        if wanted(&first.fwd) {
            return first;
        }
        let began = self.ports.now();
        loop {
            self.ports.pause(POLL);
            self.beat();
            let live = self.live();
            if live.ts != TsWord::On || wanted(&live.fwd) || !self.within(began, limit) {
                return live;
            }
        }
    }

    /// Reads the state, and while Windows says it is in transition, again until it settles, at most
    /// for `limit`.
    fn settled(&mut self, limit: Duration) -> Live {
        let deadline = self.ports.now() + limit;
        loop {
            let live = self.live();
            if live.ts != TsWord::Trans || self.ports.now() >= deadline {
                return live;
            }
            self.ports.pause(POLL);
            self.beat();
        }
    }

    /// Reads the state until it is on or off: for as long as a stop may take while Windows says that it is in
    /// transition, and for a moment when it cannot be read.
    fn readable(&mut self) -> Live {
        let began = self.ports.now();
        loop {
            let live = self.live();
            let limit = match live.ts {
                TsWord::On | TsWord::Off => return live,
                TsWord::Trans => STOP_LIMIT,
                _ => POINT_SETTLE,
            };
            if !self.within(began, limit) {
                return live;
            }
            self.ports.pause(POLL);
            self.beat();
        }
    }

    /// The app closes, the setting went off, or the VPN or its core is gone: nothing that a start waits
    /// for can come.
    fn start_is_over(&mut self) -> bool {
        let vpn = self.ports.vpn();
        !self.is_to_share(&vpn) || !startable(&vpn) || !self.ports.guard().core
    }

    /// Sets the signal and waits for the running core to confirm the share guard, at most
    /// `GUARD_LIMIT` for all of it. The number is the time it took.
    fn confirm(&mut self) -> (Confirm, u32) {
        let began = self.ports.now();
        let deadline = began + GUARD_LIMIT;
        // No core is not «Kill Switch off».
        if !self.ports.guard().core {
            return (Confirm::Vpn, 0);
        }
        // An `armed` left from a signal cleared a moment ago says nothing about this one: the
        // core needs a moment to say that it let go.
        if self.signal.is_none() {
            while self.ports.guard().word == GuardWord::Armed {
                if self.start_is_over() {
                    return (Confirm::Vpn, self.ms_since(began));
                }
                if self.ports.now() >= deadline {
                    return (Confirm::Late, self.ms_since(began));
                }
                self.ports.pause(POLL);
                self.beat();
            }
        }
        // Set without a block too: a later core of this sharing may have one, and it arms itself
        // from the set signal before its adapter exists.
        let set = self.raise_signal();
        let block = self.ports.guard().block;
        if !block {
            return (Confirm::NoBlock, 0);
        }
        if !set {
            return (Confirm::Failed, self.ms_since(began));
        }
        loop {
            let answer = match self.ports.guard().word {
                GuardWord::Armed => Some(Confirm::Armed),
                GuardWord::Failed => Some(Confirm::Failed),
                GuardWord::None | GuardWord::Released => None,
            };
            if let Some(answer) = answer {
                return (answer, self.ms_since(began));
            }
            if self.start_is_over() {
                return (Confirm::Vpn, self.ms_since(began));
            }
            if self.ports.now() >= deadline {
                return (Confirm::Late, self.ms_since(began));
            }
            self.ports.pause(POLL);
            self.beat();
        }
    }

    /// `confirm` with its line. The error is why the sharing must not go on; nothing of the
    /// hotspot was touched for it.
    fn protect(&mut self) -> Result<(), Reason> {
        let (answer, ms) = self.confirm();
        let word = match answer {
            Confirm::NoBlock => {
                self.protected = false;
                return Ok(());
            }
            Confirm::Vpn => return Err(Reason::Vpn),
            Confirm::Armed => "armed",
            Confirm::Late => "late",
            Confirm::Failed => "failed",
        };
        self.line(|n| lines::guard(n, word, ms));
        self.signal_told = true;
        match answer {
            Confirm::Armed => {
                self.protected = true;
                if self.is_paused() {
                    self.live();
                }
                // From here on the devices are held back, wherever the last reading had them.
                let (at, guard) = (self.ports.now(), Some(self.ports.guard().pid));
                self.last_look = self.last_look.map(|look| Look { at, guard, ..look });
                Ok(())
            }
            _ => Err(Reason::Guard),
        }
    }

    /// False when the signal could not be set. One that is set stays as it is: setting it again
    /// would forget what the core has said about it.
    fn raise_signal(&mut self) -> bool {
        if self.signal.is_some() {
            return true;
        }
        if !self.ports.set_guard(true) {
            return false;
        }
        self.signal = Some(self.ports.now());
        self.signal_told = false;
        true
    }

    /// The hotspot gives its devices the ordinary connection again. Only one that is to share a running
    /// VPN stays behind the guard.
    fn let_the_ordinary_go(&mut self) {
        let vpn = self.ports.vpn();
        if !self.is_to_share(&vpn) {
            self.let_go();
        }
    }

    /// The devices are gone from the hotspot, or were never on it: the core may let go. Called
    /// again it does nothing; after a failed clearing the next place tries again.
    fn let_go(&mut self) {
        let Some(since) = self.signal else {
            return;
        };
        if !self.ports.set_guard(false) {
            return;
        }
        self.signal = None;
        if std::mem::take(&mut self.signal_told) {
            let ms = self.ms_since(since);
            self.line(|n| lines::guard(n, "cleared", ms));
        }
    }

    /// A record of an earlier run stayed, and it is still the only way back: a move looks at it before
    /// it writes its own. True when the move may go on.
    fn settle_the_left_record(&mut self) -> bool {
        match self.ports.load() {
            Loaded::Ours(record) if self.owner_lives(&record) => {
                self.not_moved(Reason::Record);
                false
            }
            Loaded::Unreadable => {
                self.not_moved(Reason::Record);
                false
            }
            // It may change the hotspot, so the move begins anew.
            Loaded::Ours(record) => {
                self.no_owner();
                self.sweep_record(record);
                false
            }
            Loaded::Dropped => {
                self.no_owner();
                self.line(|n| lines::sweep(n, None, true));
                true
            }
            Loaded::None => {
                self.no_owner();
                true
            }
        }
    }

    /// `stuck` after a start of unknown end. The record says `Applied` first, so an `off` after that
    /// reads as the user's and nothing is turned on, in this run or at the next start of the app.
    fn stuck_unconfirmed(&mut self) {
        self.line(|n| lines::end(n, Reason::Timeout.word()));
        if let Some(record) = self.record.clone() {
            self.next_off_is_the_users(&record);
        }
        self.stay_stuck(Some(Reason::Timeout));
    }

    /// The hotspot could not be given back. The record stays, and the next try comes by itself, each
    /// time a little later.
    fn stay_stuck(&mut self, reason: Option<Reason>) {
        let now = self.ports.now();
        let offline = std::mem::take(&mut self.no_network);
        let longest = if offline {
            STUCK_OFFLINE
        } else {
            STUCK_LONGEST
        };
        // The tries without a network say nothing about how Windows takes the next one.
        let nth = if offline {
            self.stuck.tries
        } else {
            self.stuck.refused
        };
        let wait = STUCK_AGAIN.saturating_mul(2_u32.saturating_pow(nth));
        self.stuck.due = Some(now + wait.min(longest));
        self.stuck.tries = self.stuck.tries.saturating_add(1);
        self.stuck.refused = self.stuck.refused.saturating_add(u32::from(!offline));
        self.stuck.since.get_or_insert(now);
        self.stuck.reason = reason;
        self.show(Phase::Stuck, None);
    }

    /// The Windows part of a move. A hotspot that hangs on its own connection stays on, and only its
    /// sharing gets the tunnel (D-37). Any other one that is on, and one whose sharing does not follow, is
    /// stopped; then it is started through the tunnel, and the state is read until it settles. The record
    /// is on disk before this runs.
    fn move_to_tunnel(&mut self, is_on: bool) -> Moved {
        if is_on {
            if let Some(moved) = self.move_in_place() {
                return moved;
            }
            // An `off` from here on is the app's own, also after a crash.
            if !self.intend() {
                return Moved::GaveBack(Reason::Record);
            }
            let stop = self.stop_hotspot();
            let after = self.wait_for(TsWord::Off, STOP_LIMIT);
            if after.ts != TsWord::Off {
                return Moved::GaveBack(refusal(&stop).unwrap_or(Reason::Timeout));
            }
        }
        if let Err(reason) = self.may_move() {
            return Moved::GaveBack(reason);
        }
        let core = self.ports.guard().pid;
        let start = self.start_through_tunnel();
        if start.not_started() {
            return Moved::GaveBack(Reason::NoProfile);
        }
        // Status 6 is Windows saying that an operation is in progress.
        self.start_unclear = start.timed_out || start.status == Some(6) || start.word() == "err";
        if let Some(reason) = refusal(&start) {
            return Moved::GaveBack(reason);
        }
        // "ok" and "timeout" alike: the state Windows shows decides, not the outcome of the call. The
        // binding every later reconnect is compared with is the settled picture.
        let (now_live, went_off) = self.comes_up(&start, tunnel_only);
        match now_live.ts {
            TsWord::On => match self.speaks_against(&now_live) {
                None => Moved::On(now_live),
                Some(Reason::Windows) => self.went_off_again(core),
                Some(reason) => Moved::GaveBack(reason),
            },
            TsWord::Off if went_off => self.went_off_again(core),
            TsWord::Off => Moved::GaveBack(Reason::Timeout),
            _ => Moved::Unknown,
        }
    }

    /// May the hotspot share the tunnel now? The VPN or the setting may have gone meanwhile, and so may the
    /// core or its filter: a new core has to have confirmed by now. The tunnel is taken with the answer,
    /// unless somebody is stopping its core right now.
    fn may_move(&mut self) -> Result<(), Reason> {
        let vpn = self.ports.vpn();
        if !startable(&vpn) || !self.is_to_share(&vpn) {
            return Err(Reason::Vpn);
        }
        if let Some(reason) = self.unguarded() {
            return Err(reason);
        }
        if self.shared.take_tunnel() {
            Ok(())
        } else {
            Err(Reason::Vpn)
        }
    }

    /// What speaks against a hotspot that now shares the tunnel: its addresses, or a core that went or let
    /// go meanwhile. `Windows`: it is off again.
    fn speaks_against(&mut self, live: &Live) -> Option<Reason> {
        let against = self.outside_the_range(live);
        if against.is_none() && self.protected {
            return self.unguarded();
        }
        against
    }

    /// Does the hotspot hang on its own connection, with only its sharing moved to the tunnel (D-37)? The
    /// app turned it neither off nor on, so an `off` is its user's, whatever becomes of the tunnel.
    fn is_in_place(&self) -> bool {
        self.record.as_ref().is_some_and(Record::is_in_place)
    }

    /// Such a hotspot waits for the next tunnel, with its devices held.
    fn is_paused(&self) -> bool {
        self.phase == Phase::Parked && self.is_in_place()
    }

    /// The move of a hotspot that stays on. `None`: it has to be restarted.
    fn move_in_place(&mut self) -> Option<Moved> {
        if !self.is_in_place() {
            return None;
        }
        if let Err(reason) = self.may_move() {
            return Some(Moved::GaveBack(reason));
        }
        // The adapter of the tunnel can come after the word of the VPN. That is no reason for a restart.
        if self.live().ids.tunnel.is_none() {
            return Some(Moved::GaveBack(Reason::NoProfile));
        }
        let Some(live) = self.share_in_place(Source::Tunnel, tunnel_only) else {
            // A hotspot that is off has no sharing either.
            let live = self.readable();
            if live.ts == TsWord::Off {
                return Some(self.went_off_in_place(live));
            }
            // A tunnel that went meanwhile is no reason for a restart.
            return self.may_move().err().map(Moved::GaveBack);
        };
        let against = match live.ts {
            TsWord::On => self.speaks_against(&live),
            TsWord::Off => Some(Reason::Windows),
            _ => return Some(Moved::Unknown),
        };
        Some(match against {
            None => Moved::On(live),
            Some(Reason::Windows) => self.went_off_in_place(live),
            Some(reason) => Moved::GaveBack(reason),
        })
    }

    /// A hotspot that was to stay on is off. Before Windows was asked for anything that was its user, and it
    /// stays off without a word. After that it may have been Windows.
    fn went_off_in_place(&mut self, live: Live) -> Moved {
        if !self.asked {
            return Moved::SwitchedOff(live, false);
        }
        if self.is_the_first_off() {
            return Moved::SwitchedOff(live, true);
        }
        // This computer answers the change like that, so the hotspot is to come back.
        self.intend();
        Moved::GaveBack(Reason::Timeout)
    }

    /// Gives the sharing of a hotspot that stays on another source, and lets its devices go on: the app may
    /// be holding them. A state other than `on` is returned as it is. `None`: Windows does not follow.
    fn share_in_place(&mut self, at: Source, wanted: impl Fn(&Fwd) -> bool) -> Option<Live> {
        self.asked = false;
        if self.not_followed >= NOT_FOLLOWED {
            return None;
        }
        let live = self.point_at(at, POINTS, wanted)?;
        if live.ts != TsWord::On || !self.holding && live.fwd.hotspot != Some(false) {
            return Some(live);
        }
        let passes = self.let_pass(true);
        let live = self.live();
        (passes || live.ts != TsWord::On).then_some(live)
    }

    /// The change of the source alone, read until the flags follow. The result is that of
    /// `share_in_place`.
    fn point_at(&mut self, at: Source, tries: u8, wanted: impl Fn(&Fwd) -> bool) -> Option<Live> {
        for again in 0..tries {
            // The VPN can go while the first answer is waited for.
            if again > 0 && !self.is_still_there(at) {
                return None;
            }
            let pointed = self.ports.point(at)?;
            self.line(|n| lines::point(n, at, &pointed));
            if pointed.outcome.not_started() {
                // Windows was not asked, because its sharing was not to be seen: that can pass.
                self.ports.pause(POLL);
                self.beat();
                continue;
            }
            self.asked = true;
            if refusal(&pointed.outcome).is_some() {
                break;
            }
            self.to_tunnel = at == Source::Tunnel;
            let first = self.live();
            let mut live = self.settle_flags(first, POINT_SETTLE, &wanted);
            if !matches!(live.ts, TsWord::On | TsWord::Off) {
                // Somebody switches it off, or one reading failed.
                live = self.readable();
            }
            if live.ts != TsWord::On {
                self.not_followed = self.not_followed.saturating_add(1);
                return Some(live);
            }
            if wanted(&live.fwd) {
                self.not_followed = 0;
                self.to_tunnel = false;
                return Some(live);
            }
        }
        // Neither a hotspot that is off nor a tunnel that went says what Windows can do.
        if self.live().ts == TsWord::On && self.is_still_there(at) {
            self.not_followed = self.not_followed.saturating_add(1);
        }
        None
    }

    fn is_still_there(&mut self, source: Source) -> bool {
        source != Source::Tunnel || self.may_move().is_ok()
    }

    /// Holds the packets of the devices at the hotspot, or lets them go on. Windows may be at work on its
    /// sharing and undo it, so it counts when two readings in a row say so.
    fn let_pass(&mut self, on: bool) -> bool {
        for _ in 0..HOLDS {
            let outcome = self.ports.pass(on);
            self.line(|n| lines::pass(n, on, &outcome));
            let first = self.live().fwd.hotspot;
            self.ports.pause(POLL);
            self.beat();
            let second = self.live().fwd.hotspot;
            if first == Some(on) && second == Some(on) {
                self.holding = !on;
                return true;
            }
        }
        false
    }

    /// The tunnel goes, and the hotspot stays on with its devices held. Its sharing gets the ordinary
    /// connection back first, so nothing of Windows holds on to the tunnel, but only where that opens no
    /// way past the VPN: behind an armed guard, or where nothing was promised. False: the devices may
    /// still go on.
    fn hold_the_devices(&mut self) -> bool {
        let live = self.live();
        if live.ts == TsWord::Off {
            return false;
        }
        let guard = self.ports.guard();
        let closed = guard.core && guard.word == GuardWord::Armed || !self.protected;
        let ordinary = live.ids.uplink_guid.map(Source::Ordinary);
        if let Some(at) = ordinary.filter(|_| closed && live.fwd.tunnel == Some(true)) {
            // One try: somebody waits for the tunnel. The devices are held whatever comes of it.
            self.point_at(at, 1, |fwd| fwd.tunnel != Some(true));
        }
        self.let_pass(false)
    }

    /// The hotspot went off right after its start. With its tunnel gone that was Windows, and it is given
    /// back; as long as the tunnel stands, somebody may want it off (D-14).
    fn went_off_again(&mut self, core: u32) -> Moved {
        let live = self.live();
        let guard = self.ports.guard();
        let vpn = self.ports.vpn();
        let stands = guard.core && guard.pid == core && live.ids.tunnel.is_some();
        if !stands || !startable(&vpn) || live.ts != TsWord::Off {
            return Moved::GaveBack(Reason::Vpn);
        }
        if self.is_the_first_off() {
            Moved::SwitchedOff(live, true)
        } else {
            Moved::GaveBack(Reason::Timeout)
        }
    }

    /// An `off` right after the app's own start is taken for its user's: the hotspot stays off, and its
    /// user is told, because it may have been Windows all the same. Only the first time, though: on a
    /// computer that ends every such start nobody would have a hotspot beside the VPN, so the second one
    /// without a sharing in between is a start that failed.
    fn is_the_first_off(&mut self) -> bool {
        let before = self.went_off.replace(self.ports.now());
        !before.is_some_and(|at| self.within(at, OFF_AGAIN))
    }

    /// The sharing ends with that `off`, and the record says whose it is before anything else. `told`: its
    /// user learns of it.
    fn was_switched_off(&mut self, live: &Live, told: bool) {
        if let Some(record) = self.record.clone() {
            self.next_off_is_the_users(&record);
        }
        self.switched_off = told;
        self.start_unclear = false;
        self.shares_this_tunnel();
        self.windows_ended(live);
    }

    /// Why the hotspot must not share the tunnel now: the core is gone, or it has its Kill Switch
    /// block and no guard.
    fn unguarded(&mut self) -> Option<Reason> {
        let guard = self.ports.guard();
        if !guard.core {
            Some(Reason::Vpn)
        } else if guard.block && guard.word != GuardWord::Armed {
            Some(Reason::Guard)
        } else {
            None
        }
    }

    /// D-26: under a Kill Switch block the guard lets names through for the usual addresses of the
    /// hotspot only, so one that does not get such an address within `RANGE_LIMIT` is given back.
    /// `Windows`: it went off meanwhile.
    fn outside_the_range(&mut self, first: &Live) -> Option<Reason> {
        if !self.ports.guard().block {
            return None;
        }
        let deadline = self.ports.now() + RANGE_LIMIT;
        let mut seen = first.hs_in_range;
        while seen != Some(true) {
            if self.shared.is_exiting() || !self.ports.guard().core {
                return Some(Reason::Vpn);
            }
            if self.ports.now() >= deadline {
                return Some(Reason::SubnetChanged);
            }
            self.ports.pause(POLL);
            self.beat();
            let mut live = self.live();
            if live.ts == TsWord::Trans {
                live = self.settled(STOP_LIMIT);
            }
            if live.ts == TsWord::Off {
                return Some(Reason::Windows);
            }
            seen = live.hs_in_range;
        }
        None
    }

    /// The hotspot shares the tunnel: `Applied` goes to disk and the binding is remembered. False
    /// when the record could not be written.
    fn bind(&mut self, now_live: &Live) -> bool {
        let Some(record) = self.record.clone() else {
            return false;
        };
        let applied = record.with_stage(Stage::Applied);
        if !self.ports.save(&applied) {
            return false;
        }
        self.record = Some(applied);
        self.binding = (now_live.fwd.tunnel, now_live.fwd.uplink);
        self.shares_this_tunnel();
        self.went_off = None;
        self.gap_since = None;
        self.down_since = None;
        self.doubt = None;
        // The path is proven anew with every binding.
        self.proof.restart();
        true
    }

    /// The hotspot shares the tunnel: record it, then tell.
    fn applied(&mut self, began: Instant, before: Live, now_live: Live) {
        if !self.bind(&now_live) {
            return self.finish(Some(Cause::of(Reason::Record)));
        }
        self.restarts = 0;
        self.came_up = Some(self.ports.now());
        let ms = self.ms_since(began);
        self.line(|n| lines::on(n, ms, before.devices, now_live.devices));
        self.show(Phase::On, None);
    }

    /// The end of an attempt or of the sharing: give back, verify, then clear the record.
    fn finish(&mut self, cause: Option<Cause>) {
        if let Some(cause) = cause {
            self.line(|n| lines::end(n, cause.word));
        }
        self.give_back(cause.and_then(|c| c.reason));
    }

    /// The restore of an end whose line is written already; `reason` is what it leaves behind.
    fn give_back(&mut self, reason: Option<Reason>) {
        // One more try has the reason of the first.
        let reason = reason.or(self.stuck.reason);
        let once_more = self.phase == Phase::Stuck;
        self.from_session = self.has_session();
        self.show(Phase::Ending, None);
        let (ok, _) = self.restore(false);
        if !ok {
            return self.stay_stuck(reason);
        }
        self.gap_since = None;
        self.restarts = 0;
        self.proof.restart();
        if std::mem::take(&mut self.prior_gone) {
            return self.left_off(Reason::PriorGone);
        }
        if std::mem::take(&mut self.switched_off) {
            return self.left_off(Reason::StaysOff);
        }
        // After a return that had failed nobody knows whose `off` this is.
        if once_more && reason != Some(Reason::Windows) && self.live().ts == TsWord::Off {
            return self.left_off(Reason::StaysOff);
        }
        self.leave_it(reason);
    }

    /// The hotspot is off by the app's hand, and the app does not turn it on again: that is up to its
    /// user, who is told.
    fn left_off(&mut self, reason: Reason) {
        self.line(|n| lines::end(n, reason.word()));
        self.stays_off(reason);
    }

    fn stays_off(&mut self, reason: Reason) {
        self.outside = false;
        self.show(Phase::Off, Some(reason));
        // No plate of the hotspot covers what the desktop says about a VPN that is away.
        self.untold = self.ports.vpn().status != VpnStatus::Connected;
        if self.shared.is_exiting() {
            return;
        }
        if self.untold {
            self.follow_watch(true);
        } else {
            self.notify(Notice::Off);
        }
    }

    /// The VPN is connected again and no hotspot was found beside it: its user learns now that the app
    /// left it off.
    fn tell_it_is_off(&mut self) {
        if self.look_due.is_none()
            && self.connected
            && self.is_left_off()
            && std::mem::take(&mut self.untold)
        {
            self.notify(Notice::Off);
        }
    }

    /// Gives the hotspot back as the record says. True only when Windows was read again and shows
    /// what was wanted, and the record is gone. `sweep` picks the line only.
    fn restore(&mut self, sweep: bool) -> (bool, Restore) {
        let Some(mut record) = self.record.clone() else {
            return (true, Restore::Nothing);
        };
        let began = self.ports.now();
        self.no_network = false;
        self.switched_off = false;
        let mut live = self.settled(START_LIMIT);
        if self.start_unclear && live.ts == TsWord::Off {
            live = self.stop_behind_the_start();
        }
        if self.watch == Watch::Seen
            && self.from_session
            && live.ts == TsWord::Off
            && record.was_on()
            && record.stage() == Stage::Applied
        {
            let vpn = self.ports.vpn();
            if self.went_with_the_tunnel(&vpn, &live) {
                record = self.is_to_come_back(record);
            }
        }
        // What the app did to the devices is known also when the flag cannot be read.
        if self.holding && live.fwd.hotspot.is_none() {
            live.fwd.hotspot = Some(false);
        }
        // The plan is made with the stage the record has now: Applied and an off hotspot means the
        // user or Windows ended it, and nothing is turned on again.
        let plan = match plan_restore(&record, live.ts, live.fwd, self.watch) {
            // It shares its ordinary connection, but not for long: the change is taken back too.
            Restore::Nothing if self.to_tunnel && record.is_in_place() => Restore::StopThenPrior,
            plan => plan,
        };
        let verified = match plan {
            Restore::Nothing | Restore::Leave => true,
            Restore::Retry => {
                // Without any connection Windows has no answer about a hotspot.
                self.no_network = live.ids.uplink_guid.is_none();
                false
            }
            action => self.carry_out(action, &record),
        };
        if verified {
            self.let_the_ordinary_go();
            self.shared.free_tunnel();
        }
        let cleared = verified && self.ports.clear();
        if cleared {
            self.record = None;
            self.start_unclear = false;
        } else if verified {
            // Given back, only the record stays.
            self.next_off_is_the_users(&record);
        }
        let ms = self.ms_since(began);
        if sweep {
            self.line(|n| lines::sweep(n, Some(plan), cleared));
        } else {
            self.line(|n| lines::restore(n, plan, cleared, ms));
        }
        (cleared, plan)
    }

    /// The start may still be running behind its timeout. A stop is queued behind it, but only a
    /// stop that answered 0 proves that nothing is behind it: after 6 (an operation is in
    /// progress), an error or a timeout the state is read on within the stop's limit, because the
    /// start may land, and one more stop is asked. If that does not answer 0 either, nothing is
    /// known: the state reads as unknown, so the restore keeps its record and is tried again later. A
    /// state that is not `off` any more is returned as it is, for the plan to deal with.
    fn stop_behind_the_start(&mut self) -> Live {
        let first = self.stop_hotspot();
        let live = self.wait_for(TsWord::Off, STOP_LIMIT);
        if first.word() == "ok" || live.ts != TsWord::Off {
            return live;
        }
        let began = self.ports.now();
        let live = loop {
            let live = self.live();
            if live.ts != TsWord::Off
                || self.ports.now().saturating_duration_since(began) >= STOP_LIMIT
            {
                break live;
            }
            self.ports.pause(POLL);
            self.beat();
        };
        if live.ts != TsWord::Off {
            return live;
        }
        let second = self.stop_hotspot();
        let mut live = self.wait_for(TsWord::Off, STOP_LIMIT);
        if second.word() != "ok" && live.ts == TsWord::Off {
            live.ts = TsWord::Unk;
        }
        live
    }

    /// The Windows part of a restore. The stage `Restoring` is on disk first, so a crash between
    /// the app's own stop and its own start is still given back. A hotspot that was off before
    /// loses nothing when the stage cannot be written; one that was on before is not touched.
    fn carry_out(&mut self, plan: Restore, record: &Record) -> bool {
        self.prior_gone = false;
        if plan == Restore::StopThenPrior && record.is_in_place() {
            if let Some(back) = self.back_in_place(record) {
                return back;
            }
        }
        if record.stage() != Stage::Restoring {
            // An `off` from here on is the app's own.
            let restoring = record.with_stage(Stage::Restoring).with_place(false);
            if self.ports.save(&restoring) {
                self.record = Some(restoring);
            } else if record.was_on() {
                return false;
            }
        }
        let live = match plan {
            Restore::Stop | Restore::StopThenPrior => {
                self.stop_hotspot();
                let after = self.wait_for(TsWord::Off, STOP_LIMIT);
                if after.ts != TsWord::Off {
                    self.next_off_is_the_users(record);
                    // A change to the tunnel that was still to come would have come by now.
                    self.to_tunnel = false;
                    // It stays on, and nobody comes back to its devices once the tries are over. While it is in
                    // transition nobody sees where they would go.
                    let held = self.holding || after.fwd.hotspot == Some(false);
                    if held && after.ts == TsWord::On {
                        self.let_the_ordinary_go();
                        self.let_pass(true);
                    }
                    return false;
                }
                // Off: no device is behind it any more.
                self.let_the_ordinary_go();
                self.leave_the_tunnel(after)
            }
            // It is off already: nobody has to wait for it before a core goes.
            _ => {
                let off = self.live();
                self.leave_the_tunnel(off)
            }
        };
        let live = match plan {
            Restore::StopThenPrior | Restore::StartPrior => {
                let Some(prior) = record.prior() else {
                    return false;
                };
                self.let_the_ordinary_go();
                let (started, uplink) = self.start_the_ordinary(prior);
                if started.not_started() {
                    // No profile. Only an adapter that is missing from the adapter list says that
                    // the connection is gone (an adapter that was unplugged): with no other in its
                    // place there is nothing to give back. With the adapter there, or the list
                    // unreadable, it is «not now»: `stuck` with the record, which is tried again.
                    if self.is_gone(prior) {
                        self.prior_gone = self.live().ts == TsWord::Off;
                        return self.prior_gone;
                    }
                    self.no_network = true;
                    return false;
                }
                match refusal(&started) {
                    // The router is there and the internet is not: nothing was started.
                    Some(Reason::Limited) => {
                        self.no_network = true;
                        return false;
                    }
                    Some(Reason::Wifi) => return false,
                    _ => {}
                }
                // An old flag of the tunnel may still read 1 at the first `on`.
                let (on, went_off) = self.comes_up(&started, |fwd| fwd.tunnel != Some(true));
                // Somebody may want it off (D-14), unless its connection went meanwhile.
                let same = uplink.is_some() && on.ids.uplink_guid == uplink;
                if went_off && same && self.is_the_first_off() {
                    self.next_off_is_the_users(record);
                    self.switched_off = true;
                    return true;
                }
                on
            }
            _ => live,
        };
        let back = match plan {
            Restore::Stop => live.ts == TsWord::Off,
            // Back as it was: on, and not through the tunnel.
            _ => live.ts == TsWord::On && live.fwd.tunnel != Some(true),
        };
        if !back && live.ts == TsWord::On {
            self.next_off_is_the_users(record);
        }
        back
    }

    /// A hotspot that stays on gets its ordinary connection back: the one this computer uses now, else the
    /// one of the record. `None`: it has to be restarted.
    fn back_in_place(&mut self, record: &Record) -> Option<bool> {
        self.asked = false;
        let source = self.live().ids.uplink_guid.or(record.prior());
        let shared = source.and_then(|source| {
            self.let_the_ordinary_go();
            self.share_in_place(Source::Ordinary(source), |fwd| {
                fwd.tunnel != Some(true) && fwd.uplink != Some(false)
            })
        });
        let live = match &shared {
            Some(live) => *live,
            None => self.readable(),
        };
        if live.ts == TsWord::Off {
            // Its user switched it off, and nothing is turned on (D-14). It may have been Windows all the
            // same once it was asked, so its user is told then.
            self.switched_off = self.asked;
            return Some(true);
        }
        shared.map(|live| live.ts == TsWord::On)
    }

    /// The hotspot is off: once Windows forwards the tunnel no more, its core may go.
    fn leave_the_tunnel(&mut self, off: Live) -> Live {
        let deadline = self.ports.now() + FLAGS_GONE;
        let mut live = off;
        while live.ts == TsWord::Off && live.fwd.tunnel == Some(true) && self.ports.now() < deadline
        {
            self.ports.pause(POLL);
            self.beat();
            live = self.live();
        }
        self.shared.free_tunnel();
        live
    }

    /// Starts the hotspot over the ordinary connection of this computer, and says which one that was at the
    /// call. A profile that is missing is waited for, up to `START_LIMIT` (the network may be away for a
    /// moment), but not when the connection is gone for good; the first call is written, and so is the one
    /// that finally reaches Windows. A missing profile is no call that changes anything, so the retries add
    /// nothing to the two that do.
    fn start_the_ordinary(&mut self, prior: u128) -> (OpOutcome, Option<u128>) {
        let (first, uplink) = self.start_over_now(prior);
        let first = self.logged(Call::StartPrior, first);
        if !first.not_started() {
            return (first, uplink);
        }
        let began = self.ports.now();
        let mut gone = None;
        while self.within(began, START_LIMIT) {
            if self.is_gone(prior) {
                let since = *gone.get_or_insert(self.ports.now());
                if !self.within(since, GONE_FOR) {
                    break;
                }
            } else {
                gone = None;
            }
            self.ports.pause(PRIOR_RETRY);
            self.beat();
            let (again, uplink) = self.start_over_now(prior);
            if !again.not_started() {
                return (self.logged(Call::StartPrior, again), uplink);
            }
        }
        (first, uplink)
    }

    /// One start over the connection this computer uses now: a laptop may have left its cable since the
    /// hotspot was moved. `prior`, the connection of the record, is asked when there is no other, or when
    /// Windows lists none for the other.
    fn start_over_now(&mut self, prior: u128) -> (OpOutcome, Option<u128>) {
        let uplink = self.live().ids.uplink_guid;
        if let Some(other) = uplink.filter(|guid| *guid != prior) {
            let outcome = self.ports.start_prior(other);
            if !outcome.not_started() {
                return (outcome, uplink);
            }
        }
        (self.ports.start_prior(prior), uplink)
    }

    /// Is the connection of the record gone for good, with no other in its place?
    fn is_gone(&mut self, prior: u128) -> bool {
        self.ports.adapter_exists(prior) == Some(false) && self.live().ids.uplink_guid.is_none()
    }

    /// The hotspot is on, or its stop was not confirmed: the stages of the app's own steps would
    /// read an `off` after this as «the app turned it off» and turn the hotspot on again. `Applied`
    /// reads it as the user's, and nothing is turned on. This run knows it even when the disk does
    /// not take it.
    fn next_off_is_the_users(&mut self, record: &Record) {
        let applied = record.with_stage(Stage::Applied);
        self.unsaved = !self.ports.save(&applied);
        self.record = Some(applied);
    }

    fn save_again(&mut self) {
        if std::mem::take(&mut self.unsaved) {
            let applied = self.record.clone();
            if let Some(record) = applied.filter(|record| record.stage() == Stage::Applied) {
                self.unsaved = !self.ports.save(&record);
            }
        }
    }

    /// Whether a sharing is running, so the worker has to look at it every tick.
    pub(crate) fn has_session(&self) -> bool {
        matches!(
            self.phase,
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked
        )
    }

    /// Whether the worker has something to look at every tick: a sharing, a hotspot that waits for its
    /// move, an end that did not work (its hotspot may still come on, late or by its user's hand), or a
    /// signal that could not be cleared: while it is set, the core holds back every hotspot.
    pub(crate) fn watching(&self) -> bool {
        self.has_session()
            || matches!(self.phase, Phase::Waiting | Phase::Stuck)
            || self.signal.is_some()
    }

    /// Once a second after a restore that did not work: it is tried again, each time later, and at once
    /// when the VPN ends, because the guard goes with its core, or when there is a network again. A hotspot
    /// that is seen on makes the next `off` its user's, and one that shares its own connection again leaves
    /// only the record to end. After `STUCK_TRIES` or `STUCK_LIMIT` a hotspot that the app turned off is
    /// left to its user.
    fn watch_stuck(&mut self) {
        self.beat();
        let Some(record) = self.record.clone() else {
            return;
        };
        let vpn = self.ports.vpn();
        self.vpn_edge(&vpn);
        self.follow_protection(&vpn);
        // It may come on at any moment, by the app or by its user, and beside a VPN only behind a guard.
        if self.is_to_share(&vpn) {
            self.raise_signal();
        } else {
            self.let_go();
        }
        let live = self.live();
        self.note_outside(&live);
        // A start through the tunnel that has landed late: its core may not go before it.
        if live.ts == TsWord::On && live.fwd.tunnel == Some(true) {
            self.shared.take_tunnel();
        }
        let as_before = plan_restore(&record, live.ts, live.fwd, self.watch) == Restore::Nothing;
        let reading = match live.ts {
            TsWord::Off => Reading::Off,
            TsWord::On if as_before => Reading::AsBefore,
            _ => Reading::Other,
        };
        let held = self.reads_for(reading);
        let its_users = record.stage() == Stage::Applied;
        if live.ts == TsWord::On && !its_users {
            self.next_off_is_the_users(&record);
        }
        let over = match reading {
            // A start of unknown end may still land, so `off` has to last as long as a start may take.
            Reading::Off => its_users && (!self.start_unclear || held >= START_LIMIT),
            // The flags may trail the state.
            Reading::AsBefore => held >= FLAGS_SETTLE,
            Reading::Other => false,
        };
        let ended = !self.runs(&vpn);
        let just_ended = !std::mem::replace(&mut self.stuck.ended, ended) && ended;
        let offline = live.ids.uplink_guid.is_none();
        if std::mem::replace(&mut self.stuck.offline, offline) && !offline {
            self.stuck.due = None;
        }
        // There is nothing to start it over, and Windows is not asked for that.
        let waits = offline && live.ts != TsWord::On && !its_users;
        let due = self.stuck.due.is_none_or(|due| self.ports.now() >= due);
        let late = self
            .stuck
            .since
            .is_some_and(|since| !self.within(since, STUCK_LIMIT));
        let spent = self.stuck.refused > STUCK_TRIES || late && !its_users;
        if over && (due || self.stuck.tries <= 1) {
            self.start_unclear = false;
            self.finish(None);
        } else if spent && reading == Reading::Off && !its_users {
            self.give_up(&record);
        } else if due && !spent && !waits || just_ended && live.ts == TsWord::On {
            self.finish(None);
        }
    }

    /// The app turned the hotspot off, and Windows does not turn it on again. An `off` is its user's from
    /// here on.
    fn give_up(&mut self, record: &Record) {
        self.next_off_is_the_users(record);
        self.start_unclear = false;
        if self.ports.clear() {
            self.record = None;
            self.left_off(Reason::StaysOff);
        } else {
            self.stay_stuck(self.stuck.reason);
        }
    }

    /// How long the hotspot has read like this. Two readings far apart say nothing about the time
    /// between them (the computer slept), so each step counts for two ticks at most.
    fn reads_for(&mut self, reading: Reading) -> Duration {
        let now = self.ports.now();
        let held = match self.stuck.last {
            Some((before, at, held)) if before == reading => {
                held + now.saturating_duration_since(at).min(TICK * 2)
            }
            _ => Duration::ZERO,
        };
        self.stuck.last = Some((reading, now, held));
        held
    }

    /// What the worker waits for besides a message: the next tick, else the look that is due.
    /// `None`: a message only, so an idle worker does no work at all.
    pub(crate) fn next_wait(&self) -> Option<Duration> {
        if self.owner.is_some() {
            return Some(POLL);
        }
        if self.watching() {
            // The switch flag goes down after the `Connected` event and sends none of its own.
            let back = self.parked.as_ref().and_then(|parked| parked.back);
            let soon = back.is_some_and(|at| self.within(at, RESUME_QUICK))
                || self.phase == Phase::Waiting
                    && self
                        .soon_until
                        .is_some_and(|until| self.ports.now() < until);
            return Some(if soon { POLL } else { TICK });
        }
        let now = self.ports.now();
        self.look_due.map(|due| due.saturating_duration_since(now))
    }

    /// The wait is over. The clock is not compared: the wait was the time to the look.
    pub(crate) fn on_timer(&mut self) {
        if self.owner.is_some() {
            self.owner_pass();
        } else if self.watching() {
            self.tick();
        } else {
            self.look();
        }
    }

    /// Once a second while a sharing runs: what the VPN does to it. The state is read, never the
    /// payload of an event, so a tick that came ten minutes late decides the same way.
    pub(crate) fn tick(&mut self) {
        self.save_again();
        match self.phase {
            Phase::Waiting => return self.watch_waiting(),
            Phase::Stuck => return self.watch_stuck(),
            // A signal that could not be cleared at the end.
            Phase::Off => return self.let_go(),
            Phase::Starting | Phase::Ending => return,
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked => {}
        }
        self.beat();
        let vpn = self.ports.vpn();
        self.vpn_edge(&vpn);
        // Before the reading, which is judged by what the core of now has.
        self.follow_protection(&vpn);
        let live = self.live();
        if self.phase == Phase::Parked {
            return self.watch_parked(&vpn, &live);
        }
        if live.ts == TsWord::Off {
            return self.windows_ended(&live);
        }
        self.note_the_tunnel(&live);
        let guard = self.ports.guard();
        let now = self.ports.now();
        self.refine_binding(&live, &vpn);
        let age = self.down_for(&vpn, now);
        let step = decide(self.phase, &vpn, age);
        // Windows is about to drop the hotspot by itself, one to five seconds after its tunnel. The
        // next core has a tunnel of its own, and the hotspot is started through that one anew.
        if self.tunnel_lost && step != Step::End && live.ts == TsWord::On {
            if !self.park("lost") {
                self.finish(Some(Cause::of(Reason::Timeout)));
            }
            return;
        }
        match step {
            Step::Stay => self.watch_over(&live, &guard, now),
            Step::Gap => {
                self.wait_for_the_vpn(Phase::Gap, &vpn, now);
                self.watch_over(&live, &guard, now);
            }
            Step::Hold => {
                self.wait_for_the_vpn(Phase::Held, &vpn, now);
                self.watch_over(&live, &guard, now);
            }
            Step::Reattach => {
                if !self.reattach() {
                    // The new core cannot answer yet: until it does, this is a gap like any other.
                    let guard = self.ports.guard();
                    self.watch_over(&live, &guard, now);
                }
            }
            Step::End => self.finish(Some(Cause::of(Reason::VpnEnded))),
        }
    }

    /// How long the VPN has been down. That is what `decide` weighs against the limit of a switch, not
    /// the time since the whole gap began: a server that answers late must not use it up.
    fn down_for(&mut self, vpn: &VpnFacts, now: Instant) -> Duration {
        match vpn.status {
            VpnStatus::Disconnecting | VpnStatus::Disconnected | VpnStatus::Error => {
                self.down_since.get_or_insert(now);
            }
            _ => self.down_since = None,
        }
        self.down_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    /// Somebody is about to stop the core, and its hotspot goes first. One that is on its way off
    /// already is read to its end before that: an `off` while the tunnel stands is its user's, and
    /// the app must not make it its own (D-14).
    fn park_before_the_core(&mut self) {
        let mut live = self.live();
        if live.ts == TsWord::Trans {
            live = self.settled(STOP_LIMIT);
        }
        match live.ts {
            TsWord::Off => self.windows_ended(&live),
            // Still on its way: a tick sees what came of it.
            TsWord::Trans => {}
            _ => {
                self.park("ordered");
            }
        }
    }

    /// The sharing waits for the next tunnel. A hotspot that hangs on its own connection stays on, and its
    /// devices are held (D-37). Any other one is turned off, and so is one whose devices cannot be held.
    /// The signal stays set: the next core arms itself from it before its adapter exists. False: the
    /// hotspot did not go off in time, and the sharing stays as it is.
    fn park(&mut self, why: &'static str) -> bool {
        self.is_in_place() && self.park_in_place(why) || self.park_off(why)
    }

    /// True also when its user switched the hotspot off meanwhile.
    fn park_in_place(&mut self, why: &'static str) -> bool {
        let vpn = self.ports.vpn();
        let began = self.ports.now();
        if self.hold_the_devices() {
            self.shared.free_tunnel();
            let ms = self.ms_since(began);
            self.line(|n| lines::park(n, why, &vpn, Rest::Paused, ms));
            self.now_parked();
            return true;
        }
        let live = self.settled(STOP_LIMIT);
        if live.ts == TsWord::Off {
            self.windows_ended(&live);
            return true;
        }
        false
    }

    /// A hotspot that was started through the tunnel is dropped by Windows seconds after that tunnel, so
    /// the app turns it off itself, before the tunnel goes.
    fn park_off(&mut self, why: &'static str) -> bool {
        // An `off` from here on is the app's own, also after a crash.
        if !self.intend() {
            self.finish(Some(Cause::of(Reason::Record)));
            return true;
        }
        // The window must not go on saying that the hotspot is on.
        if self.phase == Phase::On {
            self.show(Phase::Gap, None);
        }
        let vpn = self.ports.vpn();
        let began = self.ports.now();
        self.stop_hotspot();
        let live = self.wait_for(TsWord::Off, STOP_LIMIT);
        let off = live.ts == TsWord::Off;
        if off {
            self.leave_the_tunnel(live);
        }
        let ms = self.ms_since(began);
        let rest = if off { Rest::Off } else { Rest::Late };
        self.line(|n| lines::park(n, why, &vpn, rest, ms));
        if off {
            self.now_parked();
        }
        off
    }

    /// The record says `Intended` while the hotspot is off by the app's hand, and that it does not stay on.
    /// False when that could not be written.
    fn intend(&mut self) -> bool {
        let Some(record) = self.record.clone() else {
            return false;
        };
        if record.stage() == Stage::Intended && !record.is_in_place() {
            return true;
        }
        let intended = record.with_stage(Stage::Intended).with_place(false);
        let saved = self.ports.save(&intended);
        if saved {
            self.record = Some(intended);
        }
        saved
    }

    fn now_parked(&mut self) {
        self.gap_since = None;
        // The time of the stop is not the VPN's.
        self.down_since = None;
        self.doubt = None;
        self.restarts = 0;
        // It was on, so no start of it is under way any more.
        self.start_unclear = false;
        self.proof.restart();
        let now = self.ports.now();
        self.parked = Some(Parked {
            since: now,
            without: now,
            core_went: now,
            back: None,
            due: None,
            tries: 0,
            loose: 0,
        });
        self.show(Phase::Parked, None);
    }

    /// The held devices can go on again: Windows let them, or the move to the next tunnel was cut short.
    /// They are held anew, and the limits of the wait go on. False: that wait is over.
    fn hold_again(&mut self) -> bool {
        let times = self.parked.as_mut().map_or(0, |parked| {
            parked.loose = parked.loose.saturating_add(1);
            parked.loose
        });
        if times <= HOLDS && self.hold_the_devices() {
            self.shared.free_tunnel();
            return true;
        }
        let live = self.settled(STOP_LIMIT);
        if live.ts == TsWord::Off {
            self.windows_ended(&live);
        } else if !self.park_off("lost") {
            self.finish(Some(Cause::of(Reason::Timeout)));
        }
        false
    }

    /// Once a second while the sharing waits: what the VPN does to it.
    fn watch_parked(&mut self, vpn: &VpnFacts, live: &Live) {
        let paused = self.is_paused();
        match live.ts {
            TsWord::On if !paused => return self.left_to_its_user(),
            TsWord::Off if paused => return self.windows_ended(live),
            _ => {}
        }
        let loose = live.ts == TsWord::On && live.fwd.hotspot == Some(true);
        if loose && !self.hold_again() {
            return;
        }
        let clear = if paused { TsWord::On } else { TsWord::Off };
        let now = self.ports.now();
        let age = self.down_for(vpn, now);
        let mut away = false;
        if let Some(parked) = &mut self.parked {
            if vpn.status == VpnStatus::Connected {
                parked.back.get_or_insert(now);
            } else {
                // The next connection has its own tries.
                parked.back = None;
                parked.due = None;
                parked.tries = 0;
                // Nor is there anything to give back to the devices while the network itself is away.
                if live.ids.uplink_guid.is_none() {
                    parked.without = now;
                }
                away = now.saturating_duration_since(parked.without) >= AWAY_LIMIT;
            }
        }
        // Without a Kill Switch this computer is online now, and so are its devices (D-19).
        if away && !self.protected {
            return self.finish(Some(Cause::AWAY));
        }
        match decide(self.phase, vpn, age) {
            Step::End => self.finish(Some(Cause::of(Reason::VpnEnded))),
            Step::Reattach if live.ts == clear => self.resume(vpn, live),
            // Nothing is started without a clear state, and the wait for one has an end too.
            Step::Reattach if !self.vpn_came_back_within(RESUME_LIMIT) => {
                self.finish(Some(Cause::of(Reason::Timeout)));
            }
            _ => {}
        }
    }

    /// For a sharing that waits: is the VPN connected again, and for no longer than this?
    fn vpn_came_back_within(&self, limit: Duration) -> bool {
        let back = self.parked.as_ref().and_then(|parked| parked.back);
        back.is_some_and(|at| self.within(at, limit))
    }

    /// The hotspot is on, and the app did not turn it on: it is its user's again, a new one.
    fn left_to_its_user(&mut self) {
        self.line(|n| lines::end(n, Reason::Left.word()));
        if self.ports.clear() {
            self.record = None;
            self.leave_it(Some(Reason::Left));
        } else {
            if let Some(record) = self.record.clone() {
                self.next_off_is_the_users(&record);
            }
            self.stay_stuck(Some(Reason::Left));
        }
    }

    /// The VPN is back: the hotspot goes on again, through the tunnel of now.
    fn resume(&mut self, vpn: &VpnFacts, live: &Live) {
        let now = self.ports.now();
        let guard = self.ports.guard();
        let going = self.shared.core_is_going();
        let old = guard.pid == self.bound_core;
        let Some(parked) = &mut self.parked else {
            return;
        };
        if going {
            parked.core_went = now;
        }
        let ends = going || old && now.saturating_duration_since(parked.core_went) < OLD_CORE;
        if ends || !guard.core || !startable(vpn) || parked.due.is_some_and(|due| now < due) {
            return;
        }
        parked.tries += 1;
        let (since, tries) = (parked.since, parked.tries);
        if live.overlap {
            return self.finish(Some(Cause::of(Reason::SubnetOverlap)));
        }
        // The flags of the old tunnel or of another sharing of Windows. A hotspot that stayed on may share
        // nothing at all while it waits.
        let paused = self.is_paused();
        if !paused && looks_foreign(live) {
            return self.resume_later(Reason::Foreign);
        }
        match self.protect() {
            Ok(()) => {}
            Err(reason) => return self.resume_later(reason),
        }
        match self.move_to_tunnel(paused) {
            Moved::On(live) => {
                if !self.bind(&live) {
                    return self.finish(Some(Cause::of(Reason::Record)));
                }
                let ms = self.ms_since(since);
                self.line(|n| lines::resume(n, ms, tries));
                self.show(Phase::On, None);
            }
            Moved::SwitchedOff(live, told) => self.was_switched_off(&live, told),
            Moved::GaveBack(reason) => self.resume_later(reason),
            Moved::Unknown => self.stuck_unconfirmed(),
        }
    }

    /// The hotspot did not come back. What can pass is tried again for `RESUME_LIMIT`; a VPN that is
    /// not there is waited for as long as it takes.
    fn resume_later(&mut self, reason: Reason) {
        use Reason::{Foreign, Limited, NoProfile, Refused, Vpn};
        let passes = matches!(reason, Vpn | NoProfile | Limited | Refused | Foreign);
        // A tunnel this young may bring an error of Windows instead of an answer. The next try needs
        // the proof that nothing of this one can land any more.
        if passes && self.start_unclear {
            self.start_unclear = self.stop_behind_the_start().ts != TsWord::Off;
        }
        if !passes || self.start_unclear {
            return self.finish(Some(Cause::of(reason)));
        }
        // It got the tunnel, and that went meanwhile.
        let live = self.live();
        if self.is_paused() {
            if live.fwd.hotspot != Some(false) && !self.hold_again() {
                return;
            }
        } else if live.ts != TsWord::Off {
            if !self.park("lost") {
                self.finish(Some(Cause::of(Reason::Timeout)));
            }
            return;
        }
        self.shared.free_tunnel();
        if !self.vpn_came_back_within(RESUME_LIMIT) && reason != Vpn {
            return self.finish(Some(Cause::of(reason)));
        }
        let quick = self.vpn_came_back_within(RESUME_QUICK);
        let due = self.ports.now() + if quick { RESUME_SOON } else { RESUME_LATER };
        if let Some(parked) = &mut self.parked {
            parked.due = Some(due);
        }
    }

    /// The block of a core protects the sharing until a connected VPN runs a core without one.
    /// Between two cores nothing changes.
    fn follow_protection(&mut self, vpn: &VpnFacts) {
        let guard = self.ports.guard();
        if guard.block {
            self.protected = true;
        } else if guard.core && vpn.status == VpnStatus::Connected {
            self.protected = false;
        }
    }

    /// The guard goes with its core, and until the next one has its own the cable may be open to the
    /// devices. The gap table ends that after seconds; that it was so is written in every build, at
    /// its beginning and at its end. A reading that failed says neither. Once the signal is cleared
    /// the hotspot is its user's again.
    fn note_open(&mut self, live: &Live) {
        // A waiting hotspot is past the tunnel whatever it shares, also a connection that is not the
        // uplink.
        let past = cable_only(&live.fwd)
            || self.phase == Phase::Waiting
                && !tunnel_only(&live.fwd)
                && live.fwd.hotspot != Some(false);
        let cable = match live.ts {
            TsWord::Off => None,
            TsWord::On if live.fwd.uplink.is_some() => past.then_some(live.fwd),
            _ => return,
        };
        let facts = self.ports.guard();
        let at = self.ports.now();
        let promised = self.protected && self.signal.is_some();
        let armed = promised && facts.core && facts.word == GuardWord::Armed;
        let guard = armed.then_some(facts.pid);
        let last = self.last_look.replace(Look { at, cable, guard });
        let open = cable.filter(|_| promised && !armed);
        // A call of Windows can take ten seconds. When the guard goes during it, the way was open, even
        // if the hotspot is off by now or behind the guard of the next core. Held devices that go on again
        // may have done so before that guard stood.
        let paused = self.is_paused();
        let between = last
            .filter(|last| promised && last.guard != guard)
            .and_then(|last| {
                let before = last.cable.filter(|_| last.guard.is_some());
                before.or(cable.filter(|_| paused))
            });
        if let (None, Some(fwd)) = (self.open_since, open.or(between)) {
            // Nobody saw it begin. At the last look it was not open yet.
            self.open_since = Some(last.map_or(at, |last| last.at));
            let vpn = self.ports.vpn();
            // An armed guard is the one of the next core here: the devices had none.
            let seen = GuardFacts {
                core: facts.core && !armed,
                ..facts
            };
            self.line(|n| lines::open(n, &vpn, &seen, fwd));
        }
        if open.is_none() {
            self.open_is_over();
        }
    }

    fn open_is_over(&mut self) {
        if let Some(since) = self.open_since.take() {
            let ms = self.ms_since(since);
            self.line(|n| lines::open_over(n, ms));
        }
    }

    /// The end of a tick of a sharing that goes on: the gap table first, then the byte check.
    fn watch_over(&mut self, live: &Live, guard: &GuardFacts, now: Instant) {
        let rule = guard_doubt(self.phase, self.protected, guard, cable_only(&live.fwd));
        // One timer: another rule, or none, starts it anew.
        self.doubt = rule.map(|rule| match self.doubt {
            Some((since, held)) if held == rule => (since, rule),
            _ => (now, rule),
        });
        if let Some((since, rule)) = self.doubt {
            if now.saturating_duration_since(since) >= rule.after {
                return self.finish(Some(Cause::of(rule.reason)));
            }
        }
        self.measure(live, guard, now);
    }

    /// A binding taken before the tunnel's flag followed is replaced by the first settled reading,
    /// while the VPN has not been away: otherwise every healthy reconnect would look like a change.
    fn refine_binding(&mut self, live: &Live, vpn: &VpnFacts) {
        if self.phase == Phase::On
            && self.gap_since.is_none()
            && vpn.status == VpnStatus::Connected
            && !tunnel_only(&Fwd {
                tunnel: self.binding.0,
                uplink: self.binding.1,
                hotspot: None,
            })
            && live.ts == TsWord::On
            && tunnel_only(&live.fwd)
        {
            self.binding = (live.fwd.tunnel, live.fwd.uplink);
        }
    }

    /// One reading of the counters per tick. Two cable windows in a row or a flood end the sharing;
    /// while the VPN is away or replaced only a gap older than `GAP_STOP_AFTER` does.
    fn measure(&mut self, live: &Live, guard: &GuardFacts, now: Instant) {
        let readings = self.ports.octets(&live.ids);
        if let Some(bytes) = self.proof.meter.push(now, readings) {
            self.judged(bytes);
        }
        // An armed guard holds the devices of a gap back, so what looks like the cable is not
        // theirs. Without one these bytes end the gap even where the flags the gap table reads
        // are wrong.
        if self.phase != Phase::On && guard.core && guard.word == GuardWord::Armed {
            self.proof.cable = 0;
        }
        let may_stop = self.phase == Phase::On
            || self
                .gap_since
                .is_some_and(|since| now.saturating_duration_since(since) >= GAP_STOP_AFTER);
        if !may_stop {
            return;
        }
        if self.proof.runaway {
            self.finish(Some(Cause::of(Reason::Runaway)));
        } else if self.proof.cable >= CABLE_WINDOWS {
            self.finish(Some(Cause::of(Reason::Cable)));
        }
    }

    /// A window closed: the count of cable windows, and whether the last word was a flood.
    fn judged(&mut self, bytes: Bytes) {
        match bytes {
            Bytes::Cable => self.proof.cable = self.proof.cable.saturating_add(1),
            // A quiet window says nothing: it neither adds to the count nor breaks it.
            Bytes::Waiting => {}
            Bytes::Tunnel | Bytes::Unclear | Bytes::Runaway => self.proof.cable = 0,
        }
        if bytes != Bytes::Waiting {
            self.proof.runaway = bytes == Bytes::Runaway;
        }
    }

    /// A gap or a hold changes nothing in Windows: it is only noted, once per change of phase.
    fn wait_for_the_vpn(&mut self, phase: Phase, vpn: &VpnFacts, now: Instant) {
        self.gap_since.get_or_insert(now);
        if self.phase == Phase::On {
            // A gap begins: what the devices do is measured anew, whatever the tunnel does.
            self.proof.restart();
        }
        if self.phase != phase {
            self.line(|n| lines::gap(n, vpn.status, vpn.held));
            self.show(phase, None);
        }
    }

    /// The hotspot shares the tunnel of the core that runs now.
    fn shares_this_tunnel(&mut self) {
        self.bound_core = self.ports.guard().pid;
        self.tunnel_lost = false;
    }

    /// Notes that the tunnel the hotspot shares went: its core ended, another core has a tunnel of
    /// its own, or the adapter is gone while the core is still ending. A list that names no other
    /// adapter either could not be read.
    fn note_the_tunnel(&mut self, live: &Live) {
        let read = live.ids.uplink.is_some() || live.ids.hotspot.is_some();
        if self.ports.guard().pid != self.bound_core || (read && live.ids.tunnel.is_none()) {
            self.tunnel_lost = true;
        }
    }

    /// Did the tunnel take the hotspot along, which is off now? Windows drops it within seconds of
    /// its tunnel. As long as the tunnel stands, whoever switched the hotspot off wants it off
    /// (D-14), also while the VPN is ending: a stop of the app's own has its word in the record. One that
    /// hangs on its own connection does not need the tunnel.
    fn went_with_the_tunnel(&mut self, vpn: &VpnFacts, live: &Live) -> bool {
        self.note_the_tunnel(live);
        // A VPN that is down has no tunnel, also when nobody has noted the end of its core yet.
        !self.is_in_place() && (self.tunnel_lost || vpn.status == VpnStatus::Disconnected)
    }

    /// A hotspot that was on before and went with the tunnel is given back like after the app's own
    /// stop (D-13), and the record says so. When the disk does not take that, nothing is turned on.
    fn is_to_come_back(&mut self, record: Record) -> Record {
        let restoring = record.with_stage(Stage::Restoring);
        if !self.ports.save(&restoring) {
            return record;
        }
        self.record = Some(restoring.clone());
        restoring
    }

    /// The hotspot is off without a call of the app. One that went with its tunnel comes back with the
    /// VPN, like after the app's own stop. The user's `off` stays: the sharing ends, the record goes
    /// and nothing is turned on (D-14).
    fn windows_ended(&mut self, live: &Live) {
        self.shared.free_tunnel();
        let right_after_a_start = std::mem::take(&mut self.switched_off);
        // Read after the hotspot: the VPN can have ended while Windows was being asked.
        let vpn = self.ports.vpn();
        // A stop of the app that was too slow for its limit.
        let asked = self
            .record
            .as_ref()
            .is_some_and(|record| record.stage() == Stage::Intended);
        if asked || self.went_with_the_tunnel(&vpn, live) {
            if !self.intend() {
                return self.finish(Some(Cause::of(Reason::Record)));
            }
            self.line(|n| lines::park(n, "windows", &vpn, Rest::Off, 0));
            self.now_parked();
            return self.watch_parked(&vpn, live);
        }
        self.let_go();
        self.line(|n| lines::windows_end(n, &vpn));
        if self.ports.clear() {
            self.record = None;
            self.gap_since = None;
            self.restarts = 0;
            self.proof.restart();
            if right_after_a_start {
                self.stays_off(Reason::StaysOff);
            } else {
                self.show(Phase::Off, Some(Reason::Windows));
            }
        } else {
            self.stay_stuck(Some(Reason::Windows));
        }
    }

    /// Does the hotspot still share what it shared when the sharing came up?
    fn same_binding(&self, live: &Live) -> bool {
        live.fwd.tunnel == self.binding.0 && live.fwd.uplink == self.binding.1
    }

    /// The VPN is back after a gap or a hold (D-12). The flags are compared with the binding for
    /// up to `REATTACH_WINDOW`; equal means nothing is touched, different means one restart. False
    /// when nothing was decided because the core cannot answer now: the next tick asks again.
    fn reattach(&mut self) -> bool {
        // A new core has to confirm before the sharing counts again. The signal is set already.
        match self.protect() {
            Ok(()) => self.compare_the_binding(),
            Err(Reason::Vpn) => return false,
            Err(reason) => self.finish(Some(Cause::of(reason))),
        }
        true
    }

    fn compare_the_binding(&mut self) {
        let deadline = self.ports.now() + REATTACH_WINDOW;
        let live = loop {
            let live = self.live();
            let settled = live.ts == TsWord::On && self.same_binding(&live);
            if settled || live.ts != TsWord::On || self.ports.now() >= deadline {
                break live;
            }
            self.ports.pause(POLL);
            self.beat();
        };
        match live.ts {
            TsWord::Off => self.windows_ended(&live),
            // Not readable now: nothing is decided, the next tick asks again.
            TsWord::On => {
                // A stop that was asked and did not come in time left the record at `Intended`.
                let stopped = self
                    .record
                    .as_ref()
                    .is_some_and(|record| record.stage() != Stage::Applied);
                if self.same_binding(&live) && stopped && !self.bind(&live) {
                    self.finish(Some(Cause::of(Reason::Record)));
                } else if self.same_binding(&live) {
                    self.line(|n| lines::reattach(n, How::Kept));
                    self.shares_this_tunnel();
                    self.gap_since = None;
                    self.down_since = None;
                    self.doubt = None;
                    // The connection is new: the path is proven anew.
                    self.proof.restart();
                    self.show(Phase::On, None);
                } else if self.restarts >= RESTARTS_PER_SESSION {
                    self.line(|n| lines::reattach(n, How::Failed));
                    self.finish(Some(Cause::of(Reason::Refused)));
                } else {
                    self.restarts += 1;
                    self.restart();
                }
            }
            _ => {}
        }
    }

    /// The hotspot is brought to the tunnel once more. The record says `Intended` while it is off for that,
    /// so a crash between the stop and the start is still given back.
    fn restart(&mut self) {
        match self.move_to_tunnel(true) {
            Moved::On(live) => {
                if self.bind(&live) {
                    self.line(|n| lines::reattach(n, How::Restart));
                    self.show(Phase::On, None);
                } else {
                    self.line(|n| lines::reattach(n, How::Failed));
                    self.finish(Some(Cause::of(Reason::Record)));
                }
            }
            Moved::SwitchedOff(live, told) => {
                self.line(|n| lines::reattach(n, How::Failed));
                self.was_switched_off(&live, told);
            }
            Moved::GaveBack(reason) => {
                self.line(|n| lines::reattach(n, How::Failed));
                self.finish(Some(Cause::of(reason)));
            }
            Moved::Unknown => {
                self.line(|n| lines::reattach(n, How::Failed));
                self.stuck_unconfirmed();
            }
        }
    }

    /// The first job of the thread: a record left by an earlier run is given back before anything
    /// else. With no record nothing else is read. A record whose writer still runs is its to give
    /// back: the engine then waits in `ending`, and `owner_pass` comes back here.
    pub(crate) fn sweep(&mut self) {
        match self.load_the_record() {
            Loaded::Ours(record) if self.owner_lives(&record) => self.wait_for_owner(record),
            Loaded::Ours(record) => {
                self.no_owner();
                self.sweep_record(record);
            }
            Loaded::Dropped => {
                self.no_owner();
                self.line(|n| lines::sweep(n, None, true));
                self.show(Phase::Off, None);
            }
            Loaded::Unreadable => {
                self.no_owner();
                self.left_over = true;
                self.line(lines::sweep_unread);
                self.show(Phase::Off, None);
            }
            Loaded::None => {
                self.no_owner();
                self.show(Phase::Off, None);
            }
        }
    }

    /// Reads again while the file cannot be read, at most `RECORD_LIMIT`.
    fn load_the_record(&mut self) -> Loaded {
        let deadline = self.ports.now() + RECORD_LIMIT;
        loop {
            let loaded = self.ports.load();
            if !matches!(loaded, Loaded::Unreadable)
                || self.ports.now() >= deadline
                || self.shared.is_exiting()
            {
                return loaded;
            }
            self.ports.pause(POLL);
            self.beat();
        }
    }

    /// Gives back what a record of an earlier run says.
    fn sweep_record(&mut self, record: Record) {
        self.record = Some(record);
        self.watch = Watch::Unknown;
        self.show(Phase::Ending, None);
        let (ok, plan) = self.restore(true);
        if !ok {
            return self.stay_stuck(None);
        }
        if std::mem::take(&mut self.prior_gone) {
            return self.left_off(Reason::PriorGone);
        }
        if std::mem::take(&mut self.switched_off) {
            return self.left_off(Reason::StaysOff);
        }
        let reason = match plan {
            Restore::Stop | Restore::StopThenPrior | Restore::StartPrior => Some(Reason::Restored),
            Restore::Leave => Some(Reason::Left),
            Restore::Nothing | Restore::Retry => None,
        };
        // Only a hotspot that was turned on here is known to be on. A look finds any other.
        if matches!(plan, Restore::StopThenPrior | Restore::StartPrior) {
            self.leave_it(reason);
        } else {
            self.show(Phase::Off, reason);
        }
    }

    fn owner_lives(&mut self, record: &Record) -> bool {
        record
            .owner_process()
            .is_some_and(|(pid, started)| self.ports.owner_alive(pid, started))
    }

    /// The wait is a state of the loop, not a wait inside a call: the worker goes on answering.
    fn wait_for_owner(&mut self, record: Record) {
        self.owner = Some(record);
        if self.owner_until.is_none() {
            self.owner_until = Some(self.ports.now() + OWNER_LIMIT);
        }
        self.shared.set_owner_wait(true);
        self.show(Phase::Ending, None);
    }

    fn no_owner(&mut self) {
        self.owner = None;
        self.owner_until = None;
        self.left_over = false;
        self.shared.set_owner_wait(false);
    }

    /// One look at the writer of the record.
    fn owner_pass(&mut self) {
        self.beat();
        // A closing app leaves the record to the next start.
        if self.shared.is_exiting() {
            return;
        }
        let Some(record) = self.owner.clone() else {
            return;
        };
        if !self.owner_lives(&record) {
            // It may have given back and cleared the record: read again.
            return self.sweep();
        }
        if self
            .owner_until
            .is_some_and(|until| self.ports.now() >= until)
        {
            self.no_owner();
            self.left_over = true;
            self.line(lines::sweep_left);
            self.show(Phase::Off, None);
        }
    }
}

/// What the worker waits for next.
enum Event {
    Message(Msg),
    Tick,
    Closed,
}

/// With something to wait for, the wait ends after `wait` at the latest; without it it is for a
/// message only, so an idle worker does no work at all.
fn next_event(receiver: &mpsc::Receiver<Msg>, wait: Option<Duration>) -> Event {
    match wait {
        Some(wait) => match receiver.recv_timeout(wait) {
            Ok(msg) => Event::Message(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => Event::Tick,
            Err(mpsc::RecvTimeoutError::Disconnected) => Event::Closed,
        },
        None => receiver.recv().map_or(Event::Closed, Event::Message),
    }
}

/// The sweep alone, for a process that runs no loop.
pub(crate) fn sweep_once<P: Ports>(shared: Arc<Shared>, make_ports: impl FnOnce(Arc<Shared>) -> P) {
    let mut engine = Engine::new(make_ports(Arc::clone(&shared)), shared);
    engine.sweep();
}

/// The loop of the worker thread: the sweep first, then messages and ticks, until nobody can send
/// any more.
pub(crate) fn run<P: Ports>(
    shared: Arc<Shared>,
    receiver: mpsc::Receiver<Msg>,
    make_ports: impl FnOnce() -> P,
) {
    let mut engine = Engine::new(make_ports(), shared);
    engine.sweep();
    loop {
        match next_event(&receiver, engine.next_wait()) {
            Event::Message(msg) => engine.handle(msg),
            Event::Tick => engine.on_timer(),
            Event::Closed => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::super::machine::SWITCH_GAP_LIMIT;
    use super::super::testkit::{
        connected, not_started, ok, plain_glance, status, timed_out, Fake, Step, World, ARMED,
        CABLE, FAILED, RADIO, RELEASED,
    };
    use super::super::verify::Sums;
    use super::super::{CoreGoes, Support};
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    fn engine(fake: &Fake) -> (Engine<Fake>, Arc<Shared>) {
        let (shared, _receiver) = Shared::new();
        (Engine::new(fake.clone(), Arc::clone(&shared)), shared)
    }

    fn view(shared: &Shared) -> (Phase, Option<Reason>) {
        let data = shared.data_at(Instant::now());
        (data.phase, data.reason)
    }

    fn record(stage: Stage, was_on: bool) -> Record {
        Record::new(stage, was_on, was_on.then_some(CABLE)).expect("the SID of the test account")
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// The user switches the setting.
    fn switch(e: &mut Engine<Fake>, on: bool) {
        e.shared.wanted.store(on, Ordering::SeqCst);
        e.handle(Msg::Setting);
    }

    /// The app closes.
    fn closes(e: &mut Engine<Fake>) {
        e.shared.begin_exit();
        e.handle(Msg::Exit);
    }

    /// The two ends by the user's hand: the setting goes off, or the app closes.
    fn press(e: &mut Engine<Fake>, what: Msg) {
        if what == Msg::Exit {
            closes(e);
        } else {
            switch(e, false);
        }
    }

    /// The user's hotspot is on beside the VPN with the setting on, and the worker does what it does
    /// then: the look, the short wait, the move.
    fn share(fake: &Fake, e: &mut Engine<Fake>) {
        if fake.hotspot() == TsWord::Off {
            fake.hotspot_on_over_the_cable();
        }
        if !e.shared.is_wanted() {
            switch(e, true);
        }
        if e.phase == Phase::Off {
            e.look();
        }
        if let Some(due) = e.moves.due {
            fake.advance(due.saturating_duration_since(fake.now()));
        }
        e.tick();
    }

    /// Why the last move or sharing ended, as the log says it.
    fn ended(fake: &Fake) -> Option<String> {
        let lines = fake.lines();
        let last = lines.iter().rfind(|line| line.contains(" ev=end why="));
        last.and_then(|line| line.split(" why=").nth(1))
            .and_then(|tail| tail.split(' ').next())
            .map(str::to_string)
    }

    /// The hotspot waits for its next move, and the last one failed for `reason`.
    fn waits_after(fake: &Fake, shared: &Shared, reason: Reason) -> bool {
        view(shared) == (Phase::Waiting, None) && ended(fake).as_deref() == Some(reason.word())
    }

    /// How long the engine kept reading the state after `call` came back.
    fn waited_after(fake: &Fake, call: &str) -> Duration {
        let world = fake.0.borrow();
        let at = world
            .trace
            .iter()
            .position(|(_, what)| what == call)
            .expect("the call was made");
        let began = world.trace[at].0;
        let mut last = began;
        for (when, what) in &world.trace[at + 1..] {
            match what.as_str() {
                "live" => last = *when,
                "pause" | "line" => {}
                _ => break,
            }
        }
        last - began
    }

    #[test]
    fn the_record_is_on_disk_before_windows_is_touched() {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(
            fake.calls(),
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));

        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(
            fake.calls(),
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );
        assert_eq!(view(&shared), (Phase::On, None));
        let stored = fake.0.borrow().stored.clone().expect("a record");
        assert!(stored.was_on() && stored.prior() == Some(CABLE));
    }

    #[test]
    fn a_record_that_cannot_be_written_means_no_move() {
        let fake = Fake::new();
        fake.0.borrow_mut().fail_save.push(Stage::Intended);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(fake.calls(), ["save:intended"], "no Windows call");
        assert_eq!(ended(&fake).as_deref(), Some("record"));
        // It would end the same way again: told at once, and not tried again.
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Record)));
        assert!(!run_for(&fake, &mut e, 120));
        assert_eq!(fake.count("save:intended"), 1);
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.stored_stage(), None);
    }

    #[test]
    fn a_refused_start_gives_everything_back() {
        for (code, reason) in [
            (8, Reason::Limited),
            (3, Reason::Wifi),
            (1, Reason::Refused),
            (9, Reason::Refused),
        ] {
            let fake = Fake::new();
            fake.queue_start(Step::nothing_happens(status(code)));
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(
                fake.calls(),
                [
                    "save:intended",
                    "stop",
                    "start:tunnel",
                    "save:restoring",
                    "start:prior",
                    "clear"
                ],
                "status {code}"
            );
            assert!(waits_after(&fake, &shared, reason), "status {code}");
            back_on_its_cable(&fake);
        }

        // An outright failure with a code and no status is a refusal too.
        let fake = Fake::new();
        let failed = OpOutcome {
            timed_out: false,
            status: None,
            code: Some(ErrCode::from_hresult(-2_147_024_891)),
            ms: 3,
        };
        assert_eq!(failed.word(), "err");
        fake.queue_start(Step::nothing_happens(failed));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Refused));
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_start_that_never_reached_windows_has_a_word_of_its_own() {
        // No profile of the tunnel to start through: Windows was never asked, so it did not refuse.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(not_started()));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::NoProfile));
        assert_eq!(
            fake.calls(),
            [
                "save:intended",
                "stop",
                "start:tunnel",
                "save:restoring",
                "start:prior",
                "clear"
            ]
        );
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=end why=noprofile")));
        // A refusal by Windows keeps its own word.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(status(1)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Refused));
    }

    #[test]
    fn the_state_is_read_again_after_a_timeout() {
        // (1) A start that timed out but is on: a started sharing, record Applied.
        let fake = Fake::new();
        fake.queue_start(Step::later(timed_out(15_000), secs(3)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None), "on after a timeout");
        assert_eq!(
            fake.calls(),
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));

        // (2) One that is off is given back with the reason `timeout`.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(timed_out(15_000)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(
            fake.calls(),
            [
                "save:intended",
                "stop",
                "start:tunnel",
                "stop",
                "save:restoring",
                "start:prior",
                "clear"
            ],
            "a start that may still be running is stopped once before its record goes"
        );

        // (3) One still unknown at the limit is `stuck` and keeps the record.
        let fake = Fake::new();
        fake.queue_start(Step::becomes(timed_out(15_000), TsWord::Unk));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(
            fake.calls(),
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );
        assert_eq!(
            fake.stored_stage(),
            Some(Stage::Applied),
            "an off hotspot after this is the user's"
        );

        // (4a) A stop that timed out but is off counts as stopped: the start goes on.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.queue_stop(Step::later(timed_out(10_000), secs(2)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(
            fake.calls(),
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );

        // (4b) One still on, as before: cleared with the reason `timeout`.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(fake.calls(), ["save:intended", "stop", "clear"]);

        // (4c) One still on and anything else than before keeps the record.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        fake.queue_stop(Step::nothing_happens(ok(5)));
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "stop" && world.live.fwd.tunnel == Some(false) {
                world.live.fwd.tunnel = Some(true);
                world.live.fwd.uplink = Some(false);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("clear"), 0);
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));
    }

    #[test]
    fn a_start_with_no_clear_end_is_stopped_once_before_its_record_goes() {
        // Windows hangs for 46 s and then starts the hotspot, long after the engine gave up. A stop
        // asked after the give-up runs behind the start, so the record may go only after it.
        let fake = Fake::new();
        fake.queue_start(Step::later(timed_out(15_000), secs(31)));
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "stop" {
                world.due.clear();
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(
            fake.calls(),
            [
                "save:intended",
                "stop",
                "start:tunnel",
                "stop",
                "save:restoring",
                "start:prior",
                "clear"
            ],
            "one stop, then the fresh read, then the way back"
        );
        back_on_its_cable(&fake);

        // The unreadable status and Windows' `in progress` (6) are no clear ends either.
        let failed = OpOutcome {
            timed_out: false,
            status: None,
            code: Some(ErrCode::from_hresult(-2_147_024_891)),
            ms: 3,
        };
        for outcome in [status(6), failed] {
            let fake = Fake::new();
            fake.queue_start(Step::nothing_happens(outcome));
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert!(waits_after(&fake, &shared, Reason::Refused));
            assert_eq!(
                fake.calls(),
                [
                    "save:intended",
                    "stop",
                    "start:tunnel",
                    "stop",
                    "save:restoring",
                    "start:prior",
                    "clear"
                ],
                "{outcome:?}"
            );
        }

        // A status that says plainly `no` needs no extra stop.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(status(8)));
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(fake.count("stop"), 1, "only the one of the move");

        // When the stop does not bring `off`, the record stays and the window says `stuck`.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(timed_out(15_000)));
        fake.queue_stop(Step::at_once(ok(10)));
        fake.queue_stop(Step::becomes(ok(5), TsWord::Unk));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("clear"), 0);
        assert_eq!(fake.stored_stage(), Some(Stage::Intended));
    }

    #[test]
    fn no_wait_is_shorter_than_its_operation() {
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(ok(0)));
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waited_after(&fake, "start:tunnel") >= START_LIMIT);

        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.queue_stop(Step::nothing_happens(ok(0)));
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waited_after(&fake, "stop") >= STOP_LIMIT);
        assert!(
            waited_after(&fake, "stop") < START_LIMIT,
            "each has its own limit"
        );
    }

    #[test]
    fn the_setting_restores_exactly_once() {
        let (fake, mut e, shared) = started();
        for _ in 0..3 {
            switch(&mut e, false);
        }
        assert_eq!(
            fake.calls(),
            [
                "save:intended",
                "stop",
                "start:tunnel",
                "save:applied",
                "save:restoring",
                "stop",
                "start:prior",
                "clear"
            ]
        );
        assert_eq!(view(&shared), (Phase::Off, None));
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_failed_restore_keeps_the_record_and_can_be_retried() {
        let (fake, mut e, shared) = started();
        fake.queue_stop(Step::nothing_happens(ok(5)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("clear"), 0, "the record stays");
        assert_eq!(
            fake.stored_stage(),
            Some(Stage::Applied),
            "an unconfirmed stop leaves the stage that reads an off hotspot as the user's"
        );
        // Nothing new is begun over that record: the hotspot is given back first, and this time it works.
        switch(&mut e, true);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("start:tunnel"), 1);
        ticks(&fake, &mut e, 1);
        back_on_its_cable(&fake);
        assert_eq!(fake.count("clear"), 1);
        ticks(&fake, &mut e, 5);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.count("start:tunnel"), 2);
    }

    /// Windows refused so often that nobody asks it any more. Its user who turns the setting on again asks,
    /// and so does a new connection.
    #[test]
    fn a_hotspot_that_nobody_tries_to_give_back_any_more_gets_another_try() {
        for by_its_user in [false, true] {
            let what = format!("by its user: {by_its_user}");
            let (fake, mut e, shared) = in_place(false);
            for _ in 0..20 {
                fake.queue_point(Step::nothing_happens(status(1)));
                fake.queue_stop(Step::nothing_happens(status(1)));
            }
            switch(&mut e, false);
            run_for(&fake, &mut e, 3600);
            let before = fake.calls().len();
            run_for(&fake, &mut e, 3600);
            assert_eq!(view(&shared), (Phase::Stuck, None), "{what}");
            assert_eq!(fake.calls().len(), before, "{what}: it was given up");
            fake.0.borrow_mut().points.clear();
            fake.0.borrow_mut().stops.clear();
            if by_its_user {
                switch(&mut e, true);
            } else {
                fake.set_vpn(vpn(VpnStatus::Reconnecting));
                ticks(&fake, &mut e, 1);
                fake.set_vpn(connected());
            }
            ticks(&fake, &mut e, 10);
            if by_its_user {
                assert_eq!(view(&shared), (Phase::On, None), "{what}");
                on_the_tunnel(&fake, &what);
            } else {
                assert_eq!(view(&shared), (Phase::Off, None), "{what}");
                assert_eq!(fake.stored_stage(), None, "{what}");
                assert_eq!(fake.fwd().uplink, Some(true), "{what}");
            }
            assert_eq!(fake.hotspot(), TsWord::On, "{what}");
        }
    }

    #[test]
    fn a_hotspot_the_user_switched_off_after_a_failed_stop_is_not_turned_on_again() {
        for way in [Msg::Setting, Msg::Exit] {
            // The hotspot was on before. The app's stop at the end of the sharing does not work.
            let fake = Fake::new();
            fake.hotspot_on_over_the_cable();
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Stuck, None));
            assert_eq!(
                fake.stored_stage(),
                Some(Stage::Applied),
                "an unconfirmed stop is not an «app turned it off»"
            );
            // The window said: switch it off in Windows. The user does.
            fake.turn_hotspot_off_outside();
            press(&mut e, way);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
            assert_eq!(fake.count("start:prior"), 0, "nothing is turned on again");
            assert_eq!(fake.hotspot(), TsWord::Off);
            assert_eq!(fake.stored_stage(), None);
        }

        // The same for the next start of the app: the record that stayed says Applied.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        switch(&mut e, false);
        let kept = fake.0.borrow().stored.clone().expect("the record stays");
        let next = Fake::new();
        next.turn_hotspot_off_outside();
        next.load_next(Loaded::Ours(kept));
        let (mut e, shared) = engine(&next);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(next.count("start:prior"), 0);
    }

    #[test]
    fn a_prior_connection_that_is_gone_ends_with_the_hotspot_off_and_the_record_cleared() {
        // The hotspot shared a USB adapter that is unplugged now: no profile, nothing to start.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.prior_adapter_gone();
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::PriorGone)));
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(
            fake.stored_stage(),
            None,
            "nothing that the next sharing would have to look at first"
        );
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=end why=prior_gone")));
        // With a connection the next one can come up.
        fake.online();
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));

        // A sweep that finds the same: the hotspot was off, the app's stop left it so.
        let fake = Fake::new();
        fake.prior_adapter_gone();
        fake.load_next(Loaded::Ours(record(Stage::Intended, true)));
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::PriorGone)));
        assert_eq!(fake.stored_stage(), None);
        assert_eq!(fake.hotspot(), TsWord::Off);
    }

    /// What the NEXT start of the app does with the record that is left: a new world in which
    /// the hotspot reads as given, the record loaded, the sweep run. `None` when no record is left.
    fn next_start(
        kept: &Fake,
        ts: TsWord,
        tunnel: Option<bool>,
        uplink: Option<bool>,
    ) -> Option<(Fake, (Phase, Option<Reason>))> {
        let record = kept.0.borrow().stored.clone()?;
        let next = Fake::new();
        next.set_live(ts, tunnel, uplink);
        next.load_next(Loaded::Ours(record));
        let (mut e, shared) = engine(&next);
        e.sweep();
        let seen = view(&shared);
        Some((next, seen))
    }

    #[test]
    fn at_the_tray_exit_the_end_of_the_core_says_whether_the_hotspot_went_with_it() {
        // `quit_now` raises `disconnecting`, kills the core and writes no status.
        let quitting = VpnFacts {
            disconnecting: true,
            ..connected()
        };
        // The core still runs: whoever switched the hotspot off wants it off.
        for (way, meet) in WAYS {
            let (fake, mut e, shared) = started();
            fake.set_vpn(quitting);
            fake.turn_hotspot_off_outside();
            meet(&mut e);
            assert_eq!(view(&shared).0, Phase::Off, "{way}");
            assert_eq!(fake.count("start:prior"), 0, "{way}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{way}");
        }

        // The core is gone, and the hotspot with it. A tick may come before the exit.
        for ticked in [false, true] {
            let (fake, mut e, shared) = started();
            fake.set_vpn(quitting);
            fake.core_ends();
            fake.turn_hotspot_off_outside();
            if ticked {
                e.tick();
                assert_eq!(view(&shared), (Phase::Parked, None));
                assert_eq!(fake.count("start:prior"), 0);
            }
            closes(&mut e);
            assert_eq!(view(&shared), (Phase::Off, None));
            assert_eq!(fake.count("start:prior"), 1);
            assert!(shared.gate().exit_done);
            back_on_its_cable(&fake);
            assert!(next_start(&fake, TsWord::On, Some(false), Some(true)).is_none());
        }
    }

    #[test]
    fn a_hotspot_switched_off_on_the_advice_of_stuck_is_never_turned_on_again() {
        // (a) The sharing ended with the VPN, the stop of the restore timed out: `stuck`. The VPN
        // is `Disconnected` and the user switches the hotspot off as the window says.
        for way in [Msg::Setting, Msg::Exit] {
            let (fake, mut e, shared) = started();
            fake.set_vpn(vpn(VpnStatus::Reconnecting));
            e.tick();
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
            e.tick();
            assert_eq!(view(&shared), (Phase::Stuck, None));
            fake.turn_hotspot_off_outside();
            press(&mut e, way);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
            assert_eq!(fake.count("start:prior"), 0, "nothing is turned on again");
            assert_eq!(fake.hotspot(), TsWord::Off);
            assert_eq!(fake.stored_stage(), None);
        }

        // (b) The gap of the session is left behind, the VPN is back, the user presses.
        let (fake, mut e, shared) = started();
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        e.tick();
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        fake.set_vpn(connected());
        fake.turn_hotspot_off_outside();
        switch(&mut e, false);
        assert_eq!(fake.count("start:prior"), 0);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));

        // (c) The next start of the app with the record a stuck sharing leaves.
        let (fake, mut e, shared) = started();
        fake.set_vpn(vpn(VpnStatus::Disconnected));
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        let (next, seen) =
            next_start(&fake, TsWord::Off, Some(false), Some(false)).expect("the record stays");
        assert_eq!(seen, (Phase::Off, None));
        assert_eq!(next.count("start:prior"), 0);
    }

    #[test]
    fn a_start_whose_state_stays_unknown_leaves_a_record_that_reads_off_as_the_users() {
        // The hotspot was on, the start ends unknown: `stuck`, and the window advises to switch
        // the hotspot off in Windows. The stage is `Applied`, not `Intended`.
        for way in [Msg::Setting, Msg::Exit] {
            let fake = Fake::new();
            fake.hotspot_on_over_the_cable();
            fake.queue_start(Step::becomes(timed_out(15_000), TsWord::Unk));
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Stuck, None));
            assert_eq!(fake.stored_stage(), Some(Stage::Applied));
            // The next start of the app, before anyone did anything: the hotspot reads off.
            let (next, seen) =
                next_start(&fake, TsWord::Off, Some(false), Some(false)).expect("the record stays");
            assert_eq!(seen, (Phase::Off, None));
            assert_eq!(next.count("start:prior"), 0);
            // The user switches it off; this run's press or exit.
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            fake.turn_hotspot_off_outside();
            press(&mut e, way);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
            assert_eq!(fake.count("start:prior"), 0);
        }
    }

    #[test]
    fn only_an_extra_stop_that_answers_0_proves_that_no_start_is_left_behind() {
        // The start hangs; the engine gives up at 30 s. The extra stop answers 6 (an operation is
        // in progress) at once, with the state still `off`, and the start lands 5 s later.
        let fake = Fake::new();
        fake.queue_start(Step::later(timed_out(15_000), secs(20)));
        fake.queue_stop(Step::at_once(ok(10)));
        fake.queue_stop(Step::nothing_happens(status(6)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(
            fake.calls(),
            [
                "save:intended",
                "stop",
                "start:tunnel",
                "stop",
                "save:restoring",
                "stop",
                "start:prior",
                "clear"
            ],
            "the late start was seen and stopped before the record went"
        );
        back_on_its_cable(&fake);

        // A stop that timed out, then one that answers 0: that one proves it.
        let fake = Fake::new();
        fake.queue_start(Step::nothing_happens(timed_out(15_000)));
        fake.queue_stop(Step::at_once(ok(10)));
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(fake.count("stop"), 3);
        assert_eq!(fake.count("clear"), 1);

        // Neither stop answers 0 and the start has not landed: nothing is proven. `stuck`, record kept.
        let fake = Fake::new();
        fake.queue_start(Step::later(timed_out(15_000), secs(60)));
        fake.queue_stop(Step::at_once(ok(10)));
        fake.queue_stop(Step::nothing_happens(status(6)));
        fake.queue_stop(Step::nothing_happens(status(6)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("stop"), 3, "one more stop, not a loop");
        assert_eq!(fake.count("clear"), 0);
        assert_eq!(fake.stored_stage(), Some(Stage::Intended));
        // The next start of the app finds the start that landed since, and gives the hotspot back.
        let (next, seen) =
            next_start(&fake, TsWord::On, Some(true), Some(false)).expect("the record is kept");
        assert_eq!(seen, (Phase::Waiting, None));
        back_on_its_cable(&next);
    }

    #[test]
    fn a_prior_connection_that_is_away_for_a_moment_is_waited_for_and_never_called_gone() {
        // The profile is back after 5 s: the hotspot is given back.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.prior_profile_back_in(secs(5));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        back_on_its_cable(&fake);
        assert_eq!(fake.count("start:prior"), 1, "one start, after the wait");

        // The adapter is there and the profile never comes within the limit: `stuck`, record kept.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.prior_profile_back_in(secs(100_000));
        let before = fake.0.borrow().elapsed;
        switch(&mut e, false);
        let waited = fake.0.borrow().elapsed - before;
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(
            waited >= START_LIMIT && waited < START_LIMIT * 2,
            "{waited:?}"
        );
        assert_eq!(fake.stored_stage(), Some(Stage::Restoring));
        assert_eq!(fake.count("clear"), 0);
        assert_eq!(fake.hotspot(), TsWord::Off);
        // The next try finds the network back.
        fake.prior_profile_back_in(Duration::ZERO);
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        back_on_its_cable(&fake);

        // The next start of the app finds the same record and finishes it when the network is up,
        // and keeps it while it is not.
        let (fake, mut e, _shared) = {
            let fake = Fake::new();
            fake.hotspot_on_over_the_cable();
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            fake.prior_profile_back_in(secs(100_000));
            switch(&mut e, false);
            (fake, e, shared)
        };
        let _ = &mut e;
        let kept = fake.0.borrow().stored.clone().expect("kept");
        let at_logon = Fake::new();
        at_logon.prior_profile_back_in(secs(100_000));
        at_logon.load_next(Loaded::Ours(kept.clone()));
        let (mut e, shared) = engine(&at_logon);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Stuck, None), "network not up yet");
        assert_eq!(at_logon.stored_stage(), Some(Stage::Restoring));
        let later = Fake::new();
        later.load_next(Loaded::Ours(kept));
        let (mut e, shared) = engine(&later);
        e.sweep();
        // The VPN runs in this world, so the hotspot waits for its move right away.
        assert_eq!(view(&shared), (Phase::Waiting, None));
        back_on_its_cable(&later);

        // An adapter list that cannot be read is no proof of anything either.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.prior_profile_back_in(secs(100_000));
        fake.0.borrow_mut().prior_adapter = None;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.stored_stage(), Some(Stage::Restoring));
    }

    #[test]
    fn a_cable_flag_that_clears_late_does_not_stay_in_the_binding() {
        // At the first `on` Windows shares the tunnel and still the cable; the cable's flag clears
        // 2 s later. The binding is the settled picture (tunnel 1, cable not 1).
        let fake = Fake::new();
        fake.queue_start(Step::at_once(ok(10)).flags_follow(secs(2)));
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "start:tunnel" {
                world.live.fwd.tunnel = Some(true);
                world.live.fwd.uplink = Some(true);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        let before = fake.calls();
        reconnect_with(&fake, &mut e, (true, false));
        assert_eq!(
            fake.calls(),
            before,
            "the healthy hotspot is kept, not restarted"
        );

        // The same when the cable's flag clears only after the wait: the later reading replaces it.
        let fake = Fake::new();
        fake.queue_start(Step::at_once(ok(10)).flags_follow(secs(30)));
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "start:tunnel" {
                world.live.fwd.tunnel = Some(true);
                world.live.fwd.uplink = Some(true);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        fake.advance(secs(31));
        e.tick();
        e.tick();
        let before = fake.calls();
        reconnect_with(&fake, &mut e, (true, false));
        assert_eq!(fake.calls(), before);
    }

    #[test]
    fn a_record_that_cannot_be_cleared_is_not_a_finished_restore() {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.0.borrow_mut().clear_ok = false;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        fake.0.borrow_mut().clear_ok = true;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.count("stop"), 2, "it had been given back already");
    }

    #[test]
    fn a_hotspot_that_was_on_is_not_touched_when_the_restoring_stage_cannot_be_written() {
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        fake.0.borrow_mut().fail_save.push(Stage::Restoring);
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("stop"), 1, "only the stop of the start");
        assert_eq!(fake.count("start:prior"), 0);
    }

    #[test]
    fn the_sweep_without_a_record_reads_nothing() {
        let fake = Fake::new();
        fake.0.borrow_mut().only_load = true;
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(fake.calls(), ["load"]);
        assert_eq!(view(&shared), (Phase::Off, None));
    }

    #[test]
    fn the_sweep_follows_the_table() {
        // (what, stage, was on, state, tunnel, uplink, calls, reason, hotspot after)
        type Case = (
            &'static str,
            Stage,
            bool,
            TsWord,
            Option<bool>,
            Option<bool>,
            &'static [&'static str],
            Option<Reason>,
        );
        let cases: [Case; 7] = [
            (
                "the tunnel still shares what the app moved",
                Stage::Applied,
                true,
                TsWord::On,
                Some(true),
                Some(false),
                &["load", "save:restoring", "stop", "start:prior", "clear"],
                Some(Reason::Restored),
            ),
            (
                "a build that turned the hotspot on by itself left this",
                Stage::Applied,
                false,
                TsWord::On,
                Some(true),
                Some(false),
                &["load", "save:restoring", "stop", "clear"],
                Some(Reason::Restored),
            ),
            (
                "the app's own stop left a hotspot off that was on",
                Stage::Intended,
                true,
                TsWord::Off,
                Some(false),
                Some(false),
                &["load", "save:restoring", "start:prior", "clear"],
                Some(Reason::Restored),
            ),
            (
                "it is on its cable again",
                Stage::Applied,
                true,
                TsWord::On,
                Some(false),
                Some(true),
                &["load", "clear"],
                None,
            ),
            (
                "the user moved the hotspot to the cable",
                Stage::Applied,
                false,
                TsWord::On,
                Some(false),
                Some(true),
                &["load", "clear"],
                Some(Reason::Left),
            ),
            (
                "Windows ended a hotspot the app had left on",
                Stage::Applied,
                true,
                TsWord::Off,
                Some(false),
                Some(false),
                &["load", "clear"],
                None,
            ),
            (
                "the state cannot be read",
                Stage::Applied,
                false,
                TsWord::Err,
                None,
                None,
                &["load"],
                None,
            ),
        ];
        for (what, stage, was_on, ts, tunnel, uplink, calls, reason) in cases {
            let fake = Fake::new();
            // As at every start of the app.
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            fake.set_live(ts, tunnel, uplink);
            fake.load_next(Loaded::Ours(record(stage, was_on)));
            let (mut e, shared) = engine(&fake);
            e.sweep();
            assert_eq!(fake.calls(), calls, "{what}");
            let phase = if calls == ["load"] {
                Phase::Stuck
            } else {
                Phase::Off
            };
            assert_eq!(view(&shared), (phase, reason), "{what}");
            let kept = fake.stored_stage().is_some();
            assert_eq!(
                kept,
                phase == Phase::Stuck,
                "{what}: the record is kept when stuck"
            );
        }

        // A file that was not ours is gone already: one line, no action, no reason.
        let fake = Fake::new();
        fake.load_next(Loaded::Dropped);
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(fake.calls(), ["load"]);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(fake.lines()[0].contains(" ev=sweep plan=dropped "));
    }

    #[test]
    fn a_record_that_cannot_be_read_yet_is_read_again() {
        // Seconds later it can be read: it is given back as if nothing had been in the way.
        let fake = Fake::new();
        fake.set_live(TsWord::On, Some(true), Some(false));
        fake.load_next(Loaded::Ours(record(Stage::Applied, false)));
        fake.0.borrow_mut().unreadable_loads = 18;
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Restored)));
        assert_eq!(fake.count("load"), 19);
        assert_eq!(fake.count("clear"), 1);
        assert_eq!(event_lines(&fake, "sweep").len(), 1);

        // It never can: a line, and no word about a hotspot that may be anybody's.
        let fake = Fake::new();
        fake.set_live(TsWord::On, Some(true), Some(false));
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.0.borrow_mut().unreadable_loads = u32::MAX;
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.0.borrow().elapsed, RECORD_LIMIT);
        assert!(
            RECORD_LIMIT + secs(2) < super::super::SWEEP_WAIT,
            "the start of the app waits for it, and an ordinary restore has to fit in"
        );
        assert!(fake.calls().iter().all(|call| call == "load"));
        assert!(
            wrote(&fake, " ev=sweep plan=unread res=err"),
            "{:?}",
            fake.lines()
        );

        // A move does not write its own record over it: that one is still the only way back.
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Record)));
        assert!(fake.calls().iter().all(|call| call == "load"));
        assert!(!wrote(&fake, " ev=start "));
        // Once it can be read, the hotspot is given back first, and moved after that.
        switch(&mut e, false);
        switch(&mut e, true);
        fake.0.borrow_mut().unreadable_loads = 0;
        fake.0.borrow_mut().calls.clear();
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        assert_eq!(
            fake.calls(),
            ["load", "save:restoring", "stop", "start:prior", "clear"]
        );
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None), "{:?}", fake.lines());
        assert_eq!(fake.count("load"), 1);
    }

    #[test]
    fn an_exit_does_not_sit_out_a_record_that_cannot_be_read() {
        let fake = Fake::new();
        fake.0.borrow_mut().unreadable_loads = u32::MAX;
        let (mut e, shared) = engine(&fake);
        let closing = Arc::clone(&shared);
        in_the_wait(&fake, move |_| {
            super::super::begin_exit_with(Some(&closing));
        });
        e.sweep();
        assert!(fake.0.borrow().elapsed < secs(1));
        assert!(fake.calls().iter().all(|call| call == "load"));
    }

    #[test]
    fn a_swept_record_that_stays_can_be_finished_by_the_stop_button() {
        let fake = Fake::new();
        fake.set_live(TsWord::Err, None, None);
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Stuck, None));
        // Windows can be read again, and the tunnel still shares: the setting finishes the job.
        fake.set_live(TsWord::On, Some(true), Some(false));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.count("stop"), 1);
        back_on_its_cable(&fake);
        assert_eq!(fake.count("clear"), 1);
    }

    #[test]
    fn a_start_writes_its_lines_in_order_with_words_and_numbers() {
        let fake = Fake::new();
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        let lines = fake.lines();
        let events: Vec<&str> = lines
            .iter()
            .map(|l| l.split(' ').nth(3).expect("event"))
            .collect();
        assert_eq!(
            events,
            ["ev=windows", "ev=start", "ev=call", "ev=call", "ev=on"]
        );
        for (at, words) in [
            (0, " on=1 share=1"),
            (1, " ts=on "),
            (2, " op=stop via=none res=ok "),
            (3, " op=start via=tunnel res=ok "),
        ] {
            assert!(lines[at].contains(words), "{}", lines[at]);
        }
    }

    /// A sharing that is up, on a fake world with a connected VPN.
    fn started() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(
            view(&shared),
            (Phase::On, None),
            "the sharing did not start"
        );
        (fake, e, shared)
    }

    fn vpn(status: VpnStatus) -> VpnFacts {
        VpnFacts {
            status,
            ..connected()
        }
    }

    /// The facts «Отключить» writes: the user's flag, no switch.
    fn user_disconnect(status: VpnStatus) -> VpnFacts {
        VpnFacts {
            user_disconnect: true,
            ..vpn(status)
        }
    }

    #[test]
    fn a_reconnect_keeps_sharing_and_touches_nothing() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        // An ordinary drop, a recovery and the automatic CONN-DNS-03 reconnect all end in this chain.
        for status in [
            VpnStatus::Reconnecting,
            VpnStatus::Reconnecting,
            VpnStatus::Connected,
            VpnStatus::Recovering,
            VpnStatus::Connecting,
            VpnStatus::Connected,
        ] {
            fake.set_vpn(vpn(status));
            e.tick();
        }
        assert_eq!(fake.calls(), before, "no stop, no start, no record change");
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));
        let events: Vec<String> = fake
            .lines()
            .iter()
            .map(|l| l.split(' ').skip(3).collect::<Vec<_>>().join(" "))
            .collect();
        assert!(events.contains(&"ev=gap vpn=reconnecting held=0".to_string()));
        assert!(events.contains(&"ev=reattach how=kept".to_string()));
        assert_eq!(
            events.iter().filter(|e| e.starts_with("ev=gap")).count(),
            2,
            "one line per change of phase, not one per tick: {events:?}"
        );
    }

    #[test]
    fn a_server_switch_keeps_the_sharing_for_30_seconds_and_no_longer() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        // A switch is a disconnect with the user's flag and the switch flag.
        let switching = |status| VpnFacts {
            switching: true,
            ..user_disconnect(status)
        };
        for status in [VpnStatus::Disconnecting, VpnStatus::Disconnected] {
            fake.set_vpn(switching(status));
            e.tick();
            assert_eq!(view(&shared), (Phase::Gap, None), "{status:?}");
        }
        fake.set_vpn(vpn(VpnStatus::Connecting));
        e.tick();
        fake.set_vpn(connected());
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.calls(), before);

        // The same facts for too long are an end.
        fake.set_vpn(switching(VpnStatus::Disconnected));
        e.tick();
        fake.advance(SWITCH_GAP_LIMIT - secs(1));
        e.tick();
        assert_eq!(view(&shared), (Phase::Gap, None));
        fake.advance(secs(1));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
    }

    #[test]
    fn a_switch_to_a_server_that_does_not_answer_keeps_the_sharing_for_the_way_back() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        let switching = |status| VpnFacts {
            switching: true,
            ..user_disconnect(status)
        };
        fake.set_vpn(switching(VpnStatus::Disconnected));
        e.tick();
        // The new server takes 40 s to answer, which is above the 30 s of a teardown.
        for _ in 0..40 {
            fake.set_vpn(VpnFacts {
                switching: true,
                ..vpn(VpnStatus::Connecting)
            });
            fake.advance(secs(1));
            e.tick();
            assert_eq!(view(&shared), (Phase::Gap, None));
        }
        // It fails; the app goes back to the first server. The down time begins at the error.
        fake.set_vpn(switching(VpnStatus::Error));
        fake.advance(secs(1));
        e.tick();
        assert_eq!(
            view(&shared),
            (Phase::Gap, None),
            "the way back is not an end"
        );
        fake.set_vpn(VpnFacts {
            switching: true,
            ..vpn(VpnStatus::Connecting)
        });
        e.tick();
        fake.set_vpn(connected());
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.calls(), before, "nothing was stopped or started");

        // A teardown that really lasts too long is still an end, whatever came before it.
        fake.set_vpn(switching(VpnStatus::Disconnected));
        e.tick();
        fake.advance(SWITCH_GAP_LIMIT + secs(1));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
    }

    /// The VPN goes away and comes back, and the hotspot shows `flags` when it does.
    fn reconnect_with(fake: &Fake, e: &mut Engine<Fake>, flags: (bool, bool)) {
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        e.tick();
        fake.set_vpn(connected());
        fake.set_live(TsWord::On, Some(flags.0), Some(flags.1));
        e.tick();
    }

    #[test]
    fn flags_that_follow_the_state_a_little_later_make_the_binding() {
        // The state reads `on` at once, the tunnel's flag two seconds later: the binding is the
        // settled picture, so a healthy hotspot after a reconnect is kept and not restarted.
        let fake = Fake::new();
        fake.queue_start(Step::at_once(ok(10)).flags_follow(secs(2)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        let before = fake.calls();
        reconnect_with(&fake, &mut e, (true, false));
        assert_eq!(fake.calls(), before, "no restart for a healthy hotspot");
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=reattach how=kept")));
    }

    #[test]
    fn flags_that_never_settle_do_not_end_the_sharing_and_a_later_reading_replaces_the_binding() {
        let fake = Fake::new();
        fake.queue_start(Step::at_once(ok(10)).flags_follow(secs(30)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(
            view(&shared),
            (Phase::On, None),
            "late flags are not a failure by themselves"
        );
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));
        let waited = fake.0.borrow().elapsed;
        assert!(
            waited >= FLAGS_SETTLE && waited < secs(30),
            "the wait for the flags ends by itself: {waited:?}"
        );
        // The flags arrive; the next ticks see them while the VPN has not been away.
        fake.advance(secs(31));
        e.tick();
        e.tick();
        let before = fake.calls();
        reconnect_with(&fake, &mut e, (true, false));
        assert_eq!(fake.calls(), before, "the later reading was the binding");
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=reattach how=kept")));
        // A tunnel that comes back without being shared is no longer taken for the same picture.
        reconnect_with(&fake, &mut e, (false, false));
        assert_eq!(fake.count("start:tunnel"), 2, "one restart");
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_restore_waits_for_the_flags_of_the_old_connection() {
        // The hotspot was on over the cable. After the app's start through the tunnel and its own
        // stop, the prior start brings the state `on` while the tunnel's flag still reads 1.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "start:prior" {
                world.live.fwd.tunnel = Some(true);
            }
        }));
        fake.queue_prior(Step::at_once(ok(10)).flags_follow(secs(2)));
        switch(&mut e, false);
        assert_eq!(
            view(&shared),
            (Phase::Off, None),
            "a good restore is not stuck"
        );
        assert_eq!(fake.stored_stage(), None);
        assert_eq!(fake.0.borrow().live.fwd.uplink, Some(true));
    }

    #[test]
    fn a_changed_binding_is_restarted_once_per_edge_and_three_times_at_most() {
        let (fake, mut e, shared) = started();
        let edge = |fake: &Fake, e: &mut Engine<Fake>| {
            fake.set_vpn(vpn(VpnStatus::Reconnecting));
            e.tick();
            // The VPN is back and Windows now shares through the cable as well.
            fake.set_vpn(connected());
            fake.set_live(TsWord::On, Some(true), Some(true));
            e.tick();
        };
        for restarts in 1..=3 {
            edge(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None), "edge {restarts}");
            assert_eq!(
                fake.count("start:tunnel"),
                1 + restarts,
                "one restart per edge"
            );
            assert_eq!(fake.stored_stage(), Some(Stage::Applied));
        }
        let calls = fake.calls();
        assert_eq!(
            &calls[calls.len() - 4..],
            ["save:intended", "stop", "start:tunnel", "save:applied"]
        );
        // The fourth edge is refused: the sharing ends and is given back once.
        edge(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Refused));
        assert_eq!(fake.count("start:tunnel"), 4);
        assert_eq!(fake.count("clear"), 1);
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_failed_restart_gives_the_hotspot_back() {
        let (fake, mut e, shared) = started();
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        e.tick();
        fake.set_vpn(connected());
        fake.set_live(TsWord::On, Some(true), Some(true));
        fake.queue_start(Step::nothing_happens(status(8)));
        e.tick();
        assert!(waits_after(&fake, &shared, Reason::Limited));
        assert_eq!(fake.count("clear"), 1);
        assert_eq!(fake.stored_stage(), None);
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=reattach how=failed")));
    }

    #[test]
    fn a_hold_never_restores_and_its_end_restores_once() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        let hold = VpnFacts {
            held: true,
            ..vpn(VpnStatus::Reconnecting)
        };
        for _ in 0..5 {
            fake.set_vpn(hold);
            e.tick();
        }
        assert_eq!(view(&shared), (Phase::Held, None));
        assert_eq!(fake.calls(), before, "a hold changes nothing in Windows");
        // The hold ends with an error: now it restores, exactly once.
        fake.set_vpn(vpn(VpnStatus::Error));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
        assert_eq!(fake.count("clear"), 1);
        e.tick();
        e.tick();
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
    }

    #[test]
    fn a_hold_that_ends_in_a_connected_vpn_reattaches() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        fake.set_vpn(VpnFacts {
            held: true,
            ..vpn(VpnStatus::Reconnecting)
        });
        e.tick();
        fake.set_vpn(connected());
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.calls(), before);
    }

    #[test]
    fn every_end_restores_exactly_once() {
        for how in ["the stop button", "Отключить", "a session error"] {
            let (fake, mut e, shared) = started();
            match how {
                "the stop button" => switch(&mut e, false),
                "Отключить" => {
                    fake.set_vpn(user_disconnect(VpnStatus::Disconnecting));
                    e.tick();
                }
                _ => {
                    fake.set_vpn(vpn(VpnStatus::Error));
                    e.tick();
                }
            }
            let reason = (how != "the stop button").then_some(Reason::VpnEnded);
            assert_eq!(view(&shared), (Phase::Off, reason), "{how}");
            // A second request of any kind does nothing.
            switch(&mut e, false);
            e.tick();
            fake.set_vpn(user_disconnect(VpnStatus::Disconnected));
            e.tick();
            switch(&mut e, false);
            assert_eq!(
                fake.count("stop"),
                2,
                "{how}: the one of the move and this one"
            );
            assert_eq!(fake.count("clear"), 1, "{how}");
            assert_eq!(fake.stored_stage(), None, "{how}");
        }
    }

    #[test]
    fn a_user_disconnect_on_a_connected_status_ends_the_sharing_at_once() {
        // The flag is set a moment before the status leaves `Connected`.
        let (fake, mut e, shared) = started();
        fake.set_vpn(user_disconnect(VpnStatus::Connected));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
    }

    #[test]
    fn windows_turned_it_off() {
        for beforehand in [None, Some(VpnStatus::Reconnecting)] {
            let (fake, mut e, shared) = started();
            if let Some(status) = beforehand {
                fake.set_vpn(vpn(status));
                e.tick();
                assert_eq!(view(&shared), (Phase::Gap, None));
            }
            let before = fake.calls();
            fake.turn_hotspot_off_outside();
            // The tick comes ten minutes late, as after a sleep of the computer.
            fake.advance(Duration::from_secs(600));
            e.tick();
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
            let calls = fake.calls();
            assert_eq!(
                &calls[before.len()..],
                ["clear"],
                "no stop, no start, no restore"
            );
            assert_eq!(fake.stored_stage(), None);
            assert_eq!(fake.hotspot(), TsWord::Off, "nothing was turned on again");
        }
    }

    /// A server switch: the user's disconnect with the switch flag up.
    fn switching(status: VpnStatus) -> VpnFacts {
        VpnFacts {
            switching: true,
            ..user_disconnect(status)
        }
    }

    /// The app stops the core: the hotspot goes first.
    fn stop_the_core(fake: &Fake, e: &mut Engine<Fake>, shared: &Arc<Shared>) {
        let goes = CoreGoes::begin(Some(shared));
        e.handle(Msg::Park);
        fake.core_ends();
        drop(goes);
    }

    /// A sharing that waits for the next server, with its hotspot off.
    fn parked() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let (fake, mut e, shared) = started();
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        assert_eq!(view(&shared), (Phase::Parked, None));
        (fake, e, shared)
    }

    /// The same with a Kill Switch.
    fn parked_behind_a_guard() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let (fake, mut e, shared) = protected_sharing();
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        assert_eq!(view(&shared), (Phase::Parked, None));
        (fake, e, shared)
    }

    /// The next server answers.
    fn the_vpn_is_back(fake: &Fake) {
        fake.new_core(false);
        fake.set_vpn(connected());
    }

    fn back_on_its_cable(fake: &Fake) {
        assert_eq!(fake.hotspot(), TsWord::On, "the hotspot is on again");
        assert_eq!(fake.0.borrow().live.fwd.uplink, Some(true));
        assert_eq!(fake.0.borrow().live.fwd.tunnel, Some(false));
        assert_eq!(fake.stored_stage(), None);
    }

    #[test]
    fn a_server_switch_takes_the_hotspot_off_and_starts_it_through_the_next_tunnel() {
        for block in [false, true] {
            let what = format!("block={block}");
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            let before = fake.calls().len();

            // The flag and the status come first, then the core is told to go.
            fake.set_vpn(switching(VpnStatus::Disconnecting));
            e.handle(Msg::Wake);
            assert_eq!(&fake.calls()[before..], [""; 0], "{what}");
            let goes = CoreGoes::begin(Some(&shared));
            assert!(shared.tunnel().shared, "{what}: the stop has to wait");
            e.handle(Msg::Park);
            assert_eq!(goes.wait(Duration::ZERO), None, "{what}: now it may go on");
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
            assert_eq!(&fake.calls()[before..], ["save:intended", "stop"], "{what}");
            fake.core_ends();
            drop(goes);
            fake.set_vpn(switching(VpnStatus::Disconnected));
            ticks(&fake, &mut e, 4);
            // The first server does not answer. The stop of its core has nothing to wait for.
            fake.new_core(block);
            fake.set_vpn(switching(VpnStatus::Connecting));
            // Without a Kill Switch nobody waits for longer than 30 s.
            ticks(&fake, &mut e, if block { 30 } else { 20 });
            let goes = CoreGoes::begin(Some(&shared));
            assert_eq!(goes.wait(Duration::ZERO), None, "{what}");
            e.handle(Msg::Park);
            fake.core_ends();
            drop(goes);
            fake.new_core(block);
            ticks(&fake, &mut e, 5);
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            assert_eq!(fake.calls().len(), before + 2, "{what}: nothing is touched");
            fake.set_vpn(connected());
            e.handle(Msg::Wake);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert_eq!(
                &fake.calls()[before..],
                ["save:intended", "stop", "start:tunnel", "save:applied"],
                "{what}"
            );
            assert!(shared.tunnel().shared, "{what}");
            assert!(fake.signal(), "{what}");
            assert!(!fake.0.borrow().guard_log.contains(&"cleared"), "{what}");
            let ordered = " ev=park why=ordered vpn=disconnecting held=0 res=ok ms=10";
            assert!(wrote(&fake, ordered), "{:?}", fake.lines());
            assert_eq!(event_lines(&fake, "park").len(), 1, "{what}");
            assert!(wrote(&fake, " tries=1"), "{:?}", fake.lines());
            assert!(event_lines(&fake, "open").is_empty(), "{what}");
            // The sharing goes on as before: the user's own `off` ends it, and its end gives back.
            ticks(&fake, &mut e, 60);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Off, None), "{what}");
            assert_eq!(fake.count("start:prior"), 1, "{what}");
            assert_eq!(fake.stored_stage(), None, "{what}");
            assert!(!shared.tunnel().shared, "{what}");
        }
    }

    /// The ways a sharing loses its tunnel without a word of the app.
    type Loss = fn(&Fake);
    const LOSSES: [(&str, Loss); 3] = [
        ("the core ended", |f| f.core_ends()),
        ("another core took over", |f| f.new_core(false)),
        ("the adapter went first", |f| f.tunnel_adapter_gone()),
    ];

    #[test]
    fn a_hotspot_whose_tunnel_went_waits_off_and_comes_back_with_the_vpn() {
        for (loss, lose) in LOSSES {
            // Windows drops it by itself seconds later. Either may be faster.
            for why in ["windows", "lost"] {
                let what = format!("{loss}, {why}");
                let (fake, mut e, shared) = started();
                let before = fake.calls().len();
                lose(&fake);
                if why == "windows" {
                    fake.turn_hotspot_off_outside();
                }
                into(&fake, &mut e, false);
                assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
                assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
                let line = format!(" ev=park why={why} vpn=reconnecting held=0 res=ok ms=");
                assert!(wrote(&fake, &line), "{what}: {:?}", fake.lines());
                // For a while nothing is touched.
                ticks(&fake, &mut e, 25);
                assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
                the_vpn_is_back(&fake);
                ticks(&fake, &mut e, 1);
                assert_eq!(view(&shared), (Phase::On, None), "{what}");
                let mut expected = vec!["save:intended"];
                if why == "lost" {
                    expected.push("stop");
                }
                expected.extend(["start:tunnel", "save:applied"]);
                assert_eq!(&fake.calls()[before..], expected, "{what}");
                assert_eq!(event_lines(&fake, "resume").len(), 1, "{what}");
            }
        }
    }

    #[test]
    fn a_sharing_that_ends_while_it_waits_gives_the_hotspot_back_once() {
        type End = fn(&Fake, &mut Engine<Fake>);
        let ended = Some(Reason::VpnEnded);
        let ends: [(&str, End, Option<Reason>); 5] = [
            ("the setting", |_, e| switch(e, false), None),
            ("the exit", |_, e| closes(e), None),
            (
                "a disconnect",
                |f, e| {
                    f.set_vpn(user_disconnect(VpnStatus::Disconnected));
                    e.tick();
                },
                ended,
            ),
            (
                "a disconnect as the VPN comes back",
                |f, e| {
                    f.new_core(false);
                    f.set_vpn(user_disconnect(VpnStatus::Connected));
                    e.tick();
                },
                ended,
            ),
            (
                "a session error",
                |f, e| {
                    f.set_vpn(vpn(VpnStatus::Error));
                    e.tick();
                },
                ended,
            ),
        ];
        for (how, end, reason) in ends {
            let (fake, mut e, shared) = parked();
            let before = fake.calls().len();
            end(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Off, reason), "{how}");
            assert!(!fake.signal(), "{how}");
            back_on_its_cable(&fake);
            // A second end of any kind does nothing.
            switch(&mut e, false);
            e.tick();
            assert_eq!(
                &fake.calls()[before..],
                ["save:restoring", "start:prior", "clear"],
                "{how}"
            );
        }

        // A switch that was given up before its connect began: nothing tells that from a slow one, so
        // a hotspot behind a Kill Switch waits for as long as one may take.
        let (fake, mut e, shared) = parked_behind_a_guard();
        fake.set_vpn(switching(VpnStatus::Disconnected));
        ticks(&fake, &mut e, 30);
        assert_eq!(view(&shared), (Phase::Parked, None));
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, ended));
        assert!(!fake.signal());
        back_on_its_cable(&fake);
        // Its flag alone keeps nobody busy after that.
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(view(&shared), (Phase::Off, ended));
        assert_eq!(watches(&fake).last().map(String::as_str), Some("watch:off"));
    }

    #[test]
    fn a_crash_while_the_sharing_waits_is_given_back_by_the_next_start() {
        let (fake, _e, _shared) = parked();
        let (next, seen) =
            next_start(&fake, TsWord::Off, Some(false), Some(false)).expect("the record stays");
        // The VPN runs in this world, so the hotspot waits for its move right away.
        assert_eq!(seen, (Phase::Waiting, None));
        back_on_its_cable(&next);
    }

    #[test]
    fn a_hotspot_turned_on_while_the_sharing_waits_is_a_new_one() {
        let (fake, mut e, shared) = parked();
        let before = fake.calls().len();
        fake.hotspot_on_over_the_cable();
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Left));
        ticks(&fake, &mut e, 5);
        assert_eq!(&fake.calls()[before..], ["clear"], "not without the VPN");
        // It is moved like any other, and gone when its user wants that.
        the_vpn_is_back(&fake);
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 60);
        closes(&mut e);
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(fake.count("start:prior"), 0);

        // The record of the sharing stays for now: whoever turned the hotspot on, it is not touched.
        let (fake, mut e, shared) = parked();
        fake.0.borrow_mut().clear_ok = false;
        let stops = fake.count("stop");
        fake.hotspot_on_over_the_cable();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        ticks(&fake, &mut e, 20);
        assert_eq!(fake.count("stop"), stops);
        fake.0.borrow_mut().clear_ok = true;
        the_vpn_is_back(&fake);
        ticks(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn what_can_pass_is_tried_again_for_a_minute() {
        // Right after a connect Windows may not list the connection, see no internet in it, or still
        // show the flags of the old tunnel.
        type Trouble = fn(&Fake, u64);
        let troubles: [(Trouble, Reason); 3] = [
            (|f, s| f.tunnel_profile_in(secs(s)), Reason::NoProfile),
            (
                |f, s| {
                    for _ in 0..s {
                        f.queue_start(Step::nothing_happens(status(8)));
                    }
                },
                Reason::Limited,
            ),
            (
                |f, s| {
                    let mut world = f.0.borrow_mut();
                    let clear = world.live.fwd;
                    let at = world.elapsed + secs(s);
                    world.live.fwd.uplink = Some(true);
                    world.due.push((at, None, Some(clear)));
                },
                Reason::Foreign,
            ),
        ];
        for (trouble, reason) in troubles {
            let what = format!("{reason:?}");
            let (fake, mut e, shared) = parked();
            the_vpn_is_back(&fake);
            trouble(&fake, 3);
            e.handle(Msg::Wake);
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            assert!(!shared.tunnel().shared, "{what}: nothing shares it yet");
            assert!(!run_for(&fake, &mut e, 5));
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert!(wrote(&fake, " tries=4"), "{what}: {:?}", fake.lines());

            // It does not pass.
            let (fake, mut e, shared) = parked();
            the_vpn_is_back(&fake);
            trouble(&fake, 3600);
            e.handle(Msg::Wake);
            assert!(!run_for(&fake, &mut e, 59));
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            let limit = fake.now() + secs(6);
            while e.has_session() && fake.now() < limit {
                wait_out(&fake, &mut e);
            }
            assert!(waits_after(&fake, &shared, reason), "{what}");
            assert_eq!(fake.count("start:prior"), 1, "{what}");
            assert_eq!(fake.stored_stage(), None, "{what}");
        }

        // The next connection has a minute of its own.
        let (fake, mut e, shared) = parked_behind_a_guard();
        for _ in 0..3 {
            fake.new_core(true);
            fake.set_vpn(connected());
            fake.tunnel_profile_in(secs(3600));
            run_for(&fake, &mut e, 50);
            fake.set_vpn(vpn(VpnStatus::Reconnecting));
            run_for(&fake, &mut e, 50);
            assert_eq!(view(&shared), (Phase::Parked, None));
        }
    }

    #[test]
    fn an_error_of_windows_right_after_the_connect_is_no_end() {
        // An error or a busy Windows is no answer: the next try comes after a stop that has one.
        let error = || OpOutcome {
            status: None,
            code: Some(ErrCode::from_hresult(0x8000_4005_u32 as i32)),
            ..ok(20)
        };
        for unclear in [error(), status(6)] {
            let (fake, mut e, shared) = parked();
            let before = fake.calls().len();
            the_vpn_is_back(&fake);
            for _ in 0..2 {
                fake.queue_start(Step::nothing_happens(unclear));
            }
            e.handle(Msg::Wake);
            assert_eq!(view(&shared), (Phase::Parked, None));
            assert!(!shared.tunnel().shared);
            assert!(!run_for(&fake, &mut e, 5));
            assert_eq!(view(&shared), (Phase::On, None));
            assert_eq!(
                &fake.calls()[before..],
                [
                    "start:tunnel",
                    "stop",
                    "start:tunnel",
                    "stop",
                    "start:tunnel",
                    "save:applied"
                ]
            );
        }

        // Without that proof the start may still land: the sharing ends as before.
        let (fake, mut e, shared) = parked();
        the_vpn_is_back(&fake);
        fake.queue_start(Step::nothing_happens(error()));
        for _ in 0..6 {
            fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        }
        e.handle(Msg::Wake);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(
            fake.count("start:tunnel"),
            2,
            "the one of the press and this one"
        );
    }

    #[test]
    fn a_hotspot_without_a_state_is_not_waited_for_without_end() {
        for ts in [TsWord::Unk, TsWord::Err, TsWord::Trans] {
            let (fake, mut e, shared) = parked();
            // As long as the VPN is away nothing is asked of Windows.
            fake.set_live(ts, Some(false), Some(false));
            ticks(&fake, &mut e, 20);
            the_vpn_is_back(&fake);
            fake.set_live(ts, Some(false), Some(false));
            ticks(&fake, &mut e, 60);
            assert_eq!(view(&shared), (Phase::Parked, None), "{ts:?}");
            ticks(&fake, &mut e, 2);
            assert_eq!(view(&shared), (Phase::Stuck, None), "{ts:?}");
            assert_eq!(
                fake.count("start:tunnel"),
                1,
                "{ts:?}: the one of the press"
            );
            assert!(wrote(&fake, " ev=end why=timeout"), "{ts:?}");
        }
        // One that settles in time is started.
        let (fake, mut e, shared) = parked();
        the_vpn_is_back(&fake);
        fake.set_live(TsWord::Unk, Some(false), Some(false));
        ticks(&fake, &mut e, 40);
        fake.set_live(TsWord::Off, Some(false), Some(false));
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn what_does_not_pass_ends_a_sharing_that_waits() {
        type Trouble = fn(&Fake);
        let troubles: [(Trouble, Reason); 3] = [
            (
                |f| f.0.borrow_mut().live.overlap = true,
                Reason::SubnetOverlap,
            ),
            (
                |f| f.0.borrow_mut().fail_save.push(Stage::Applied),
                Reason::Record,
            ),
            (
                |f| f.queue_start(Step::nothing_happens(ok(10))),
                Reason::Timeout,
            ),
        ];
        for (trouble, reason) in troubles {
            let (fake, mut e, shared) = parked();
            the_vpn_is_back(&fake);
            trouble(&fake);
            e.handle(Msg::Wake);
            // One that would end the same way again is told at once.
            let told = (reason == Reason::Record).then_some(reason);
            assert_eq!(view(&shared), (Phase::Waiting, told), "{reason:?}");
            assert_eq!(ended(&fake).as_deref(), Some(reason.word()));
            assert!(fake.count("start:tunnel") <= 2, "{reason:?}");
            back_on_its_cable(&fake);
        }
    }

    #[test]
    fn a_sharing_that_waits_uses_no_tunnel_that_is_about_to_go() {
        // The switch flag goes down after the `Connected` event and sends none of its own.
        let (fake, mut e, shared) = parked();
        assert_eq!(e.next_wait(), Some(TICK));
        fake.new_core(false);
        fake.set_vpn(VpnFacts {
            switching: true,
            ..connected()
        });
        e.handle(Msg::Wake);
        assert!(!run_for(&fake, &mut e, 2));
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(e.next_wait(), Some(POLL), "it is not kept waiting");
        fake.set_vpn(connected());
        wait_out(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));

        // The status still reads connected while the core is being stopped, and for a moment after.
        let (fake, mut e, shared) = started();
        let goes = CoreGoes::begin(Some(&shared));
        e.handle(Msg::Park);
        assert!(!run_for(&fake, &mut e, 20));
        drop(goes);
        assert!(!run_for(&fake, &mut e, 4));
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.count("start:tunnel"), 1, "the one of the press");
        // That core went on after all.
        assert!(!run_for(&fake, &mut e, 2));
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn nothing_is_started_through_a_tunnel_whose_core_is_told_to_go() {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        let goes = CoreGoes::begin(Some(&shared));
        assert_eq!(goes.wait(Duration::ZERO), None);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        drop(goes);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));

        // The stop comes in the middle of the start: the hotspot goes off again right after it.
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        let held = Arc::new(Mutex::new(None));
        let (out, window) = (Arc::clone(&held), Arc::clone(&shared));
        fake.0.borrow_mut().on_call = Some(Box::new(move |_, what| {
            if what == "start:tunnel" {
                *out.lock().expect("held") = Some(CoreGoes::begin(Some(&window)));
            }
        }));
        share(&fake, &mut e);
        assert!(shared.tunnel().shared, "the stop waits");
        e.handle(Msg::Park);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert!(!shared.tunnel().shared);
        assert_eq!(fake.hotspot(), TsWord::Off);
    }

    #[test]
    fn a_hotspot_that_does_not_go_off_in_time_is_asked_once_more() {
        for (at_last, why) in [("the app", "lost"), ("windows", "windows"), ("never", "")] {
            let (fake, mut e, shared) = started();
            fake.set_vpn(switching(VpnStatus::Disconnecting));
            fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
            let goes = CoreGoes::begin(Some(&shared));
            e.handle(Msg::Park);
            assert_eq!(view(&shared), (Phase::Gap, None), "{at_last}");
            assert!(wrote(
                &fake,
                " ev=park why=ordered vpn=disconnecting held=0 res=late "
            ));
            assert_eq!(goes.wait(Duration::ZERO), Some(false), "{at_last}");
            assert_eq!(goes.wait(Duration::ZERO), None, "not a second time");
            fake.core_ends();
            drop(goes);
            fake.set_vpn(switching(VpnStatus::Disconnected));
            match at_last {
                "windows" => fake.turn_hotspot_off_outside(),
                "never" => {
                    for _ in 0..2 {
                        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
                    }
                }
                _ => {}
            }
            ticks(&fake, &mut e, 1);
            if at_last == "never" {
                assert_eq!(view(&shared), (Phase::Stuck, None));
                assert_eq!(fake.stored_stage(), Some(Stage::Applied));
                continue;
            }
            assert_eq!(view(&shared), (Phase::Parked, None), "{at_last}");
            assert!(wrote(&fake, &format!(" ev=park why={why} ")), "{at_last}");
            the_vpn_is_back(&fake);
            ticks(&fake, &mut e, 1);
            assert_eq!(view(&shared), (Phase::On, None), "{at_last}");
            assert_eq!(fake.stored_stage(), Some(Stage::Applied), "{at_last}");
        }
    }

    #[test]
    fn a_slow_stop_whose_core_stayed_leaves_a_healthy_sharing() {
        // The hotspot did not go off, and the VPN came back with the same core and the same flags.
        let (fake, mut e, shared) = started();
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        let goes = CoreGoes::begin(Some(&shared));
        e.handle(Msg::Park);
        drop(goes);
        assert_eq!(fake.stored_stage(), Some(Stage::Intended));
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));
        // An `off` from here on is the user's again.
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(fake.count("start:prior"), 0);
    }

    #[test]
    fn a_word_about_a_core_that_is_gone_already_changes_nothing() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        e.handle(Msg::Park);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.calls(), before);
        // Nor does one while nothing is shared.
        switch(&mut e, false);
        let before = fake.calls();
        let goes = CoreGoes::begin(Some(&shared));
        assert_eq!(goes.wait(Duration::ZERO), None);
        e.handle(Msg::Park);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.calls(), before);
    }

    #[test]
    fn a_wait_that_cannot_be_recorded_ends_the_sharing() {
        let (fake, mut e, shared) = started();
        fake.0.borrow_mut().fail_save.push(Stage::Intended);
        let goes = CoreGoes::begin(Some(&shared));
        e.handle(Msg::Park);
        assert_eq!(goes.wait(Duration::ZERO), None);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Record)));
        back_on_its_cable(&fake);

        // The same when Windows was faster: nothing says that the `off` was not the user's.
        let (fake, mut e, shared) = started();
        fake.0.borrow_mut().fail_save.push(Stage::Intended);
        fake.core_ends();
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Record)));
        back_on_its_cable(&fake);
    }

    /// The ways a running sharing meets a hotspot that is off.
    type Way = fn(&mut Engine<Fake>);
    const WAYS: [(&str, Way); 4] = [
        ("a tick", |e| e.tick()),
        ("the stop of its core", |e| {
            let goes = CoreGoes::begin(Some(&e.shared));
            e.handle(Msg::Park);
            drop(goes);
        }),
        ("the stop button", |e| switch(e, false)),
        ("the exit", |e| {
            // The exit raises this flag first.
            e.ports.0.borrow_mut().vpn.disconnecting = true;
            closes(e);
        }),
    ];

    #[test]
    fn a_hotspot_the_user_switches_off_while_the_vpn_is_away_stays_off() {
        // The tunnel stands through a gap or a hold of the same core: nothing takes the hotspot along.
        for held in [false, true] {
            for seconds in [0, 60] {
                for (way, meet) in WAYS {
                    let what = format!("{way}, held={held}, {seconds} s");
                    let (fake, mut e, shared) = started();
                    into(&fake, &mut e, held);
                    ticks(&fake, &mut e, seconds);
                    let before = fake.calls().len();
                    fake.turn_hotspot_off_outside();
                    meet(&mut e);
                    assert_eq!(view(&shared).0, Phase::Off, "{what}");
                    assert_eq!(&fake.calls()[before..], ["clear"], "{what}");
                    assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_hotspot_the_user_switches_off_right_before_the_core_goes_stays_off() {
        // A server switch, a disconnect and the respawn of a core that hangs.
        let stops = [
            switching(VpnStatus::Disconnecting),
            user_disconnect(VpnStatus::Disconnecting),
            vpn(VpnStatus::Reconnecting),
        ];
        for status in stops {
            // Windows takes seconds for it, or it was off before anybody looked.
            for takes in [0, 3, 7] {
                for ticked in [false, true] {
                    let what = format!("{:?}, {takes} s, ticked={ticked}", status.status);
                    let (fake, mut e, shared) = started();
                    let before = fake.calls().len();
                    fake.user_switches_off(secs(takes));
                    fake.set_vpn(status);
                    if ticked {
                        e.handle(Msg::Wake);
                    }
                    let goes = CoreGoes::begin(Some(&shared));
                    e.handle(Msg::Park);
                    assert_eq!(goes.wait(Duration::ZERO), None, "{what}: the core may go");
                    assert_eq!(view(&shared).0, Phase::Off, "{what}");
                    assert!(!fake.signal(), "{what}");
                    fake.core_ends();
                    drop(goes);
                    the_vpn_is_back(&fake);
                    ticks(&fake, &mut e, 10);
                    closes(&mut e);
                    assert_eq!(&fake.calls()[before..], ["clear"], "{what}");
                    assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_hotspot_on_its_way_is_read_to_its_end_before_the_core_goes() {
        // Windows started it anew by itself: it is the app's to turn off.
        let (fake, mut e, shared) = started();
        {
            let mut world = fake.0.borrow_mut();
            world.live.ts = TsWord::Trans;
            let at = world.elapsed + secs(2);
            world.due.push((at, Some(TsWord::On), None));
        }
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.count("stop"), 2, "the start's own and this one");
        the_vpn_is_back(&fake);
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));

        // No state within the limit: nobody calls Windows, and a tick sees what came of it.
        let (fake, mut e, shared) = started();
        let before = fake.calls().len();
        let began = fake.now();
        fake.set_live(TsWord::Trans, Some(true), Some(false));
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        assert!(fake.now().saturating_duration_since(began) <= STOP_LIMIT + POLL);
        assert!(e.has_session());
        assert_eq!(fake.calls().len(), before);
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Parked, None));
    }

    #[test]
    fn a_hotspot_that_went_with_its_tunnel_is_given_back_at_the_end() {
        for (loss, lose) in LOSSES {
            for (way, meet) in WAYS {
                for still_on in [false, true] {
                    let what = format!("{loss}, {way}, still_on={still_on}");
                    let (fake, mut e, shared) = started();
                    lose(&fake);
                    if !still_on {
                        fake.turn_hotspot_off_outside();
                    }
                    meet(&mut e);
                    // Neither a tick nor the stop of a core ends the sharing.
                    if matches!(way, "a tick" | "the stop of its core") {
                        assert!(e.has_session(), "{what}");
                        assert_eq!(fake.count("start:prior"), 0, "{what}");
                        switch(&mut e, false);
                    }
                    assert_eq!(view(&shared), (Phase::Off, None), "{what}");
                    assert_eq!(fake.count("start:prior"), 1, "{what}");
                    back_on_its_cable(&fake);
                }
            }
        }

        // A sharing that is on again has another tunnel.
        let (fake, mut e, shared) = started();
        fake.new_core(false);
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::On, None));
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(fake.count("start:prior"), 0, "the user's, on a healthy VPN");

        // The VPN ends while Windows is being asked about the hotspot.
        let (fake, mut e, shared) = started();
        into(&fake, &mut e, false);
        ticks(&fake, &mut e, 15);
        fake.0.borrow_mut().vpn_after_live = Some(user_disconnect(VpnStatus::Disconnected));
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        assert_eq!(fake.count("start:prior"), 1);
        back_on_its_cable(&fake);
    }

    #[test]
    fn the_window_never_says_on_while_the_hotspot_is_moved() {
        // No status said that the VPN was away.
        let (fake, mut e, shared) = protected_sharing();
        fake.new_core(true);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (out, window) = (Arc::clone(&seen), Arc::clone(&shared));
        fake.0.borrow_mut().on_call = Some(Box::new(move |_, what| {
            let view = (what.to_string(), window.peek().phase);
            out.lock().expect("seen").push(view);
        }));
        ticks(&fake, &mut e, 2);
        assert_eq!(
            *seen.lock().expect("seen"),
            [
                ("stop".to_string(), Phase::Gap),
                ("start:tunnel".to_string(), Phase::Parked)
            ]
        );
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn an_adapter_list_that_cannot_be_read_is_no_lost_tunnel() {
        for (way, meet) in WAYS {
            let (fake, mut e, shared) = started();
            into(&fake, &mut e, true);
            fake.0.borrow_mut().live.ids = AdapterIds::none();
            fake.turn_hotspot_off_outside();
            meet(&mut e);
            assert_eq!(view(&shared).0, Phase::Off, "{way}");
            assert_eq!(fake.count("start:prior"), 0, "{way}");
        }
    }

    #[test]
    fn an_off_hotspot_on_a_healthy_vpn_is_the_users_and_stays_off() {
        // D-14: with the VPN connected nothing explains the off state but a person.
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        fake.turn_hotspot_off_outside();
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(&fake.calls()[before.len()..], ["clear"]);
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=end why=windows vpn=connected held=0 disc=0")));

        // The stop button on a healthy VPN with an off hotspot reads the same.
        let (fake, mut e, shared) = started();
        fake.turn_hotspot_off_outside();
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.count("start:prior"), 0);
    }

    #[test]
    fn a_tick_of_a_running_sharing_beats() {
        let (fake, mut e, shared) = started();
        let long_ago = Instant::now() - secs(1);
        shared.view.lock().expect("the view").beat = long_ago;
        fake.advance(secs(3));
        e.tick();
        assert!(shared.view.lock().expect("the view").beat > long_ago);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_hotspot_that_cannot_be_read_does_not_end_the_sharing() {
        let (fake, mut e, shared) = started();
        let before = fake.calls();
        for ts in [TsWord::Err, TsWord::Unk, TsWord::Trans, TsWord::Na] {
            fake.set_live(ts, Some(true), Some(false));
            e.tick();
            assert_eq!(view(&shared), (Phase::On, None), "{ts:?}");
        }
        assert_eq!(fake.calls(), before);
    }

    #[test]
    fn a_vpn_that_went_away_during_the_start_ends_it() {
        let fake = Fake::new();
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "start:tunnel" {
                world.vpn = user_disconnect(VpnStatus::Disconnecting);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
        assert_eq!(fake.count("clear"), 1);
    }

    #[test]
    fn the_worker_does_not_read_anything_without_a_session() {
        let fake = Fake::new();
        fake.0.borrow_mut().only_load = true;
        let (mut e, _shared) = engine(&fake);
        assert!(!e.has_session());
        e.tick();
        assert!(fake.calls().is_empty());
    }

    /// The devices go over the cable: the uplink brings in what they get, the tunnel nothing.
    fn cable_second() -> Sums {
        Sums {
            hs_out: 500_000,
            hs_in: 40_000,
            up_in: 560_000,
            up_out: 60_000,
            ..Sums::default()
        }
    }

    /// The devices go through the tunnel, which the uplink carries with a little overhead.
    fn tunnel_second() -> Sums {
        Sums {
            hs_out: 500_000,
            hs_in: 40_000,
            tun_in: 500_000,
            tun_out: 40_000,
            up_in: 525_000,
            up_out: 60_000,
        }
    }

    /// One second passes, the counters grow by `by`, and the worker ticks.
    fn second(fake: &Fake, e: &mut Engine<Fake>, by: Sums) {
        fake.advance(secs(1));
        fake.grow(by);
        e.tick();
    }

    fn event_lines(fake: &Fake, event: &str) -> Vec<String> {
        let tag = format!(" ev={event} ");
        fake.lines()
            .into_iter()
            .filter(|l| l.contains(&tag) || l.ends_with(&format!(" ev={event}")))
            .collect()
    }

    #[test]
    fn two_cable_windows_stop_the_sharing() {
        let (fake, mut e, shared) = started();
        // The first reading only sets the bases.
        second(&fake, &mut e, Sums::default());
        for _ in 0..3 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(view(&shared), (Phase::On, None), "one window alone");
        assert_eq!(e.proof.cable, 1);
        for _ in 0..2 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(view(&shared), (Phase::On, None));
        second(&fake, &mut e, cable_second());
        assert!(waits_after(&fake, &shared, Reason::Cable));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
        assert_eq!(fake.count("clear"), 1);
        assert_eq!(fake.stored_stage(), None);
        assert_eq!(event_lines(&fake, "end").len(), 1);
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=end why=cable")));
        // Over: nothing is measured or stopped again.
        second(&fake, &mut e, cable_second());
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
    }

    #[test]
    fn a_window_in_between_that_is_not_cable_starts_the_count_again() {
        let (fake, mut e, shared) = started();
        second(&fake, &mut e, Sums::default());
        for _ in 0..3 {
            second(&fake, &mut e, cable_second());
        }
        for _ in 0..3 {
            second(&fake, &mut e, tunnel_second());
        }
        assert_eq!(e.proof.cable, 0);
        for _ in 0..3 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(view(&shared), (Phase::On, None), "cable, tunnel, cable");
    }

    #[test]
    fn a_gap_over_the_cable_is_measured_and_ends_after_15_s() {
        let (fake, mut e, shared) = started();
        fake.tunnel_gone(true);
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        // The gap begins on this tick, and so does the window.
        second(&fake, &mut e, Sums::default());
        assert_eq!(view(&shared), (Phase::Gap, None));
        for at in 1..=14 {
            second(&fake, &mut e, cable_second());
            assert_eq!(view(&shared), (Phase::Gap, None), "{at} s into the gap");
        }
        assert!(
            e.proof.cable > CABLE_WINDOWS,
            "the cable windows are counted while the gap is young"
        );
        assert_eq!(fake.count("stop"), 1, "only the one of the move");
        second(&fake, &mut e, cable_second());
        assert!(waits_after(&fake, &shared, Reason::Cable));
        assert_eq!(fake.count("stop"), 2);
        assert_eq!(fake.count("clear"), 1);

        // A reconnect before that starts a new window, and the sharing goes on.
        let (fake, mut e, shared) = started();
        fake.tunnel_gone(true);
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        second(&fake, &mut e, Sums::default());
        for _ in 0..10 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(view(&shared), (Phase::Gap, None));
        fake.tunnel_gone(false);
        fake.set_vpn(connected());
        second(&fake, &mut e, Sums::default());
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(e.proof.cable, 0, "the proof begins anew");
        second(&fake, &mut e, Sums::default());
        for _ in 0..3 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(
            view(&shared),
            (Phase::On, None),
            "one window after the reconnect, not four"
        );
        for _ in 0..3 {
            second(&fake, &mut e, cable_second());
        }
        assert!(waits_after(&fake, &shared, Reason::Cable));
    }

    #[test]
    fn a_hold_over_the_cable_ends_after_15_s_too() {
        let (fake, mut e, shared) = started();
        fake.tunnel_gone(true);
        fake.set_vpn(VpnFacts {
            held: true,
            ..vpn(VpnStatus::Reconnecting)
        });
        second(&fake, &mut e, Sums::default());
        assert_eq!(view(&shared), (Phase::Held, None));
        for _ in 0..14 {
            second(&fake, &mut e, cable_second());
        }
        assert_eq!(view(&shared), (Phase::Held, None));
        second(&fake, &mut e, cable_second());
        assert!(waits_after(&fake, &shared, Reason::Cable));
    }

    #[test]
    fn runaway_stops_at_once() {
        let (fake, mut e, shared) = started();
        second(&fake, &mut e, Sums::default());
        second(
            &fake,
            &mut e,
            Sums {
                tun_out: 30 * 1024 * 1024,
                up_out: 1024 * 1024,
                ..Sums::default()
            },
        );
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Runaway)));
        assert_eq!(fake.count("stop"), 2, "the one of the move and this one");
        assert_eq!(fake.count("clear"), 1);
        assert!(fake
            .lines()
            .iter()
            .any(|l| l.ends_with(" ev=end why=runaway")));
    }

    #[test]
    fn a_real_upload_does_not_stop_the_sharing() {
        let (fake, mut e, shared) = started();
        second(&fake, &mut e, Sums::default());
        second(
            &fake,
            &mut e,
            Sums {
                tun_out: 30 * 1024 * 1024,
                up_out: 32 * 1024 * 1024,
                ..Sums::default()
            },
        );
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn the_bytes_decide_the_stop_and_not_the_flags() {
        let (fake, mut e, shared) = started();
        second(&fake, &mut e, Sums::default());
        // The bytes say tunnel, and Windows no longer forwards it.
        fake.set_live(TsWord::On, Some(false), Some(false));
        for _ in 0..6 {
            second(&fake, &mut e, tunnel_second());
        }
        assert_eq!(e.proof.cable, 0);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_busy_pc_never_stops_a_working_sharing() {
        for direct in [1_000_000, 3_000_000] {
            let (fake, mut e, shared) = started();
            second(&fake, &mut e, Sums::default());
            for _ in 0..180 {
                let mut by = tunnel_second();
                // The PC loads its own traffic past the tunnel, 1 and 3 times the devices' bytes.
                by.up_in += direct;
                second(&fake, &mut e, by);
                assert_eq!(view(&shared), (Phase::On, None), "direct {direct}");
            }
            assert_eq!(e.proof.cable, 0);
            assert_eq!(fake.count("stop"), 1, "only the one of the move");
        }
    }

    #[test]
    fn the_exit_gives_back_what_runs_once_and_lets_the_exit_go_on() {
        // On, in a gap and in a hold: one stop, one end line, the record gone.
        for how in ["on", "gap", "hold"] {
            let (fake, mut e, shared) = started();
            match how {
                "gap" => {
                    fake.set_vpn(vpn(VpnStatus::Reconnecting));
                    e.tick();
                }
                "hold" => {
                    fake.set_vpn(VpnFacts {
                        held: true,
                        ..vpn(VpnStatus::Reconnecting)
                    });
                    e.tick();
                }
                _ => {}
            }
            assert!(!shared.gate().exit_done);
            closes(&mut e);
            assert_eq!(view(&shared), (Phase::Off, None), "{how}");
            assert_eq!(fake.count("stop"), 2, "{how}");
            assert_eq!(fake.count("clear"), 1, "{how}");
            assert_eq!(fake.stored_stage(), None, "{how}");
            assert!(shared.gate().exit_done, "{how}: the exit is told");
            assert!(fake.lines().iter().any(|l| l.ends_with(" ev=end why=exit")));
            // A second one changes nothing.
            closes(&mut e);
            assert_eq!(fake.count("stop"), 2, "{how}");
        }
    }

    #[test]
    fn the_exit_without_a_sharing_touches_nothing_and_the_last_restore_is_tried_again() {
        let fake = Fake::new();
        fake.0.borrow_mut().only_load = true;
        let (mut e, shared) = engine(&fake);
        closes(&mut e);
        assert!(fake.calls().is_empty());
        assert!(shared.gate().exit_done);

        // A restore that did not work is tried once more.
        let (fake, mut e, shared) = started();
        fake.queue_stop(Step::nothing_happens(timed_out(10_000)));
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Stuck);
        fake.set_live(TsWord::On, Some(true), Some(false));
        closes(&mut e);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.stored_stage(), None);
    }

    #[test]
    fn an_idle_worker_asks_windows_nothing() {
        let fake = Fake::new();
        fake.0.borrow_mut().only_load = true;
        let (mut e, _shared) = engine(&fake);
        e.sweep();
        for status in [
            VpnStatus::Connected,
            VpnStatus::Disconnected,
            VpnStatus::Connecting,
            VpnStatus::Connected,
            VpnStatus::Disconnecting,
            VpnStatus::Disconnected,
        ] {
            fake.set_vpn(vpn(status));
            e.handle(Msg::Wake);
            // No signal and no sharing: a few glances, and then the loop waits for a message.
            assert!(run_for(&fake, &mut e, 10), "{status:?}");
            assert!(!e.watching(), "{status:?}");
        }
        closes(&mut e);
        assert_eq!(fake.calls(), ["load"]);
        assert!(!fake.signal());
        // The three beginnings of a VPN, and never a question to the hotspot.
        assert_eq!(
            (fake.0.borrow().glances, fake.0.borrow().capability_asked),
            (3 * usize::from(LOOK_TRIES_WITHOUT), 0)
        );
        let trace = fake.0.borrow().trace.clone();
        assert!(
            trace.iter().all(|(_, what)| matches!(
                what.as_str(),
                "load" | "vpn" | "watch:on" | "watch:off"
            )),
            "{trace:?}"
        );
    }

    /// A protected sharing of a hotspot that was on before: late flags, a flag that changes, a
    /// silent worker, a gap, the return and a stop.
    fn a_whole_sharing() -> Fake {
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        let late = Duration::from_secs(1);
        fake.queue_start(Step::at_once(ok(10)).flags_follow(late));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        for _ in 0..15 {
            second(&fake, &mut e, tunnel_second());
        }
        fake.0.borrow_mut().live.fwd.hotspot = Some(true);
        second(&fake, &mut e, tunnel_second());
        fake.advance(secs(30));
        e.tick();
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        for _ in 0..3 {
            second(&fake, &mut e, Sums::default());
        }
        fake.set_vpn(connected());
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        fake.queue_prior(Step::at_once(ok(10)).flags_follow(late));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        fake
    }

    #[test]
    fn a_sharing_writes_a_line_per_step_and_none_per_second() {
        const EVENTS: [&str; 10] = [
            "windows", "setting", "start", "call", "on", "guard", "reattach", "gap", "end",
            "restore",
        ];
        let written = events(&a_whole_sharing());
        for event in &written {
            assert!(EVENTS.contains(&event.as_str()), "{event} in {written:?}");
        }
        for event in EVENTS {
            assert!(
                written.iter().any(|w| w == event),
                "{event} is missing: {written:?}"
            );
        }
        assert_eq!(
            written.iter().filter(|w| *w == "gap").count(),
            1,
            "one line per change of a gap"
        );
    }

    #[test]
    fn the_running_number_has_no_holes() {
        let lines = a_whole_sharing().lines();
        assert!(lines.len() > 5);
        for (at, line) in lines.iter().enumerate() {
            assert!(line.contains(&format!(" n={} ", at + 1)), "{line}");
        }
    }

    /// The VPN goes and comes back, as two events.
    fn reconnect(fake: &Fake, e: &mut Engine<Fake>) {
        fake.set_vpn(vpn(VpnStatus::Disconnected));
        e.handle(Msg::Wake);
        fake.set_vpn(connected());
        e.handle(Msg::Wake);
        e.on_timer();
    }

    #[test]
    fn the_support_follows_what_windows_shows() {
        let with = |change: fn(&mut Glance)| {
            let mut glance = plain_glance();
            change(&mut glance);
            glance
        };
        assert_eq!(support_from(true, &plain_glance()), Support::Supported);
        assert_eq!(
            support_from(true, &with(|g| g.wifi = false)),
            Support::NoAdapter
        );
        // The first match wins: the policy before the adapter, the offer before both.
        let forbidden = with(|g| (g.policy, g.wifi) = (true, false));
        assert_eq!(support_from(true, &forbidden), Support::Policy);
        assert_eq!(support_from(false, &forbidden), Support::Unsupported);
        assert_eq!(support_from(false, &plain_glance()), Support::Unsupported);

        // A glance that could not be read changes nothing.
        let fake = Fake::new();
        fake.0.borrow_mut().glance = None;
        let (mut e, shared) = engine(&fake);
        e.sweep();
        e.handle(Msg::Wake);
        e.on_timer();
        assert_eq!(fake.0.borrow().glances, 1);
        assert_eq!(shared.peek().support, Support::Unknown);
        fake.0.borrow_mut().glance = Some(plain_glance());
        reconnect(&fake, &mut e);
        assert_eq!(shared.peek().support, Support::Supported);
        fake.0.borrow_mut().glance = None;
        reconnect(&fake, &mut e);
        assert_eq!(shared.peek().support, Support::Supported);
    }

    #[test]
    fn a_wake_looks_at_the_state_at_once() {
        let (fake, mut e, shared) = started();
        fake.set_vpn(vpn(VpnStatus::Error));
        e.handle(Msg::Wake);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
        // Without a sharing a wake reads nothing.
        let idle = Fake::new();
        idle.0.borrow_mut().only_load = true;
        let (mut e, _shared) = engine(&idle);
        e.handle(Msg::Wake);
        assert!(idle.calls().is_empty());
    }

    #[test]
    fn the_loop_ticks_only_while_a_sharing_runs_and_ends_with_its_senders() {
        let (sender, receiver) = mpsc::channel();
        // A session with nothing queued is a tick; a queued message comes first.
        assert!(matches!(
            next_event(&receiver, Some(Duration::ZERO)),
            Event::Tick
        ));
        sender.send(Msg::Exit).expect("queue");
        assert!(matches!(
            next_event(&receiver, Some(Duration::ZERO)),
            Event::Message(Msg::Exit)
        ));
        sender.send(Msg::Wake).expect("queue");
        assert!(matches!(
            next_event(&receiver, None),
            Event::Message(Msg::Wake)
        ));
        drop(sender);
        assert!(matches!(
            next_event(&receiver, Some(Duration::ZERO)),
            Event::Closed
        ));
        assert!(matches!(next_event(&receiver, None), Event::Closed));
    }

    /// The `ev=` words of the lines written so far.
    fn events(fake: &Fake) -> Vec<String> {
        fake.lines()
            .iter()
            .filter_map(|line| line.split(' ').nth(3))
            .map(|word| word.trim_start_matches("ev=").to_string())
            .collect()
    }

    fn wrote(fake: &Fake, tail: &str) -> bool {
        fake.lines().iter().any(|line| line.contains(tail))
    }

    #[test]
    fn with_a_kill_switch_the_hotspot_waits_for_the_guard() {
        let fake = Fake::new();
        fake.kill_switch_on();
        // Asked for when the hotspot was seen, half a second before the move is due.
        fake.core_answers(MOVE_DELAY + Duration::from_millis(500), ARMED);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        // Until the core has answered, the devices of the hotspot are past the VPN, and the log says so.
        assert_eq!(
            events(&fake),
            ["windows", "open", "start", "guard", "open", "call", "call", "on"]
        );
        assert!(wrote(&fake, " ev=guard word=armed ms=500"));
        assert!(fake.signal(), "the running sharing keeps the signal");
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(!fake.signal());
        assert!(wrote(&fake, " ev=guard word=cleared ms="));
    }

    #[test]
    fn no_confirmation_leaves_the_hotspot_untouched() {
        type Setup = fn(&Fake);
        let cases: [(&str, &str, Setup); 3] = [
            ("no word", " ev=guard word=late ms=3000", Fake::core_silent),
            ("failed", " ev=guard word=failed ms=0", |f| {
                f.core_answers(Duration::from_millis(250), FAILED)
            }),
            ("no event", " ev=guard word=failed ms=0", |f| {
                f.0.borrow_mut().signal_refused = true
            }),
        ];
        for (what, line, setup) in cases {
            let fake = Fake::new();
            fake.kill_switch_on();
            setup(&fake);
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(fake.calls(), ["save:intended", "clear"], "{what}");
            assert!(waits_after(&fake, &shared, Reason::Guard), "{what}");
            back_on_its_cable(&fake);
            assert_eq!(fake.signal(), what != "no event", "{what}: it is asked for");
            assert!(wrote(&fake, line), "{what}: {:?}", fake.lines());
        }
    }

    /// Runs `change` once, at the first pause from 500 ms of fake time on.
    fn in_the_wait(fake: &Fake, change: impl FnOnce(&mut World) + 'static) {
        let mut change = Some(change);
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            if world.elapsed >= Duration::from_millis(500) {
                if let Some(change) = change.take() {
                    change(world);
                }
            }
        }));
    }

    #[test]
    fn a_core_that_ends_before_it_answers_is_a_missing_vpn() {
        // Without a core nothing is tried and nothing is written.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.core_ends();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert_eq!(events(&fake), ["windows"]);

        let fake = Fake::new();
        fake.kill_switch_on();
        fake.core_silent();
        in_the_wait(&fake, World::core_ends);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert_eq!(fake.calls(), ["save:intended", "clear"]);
        assert!(!wrote(&fake, "word=late"), "{:?}", fake.lines());
        assert!(fake.0.borrow().elapsed <= MOVE_DELAY + POLL);
        assert!(fake.signal(), "the next core arms itself from it");
    }

    #[test]
    fn an_exit_or_a_switch_ends_the_wait_at_once() {
        for exit in [true, false] {
            let fake = Fake::new();
            fake.kill_switch_on();
            fake.core_silent();
            let (mut e, shared) = engine(&fake);
            let closing = Arc::clone(&shared);
            in_the_wait(&fake, move |world| {
                if exit {
                    closing.begin_exit();
                } else {
                    world.vpn.switching = true;
                }
            });
            share(&fake, &mut e);
            if exit {
                assert_eq!(view(&shared), (Phase::Off, Some(Reason::Vpn)));
            } else {
                assert!(waits_after(&fake, &shared, Reason::Vpn));
            }
            assert_eq!(fake.calls(), ["save:intended", "clear"]);
            assert_eq!(fake.signal(), !exit);
            assert!(fake.0.borrow().elapsed <= MOVE_DELAY + POLL);
        }
    }

    #[test]
    fn an_old_answer_is_waited_out() {
        let (fake, mut e, shared) = protected_sharing();
        switch(&mut e, false);
        fake.core_silent();
        switch(&mut e, true);
        e.on_timer();
        assert_eq!(view(&shared), (Phase::Waiting, None));
        // A slow core lets go only now, and arms itself anew a second later.
        {
            let mut world = fake.0.borrow_mut();
            let now = world.elapsed;
            let half = Duration::from_millis(500);
            world.core_due.push((now + half, RELEASED));
            world.core_due.push((now + half * 3, ARMED));
        }
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(
            wrote(&fake, " ev=guard word=armed ms=500"),
            "{:?}",
            fake.lines()
        );
    }

    #[test]
    fn the_guard_is_looked_at_again_before_the_start() {
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "stop" {
                let pid = world.core_pid;
                world.core.line(RELEASED, pid);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Guard));
        assert_eq!(fake.count("start:tunnel"), 0);
        assert_eq!(fake.count("start:prior"), 1, "the hotspot is given back");
        assert!(fake.signal(), "it is still to share");
    }

    /// Runs `change` in the middle of the Windows operation `at`.
    fn in_the_call(fake: &Fake, at: &'static str, change: fn(&mut World)) {
        fake.0.borrow_mut().on_call = Some(Box::new(move |world, what| {
            if what == at {
                change(world);
            }
        }));
    }

    fn the_core_lets_go(world: &mut World) {
        let pid = world.core_pid;
        world.core.line(RELEASED, pid);
    }

    #[test]
    fn a_core_that_ends_during_the_stop_starts_nothing() {
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        in_the_call(&fake, "stop", World::core_ends);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert_eq!(fake.count("start:tunnel"), 0);
        assert_eq!(fake.count("start:prior"), 1, "the hotspot is given back");
        assert!(fake.signal(), "the next core arms itself from it");
    }

    #[test]
    fn a_core_that_changes_while_the_hotspot_comes_up_shares_nothing() {
        type Change = fn(&mut World);
        let cases: [(Change, Reason); 2] = [
            (World::core_ends, Reason::Vpn),
            (the_core_lets_go, Reason::Guard),
        ];
        for (change, reason) in cases {
            let fake = Fake::new();
            fake.kill_switch_on();
            in_the_call(&fake, "start:tunnel", change);
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert!(waits_after(&fake, &shared, reason), "{reason:?}");
            assert_eq!(fake.count("stop"), 2, "the hotspot does not stay on it");
            assert!(!events(&fake).contains(&"on".to_string()), "never told");
            back_on_its_cable(&fake);
            assert!(fake.signal(), "it is still to share");
        }

        // Also while the address of the hotspot is waited for.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.0.borrow_mut().live.hs_in_range = Some(false);
        in_the_wait(&fake, World::core_ends);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert!(fake.0.borrow().elapsed < MOVE_DELAY + secs(1));

        // Without a block nothing is looked at again.
        let fake = Fake::new();
        in_the_call(&fake, "start:tunnel", World::core_ends);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn the_signal_is_cleared_before_the_earlier_connection_starts() {
        // Only a hotspot that is still to share a running VPN stays behind the guard.
        type End = fn(&Fake, &mut Engine<Fake>);
        let ends: [(&str, End, bool); 4] = [
            ("the setting", |_, e| switch(e, false), false),
            ("the exit", |_, e| closes(e), false),
            (
                "the end of the VPN",
                |f, e| {
                    f.set_vpn(vpn(VpnStatus::Error));
                    e.tick();
                },
                false,
            ),
            (
                "a guard that failed",
                |f, e| {
                    f.core_says(FAILED);
                    e.tick();
                },
                true,
            ),
        ];
        for (how, end, stays) in ends {
            let (fake, mut e, _shared) = protected_sharing();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let out = Arc::clone(&seen);
            fake.0.borrow_mut().on_call = Some(Box::new(move |world, what| {
                if what == "start:prior" {
                    out.lock().expect("seen").push(world.signal);
                }
            }));
            end(&fake, &mut e);
            assert_eq!(*seen.lock().expect("seen"), [stays], "{how}");
            assert_eq!(fake.signal(), stays, "{how}");
            back_on_its_cable(&fake);
        }

        // Windows ended the hotspot. With its tunnel gone it waits for the VPN, which does not come
        // back here; else the user turned it off.
        for tunnel_gone in [true, false] {
            let (fake, mut e, shared) = protected_sharing();
            fake.set_vpn(vpn(VpnStatus::Reconnecting));
            if tunnel_gone {
                fake.core_ends();
            }
            fake.turn_hotspot_off_outside();
            e.tick();
            assert_eq!(fake.signal(), tunnel_gone, "the next core arms itself");
            fake.set_vpn(vpn(VpnStatus::Error));
            e.tick();
            let reason = if tunnel_gone {
                Reason::VpnEnded
            } else {
                Reason::Windows
            };
            assert_eq!(view(&shared), (Phase::Off, Some(reason)));
            assert_eq!(fake.count("start:prior"), usize::from(tunnel_gone));
            assert!(!fake.signal(), "tunnel_gone={tunnel_gone}");
        }
    }

    #[test]
    fn stuck_lets_go_once_the_hotspot_is_off() {
        // It is to share, and it may be anywhere: its devices are held back.
        let (fake, mut e, shared) = protected_sharing();
        fake.queue_stop(Step::nothing_happens(ok(10)));
        e.finish(Some(Cause::of(Reason::Cable)));
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(e.watching(), "the signal is set, so somebody has to look");
        ticks(&fake, &mut e, 2);
        assert!(fake.signal(), "the hotspot is still on");
        let before = fake.calls().len();
        // The user switches it off in Windows, as the settings say. A hotspot of their own must not
        // find the guard there.
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert!(!fake.signal());
        assert!(!e.watching());
        assert_eq!(&fake.calls()[before..], ["clear"], "Windows is only read");

        // With the setting off nobody is held back, wherever the hotspot is.
        let (fake, mut e, shared) = protected_sharing();
        fake.queue_stop(Step::nothing_happens(ok(10)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        ticks(&fake, &mut e, 1);
        assert!(!fake.signal());
    }

    #[test]
    fn after_a_start_of_unknown_end_off_has_to_hold() {
        // `off` proves nothing while the start may still land. The next try asks for a stop, which runs
        // behind it.
        let (fake, mut e, shared) = off_after_a_start_of_unknown_end();
        let before = fake.calls().len();
        ticks(&fake, &mut e, 4);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(fake.signal());
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(&fake.calls()[before..], ["stop", "clear"]);
        assert!(!fake.signal());

        // The start lands before that: the hotspot is given back.
        let (fake, mut e, shared) = off_after_a_start_of_unknown_end();
        ticks(&fake, &mut e, 2);
        fake.set_live(TsWord::On, Some(true), Some(false));
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(fake.signal());
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        back_on_its_cable(&fake);
    }

    /// The start of a move ended without a state, and the hotspot reads `off` since.
    fn off_after_a_start_of_unknown_end() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.queue_start(Step::becomes(timed_out(15_000), TsWord::Unk));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        fake.turn_hotspot_off_outside();
        (fake, e, shared)
    }

    #[test]
    fn a_start_refused_by_the_guard_leaves_the_hotspot_alone() {
        // Whatever Windows shows after the wait: nothing was touched, so nothing is given back. The
        // user switched the hotspot off meanwhile, turned it on, or it cannot be read now.
        for ts in [TsWord::Off, TsWord::On, TsWord::Trans, TsWord::Unk] {
            let fake = Fake::new();
            fake.kill_switch_on();
            fake.core_silent();
            in_the_wait(&fake, move |world| world.live.ts = ts);
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert!(waits_after(&fake, &shared, Reason::Guard), "{ts:?}");
            assert_eq!(fake.calls(), ["save:intended", "clear"], "{ts:?}");
        }

        // A record that cannot be cleared stays, as after any other end.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.core_silent();
        fake.0.borrow_mut().clear_ok = false;
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(fake.signal(), "it is still to share");
        fake.0.borrow_mut().clear_ok = true;
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Off);
        assert!(!fake.signal());

        // The same, and the user switched the own hotspot off during the wait.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        fake.core_silent();
        fake.0.borrow_mut().clear_ok = false;
        in_the_wait(&fake, |world| {
            world.live.ts = TsWord::Off;
            world.live.fwd.uplink = Some(false);
        });
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        fake.0.borrow_mut().clear_ok = true;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.count("start:prior"), 0);
        assert_eq!(fake.hotspot(), TsWord::Off);
    }

    /// The hotspot was on, the app's stop of it is not confirmed and the state cannot be read:
    /// `stuck` with the record of a start.
    fn stuck_before_the_start(fake: &Fake) -> (Engine<Fake>, Arc<Shared>) {
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        fake.queue_stop(Step::becomes(timed_out(10_000), TsWord::Unk));
        let (mut e, shared) = engine(fake);
        share(fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.stored_stage(), Some(Stage::Intended));
        assert!(fake.signal());
        (e, shared)
    }

    #[test]
    fn a_hotspot_seen_on_after_stuck_is_never_turned_on_again() {
        // The record cannot take the new stage in the second round: this run still knows it.
        for writable in [true, false] {
            let fake = Fake::new();
            let (mut e, shared) = stuck_before_the_start(&fake);
            if !writable {
                fake.0.borrow_mut().fail_save.push(Stage::Applied);
            }
            fake.set_live(TsWord::On, Some(true), Some(false));
            if writable {
                ticks(&fake, &mut e, 3);
                assert_eq!(fake.count("save:applied"), 1, "once is enough");
            } else {
                // The next start of the app reads the disk, so it is tried until the disk takes it.
                ticks(&fake, &mut e, 2);
                assert_eq!(fake.stored_stage(), Some(Stage::Intended));
                fake.0.borrow_mut().fail_save.clear();
                ticks(&fake, &mut e, 1);
            }
            assert_eq!(view(&shared), (Phase::Stuck, None));
            assert_eq!(fake.stored_stage(), Some(Stage::Applied));
            let written = fake.count("save:applied");
            // The user switches it off, as the window says.
            fake.turn_hotspot_off_outside();
            ticks(&fake, &mut e, 1);
            assert_eq!(fake.count("save:applied"), written);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
            assert_eq!(fake.count("start:prior"), 0);
            assert!(!fake.signal());
        }
    }

    /// The worker's own loop: it does something only when it asks for it. True when it is idle.
    fn run_for(fake: &Fake, e: &mut Engine<Fake>, seconds: u64) -> bool {
        let end = fake.now() + secs(seconds);
        while fake.now() < end {
            let Some(wait) = e.next_wait() else {
                return true;
            };
            fake.advance(wait);
            e.on_timer();
        }
        false
    }

    #[test]
    fn a_return_that_lands_late_ends_by_itself() {
        // The earlier connection gives no answer in time: the next try finds the hotspot on, or turns
        // it on.
        type Stick = fn(&Fake, &mut Engine<Fake>);
        let sticks: [(&str, Stick); 3] = [
            ("the setting", |f, e| {
                share(f, e);
                switch(e, false);
            }),
            ("the setting with a Kill Switch", |f, e| {
                f.kill_switch_on();
                share(f, e);
                switch(e, false);
            }),
            ("the start of the app", |f, e| {
                f.set_vpn(vpn(VpnStatus::Disconnected));
                f.load_next(Loaded::Ours(record(Stage::Restoring, true)));
                e.sweep();
            }),
        ];
        for (what, stick) in sticks {
            for after in [17, 25] {
                let fake = Fake::new();
                fake.queue_prior(Step::later(timed_out(15_000), secs(after)));
                let (mut e, shared) = engine(&fake);
                stick(&fake, &mut e);
                assert_eq!(view(&shared), (Phase::Stuck, None), "{what}");
                assert_eq!(fake.stored_stage(), Some(Stage::Restoring), "{what}");
                assert!(!fake.signal(), "{what}: the devices are not held back");
                run_for(&fake, &mut e, 60);
                assert_eq!(view(&shared).0, Phase::Off, "{what}");
                back_on_its_cable(&fake);
                assert!(notices(&fake).is_empty(), "{what}: nothing is left to tell");
            }
        }
    }

    #[test]
    fn a_hotspot_beside_an_end_that_did_not_work_has_its_line() {
        // The earlier connection does not come back, and later its user turns the hotspot on.
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        for _ in 0..3 {
            fake.queue_prior(Step::nothing_happens(ok(10)));
        }
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        let lines = || event_lines(&fake, "windows").len();
        let before = lines();
        assert!(!run_for(&fake, &mut e, 3));
        assert_eq!(lines(), before);
        fake.hotspot_on_over_the_cable();
        assert!(!run_for(&fake, &mut e, 1));
        assert_eq!(lines(), before + 1);
        assert!(
            wrote(&fake, " ev=windows on=1 share=0"),
            "{:?}",
            fake.lines()
        );
        // From here on it is its user's: nothing is turned on again.
        let starts = fake.count("start:prior");
        fake.turn_hotspot_off_outside();
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared).0, Phase::Off);
        assert_eq!(fake.count("start:prior"), starts);
    }

    #[test]
    fn a_hotspot_whose_flags_follow_late_is_given_back_in_the_end() {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        in_the_call(&fake, "start:prior", |world| {
            world.live.fwd.tunnel = Some(true)
        });
        fake.queue_prior(Step::at_once(ok(10)).flags_follow(secs(8)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared).0, Phase::Off);
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_restore_that_fails_with_the_hotspot_on_leaves_the_next_off_to_the_user() {
        // Windows shows the tunnel's flag to the end, so nothing is verified, and the app closes:
        // nobody looks any more.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        in_the_call(&fake, "start:prior", |world| {
            world.live.fwd.tunnel = Some(true)
        });
        fake.queue_prior(Step::at_once(ok(10)).flags_follow(secs(3600)));
        closes(&mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.stored_stage(), Some(Stage::Applied));
        let (next, seen) =
            next_start(&fake, TsWord::Off, Some(false), Some(false)).expect("the record stays");
        assert_eq!(seen, (Phase::Off, None));
        assert_eq!(next.count("start:prior"), 0);
    }

    #[test]
    fn a_stop_that_lands_after_stuck_gives_the_own_hotspot_back() {
        // It never read as on again, so the app's own stop is what turned it off.
        let fake = Fake::new();
        let (mut e, shared) = stuck_before_the_start(&fake);
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 4);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!(fake.count("start:prior"), 1);
        back_on_its_cable(&fake);
    }

    #[test]
    fn stuck_ends_when_the_own_hotspot_is_as_it_was() {
        // The stop never reached Windows: on over the cable, as before the move.
        let fake = Fake::new();
        let (mut e, shared) = stuck_before_the_start(&fake);
        fake.set_live(TsWord::On, Some(false), Some(true));
        ticks(&fake, &mut e, 4);
        assert_eq!(
            view(&shared),
            (Phase::Stuck, None),
            "the flags may follow later"
        );
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert!(fake.signal(), "it is still to share");
        back_on_its_cable(&fake);
        assert_eq!(fake.count("stop"), 1, "only the one of the move");
        assert_eq!(fake.count("start:prior"), 0);

        // A flag that follows late is the tunnel's: this is not as before.
        let fake = Fake::new();
        let (mut e, shared) = stuck_before_the_start(&fake);
        fake.set_live(TsWord::On, Some(false), Some(true));
        ticks(&fake, &mut e, 3);
        fake.set_live(TsWord::On, Some(true), Some(false));
        ticks(&fake, &mut e, 2);
        assert!(waits_after(&fake, &shared, Reason::Timeout));
        assert_eq!((fake.count("stop"), fake.count("start:prior")), (2, 1));
        back_on_its_cable(&fake);
    }

    #[test]
    fn the_end_of_the_vpn_tries_a_stuck_restore_once_more() {
        for stops in [true, false] {
            let (fake, mut e, shared) = protected_sharing();
            fake.queue_stop(Step::nothing_happens(ok(10)));
            e.finish(Some(Cause::of(Reason::Cable)));
            assert_eq!(view(&shared), (Phase::Stuck, None));
            // A reconnect, a server switch and a hold leave it alone: a new core arms itself.
            for vpn in [
                vpn(VpnStatus::Reconnecting),
                VpnFacts {
                    switching: true,
                    user_disconnect: true,
                    ..vpn(VpnStatus::Disconnected)
                },
                VpnFacts {
                    held: true,
                    ..vpn(VpnStatus::Error)
                },
            ] {
                fake.set_vpn(vpn);
                ticks(&fake, &mut e, 1);
            }
            assert_eq!(
                fake.count("stop"),
                2,
                "the one of the move and the failed one"
            );
            // The user disconnects: the tunnel goes with its core, and the devices have nothing.
            fake.core_ends();
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            if !stops {
                fake.queue_stop(Step::nothing_happens(ok(10)));
            }
            ticks(&fake, &mut e, 1);
            assert_eq!(fake.count("stop"), 3);
            if stops {
                assert_eq!(view(&shared).0, Phase::Off);
                assert!(!fake.signal());
                back_on_its_cable(&fake);
                continue;
            }
            assert_eq!(view(&shared), (Phase::Stuck, None));
            ticks(&fake, &mut e, 5);
            assert_eq!(fake.count("stop"), 3, "once per end of the VPN");
            // The VPN comes back and ends again.
            fake.new_core(true);
            fake.set_vpn(connected());
            ticks(&fake, &mut e, 1);
            assert_eq!(fake.count("stop"), 3);
            fake.core_ends();
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            ticks(&fake, &mut e, 1);
            assert_eq!(fake.count("stop"), 4);
            assert_eq!(view(&shared).0, Phase::Off);
        }
    }

    #[test]
    fn stuck_waits_longer_each_time_when_nothing_can_be_written() {
        // The own stop landed late and the disk takes no stage: the hotspot is not turned on, and
        // nothing is tried again every second.
        let fake = Fake::new();
        let (mut e, shared) = stuck_before_the_start(&fake);
        fake.0.borrow_mut().fail_save.push(Stage::Restoring);
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 5);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        let (calls, lines) = (fake.calls(), fake.lines());
        ticks(&fake, &mut e, 7);
        assert_eq!(fake.calls(), calls, "it is only looked at");
        assert_eq!(fake.lines(), lines);
        // Its user turns it on and off again: from there on the app does not turn it on.
        fake.hotspot_on_over_the_cable();
        ticks(&fake, &mut e, 1);
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.count("start:prior"), 0);
        assert_eq!(fake.hotspot(), TsWord::Off);
    }

    #[test]
    fn a_long_silence_does_not_count_as_a_hotspot_that_stays_off() {
        // The computer slept, so the next try is long due. It asks for a stop, which runs behind the start.
        let (fake, mut e, shared) = off_after_a_start_of_unknown_end();
        ticks(&fake, &mut e, 2);
        let before = fake.calls().len();
        fake.advance(secs(3600));
        e.tick();
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(&fake.calls()[before..], ["stop", "clear"]);
        assert!(!fake.signal());

        // With the tries spent only the readings count, and a sleep is no more than one of them.
        let (fake, mut e, shared) = off_after_a_start_of_unknown_end();
        e.stuck.refused = STUCK_TRIES + 1;
        let before = fake.calls().len();
        ticks(&fake, &mut e, 2);
        fake.advance(secs(3600));
        e.tick();
        ticks(&fake, &mut e, 11);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(fake.signal());
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(&fake.calls()[before..], ["clear"]);
    }

    #[test]
    fn a_hotspot_given_back_is_the_users_even_when_its_record_stays() {
        for writable in [true, false] {
            let fake = Fake::new();
            fake.hotspot_on_over_the_cable();
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            fake.0.borrow_mut().clear_ok = false;
            if !writable {
                fake.0.borrow_mut().fail_save.push(Stage::Applied);
            }
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Stuck, None));
            assert_eq!(fake.count("start:prior"), 1);
            assert_eq!(fake.hotspot(), TsWord::On, "it was given back");
            // The user switches their own hotspot off; the next press must not turn it on.
            fake.turn_hotspot_off_outside();
            fake.0.borrow_mut().clear_ok = true;
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
            assert_eq!(fake.count("start:prior"), 1);
            assert_eq!(fake.hotspot(), TsWord::Off);
        }
    }

    #[test]
    fn a_signal_that_could_not_be_cleared_is_cleared_later() {
        let (fake, mut e, shared) = protected_sharing();
        fake.0.borrow_mut().signal_refused = true;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(fake.signal());
        assert!(e.watching());
        ticks(&fake, &mut e, 3);
        assert!(fake.signal());
        fake.0.borrow_mut().signal_refused = false;
        ticks(&fake, &mut e, 1);
        assert!(!fake.signal());
        assert!(!e.watching());
    }

    #[test]
    fn without_a_block_nothing_changes() {
        let fake = Fake::new();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(
            fake.signal(),
            "a later core of this sharing may have a block"
        );
        assert_eq!(events(&fake), ["windows", "start", "call", "call", "on"]);
        assert!(!fake
            .0
            .borrow()
            .trace
            .iter()
            .any(|(_, what)| what == "pause"));
        switch(&mut e, false);
        assert!(!fake.signal());
        assert!(!wrote(&fake, "ev=guard"), "{:?}", fake.lines());
    }

    /// A sharing that is `on` behind a confirmed guard.
    fn protected_sharing() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        (fake, e, shared)
    }

    /// Ticks one second apart.
    fn ticks(fake: &Fake, e: &mut Engine<Fake>, seconds: u32) {
        for _ in 0..seconds {
            fake.advance(secs(1));
            e.tick();
        }
    }

    /// The uplink forwards and the tunnel does not.
    fn to_the_cable(fake: &Fake) {
        fake.set_live(TsWord::On, Some(false), Some(true));
    }

    /// The first tick that sees a status of a gap or of a hold.
    fn into(fake: &Fake, e: &mut Engine<Fake>, held: bool) {
        fake.set_vpn(VpnFacts {
            status: VpnStatus::Reconnecting,
            held,
            ..connected()
        });
        fake.advance(secs(1));
        e.tick();
    }

    #[test]
    fn a_hold_with_an_armed_guard_lasts_for_hours() {
        // One core all the time: its tunnel stands, and its guard holds the devices back.
        let (fake, mut e, shared) = protected_sharing();
        to_the_cable(&fake);
        into(&fake, &mut e, true);
        for _ in 0..4 * 3600 {
            fake.grow(cable_second());
            ticks(&fake, &mut e, 1);
        }
        assert_eq!(view(&shared), (Phase::Held, None));
        assert_eq!(fake.count("stop"), 1, "only the one of the move");
        assert!(fake.signal());

        // A hold that starts a core for every try: the hotspot waits off, and nobody asks Windows for
        // anything until the VPN is back.
        let (fake, mut e, shared) = protected_sharing();
        fake.core_ends();
        into(&fake, &mut e, true);
        for second in 0..4 * 3600 {
            match second % 600 {
                100 => fake.new_core(true),
                400 => fake.core_ends(),
                _ => {}
            }
            ticks(&fake, &mut e, 1);
        }
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!((fake.count("stop"), fake.count("start:tunnel")), (2, 1));
        assert!(fake.signal());
        fake.new_core(true);
        fake.set_vpn(connected());
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_gap_without_a_guard_ends_at_eight_seconds_not_at_seven() {
        for held in [false, true] {
            let (fake, mut e, shared) = protected_sharing();
            fake.core_says(RELEASED);
            to_the_cable(&fake);
            into(&fake, &mut e, held);
            ticks(&fake, &mut e, 7);
            assert_eq!(fake.count("stop"), 1, "held={held}");
            ticks(&fake, &mut e, 1);
            assert!(waits_after(&fake, &shared, Reason::Cable));
            assert_eq!(fake.count("stop"), 1, "it is on its cable already");
            assert!(fake.signal());
        }
    }

    #[test]
    fn an_open_way_past_the_vpn_has_a_line() {
        for held in [false, true] {
            let (fake, mut e, shared) = protected_sharing();
            fake.core_says(RELEASED);
            to_the_cable(&fake);
            into(&fake, &mut e, held);
            let open = format!(
                " ev=open on=1 vpn=reconnecting held={} guard=released f_tun=0 f_up=1 f_hs=na",
                u8::from(held)
            );
            assert!(wrote(&fake, &open), "{:?}", fake.lines());
            ticks(&fake, &mut e, 4);
            assert_eq!(event_lines(&fake, "open").len(), 1, "not one per second");
            // The guard is armed again: the way is closed, and the line says for how long it was
            // open, from the last look before it on.
            fake.core_says(ARMED);
            ticks(&fake, &mut e, 1);
            assert_eq!(event_lines(&fake, "open").len(), 2);
            assert!(wrote(&fake, " ev=open on=0 ms=6000"), "{:?}", fake.lines());
            // Open again, and the end of the sharing leaves the hotspot on its cable.
            fake.core_says(FAILED);
            ticks(&fake, &mut e, 1);
            assert!(wrote(&fake, " guard=failed f_tun=0 f_up=1"));
            ticks(&fake, &mut e, 8);
            assert!(waits_after(&fake, &shared, Reason::Cable));
            assert_eq!(event_lines(&fake, "open").len(), 3, "{:?}", fake.lines());
            // Now it does again: the way is closed, also through the move that follows.
            fake.set_vpn(connected());
            fake.core_says(ARMED);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None));
            ticks(&fake, &mut e, 2);
            assert_eq!(event_lines(&fake, "open").len(), 4, "{:?}", fake.lines());
        }

        // The core went by itself: the way is open until the app has turned the hotspot off.
        let (fake, mut e, shared) = protected_sharing();
        fake.core_ends();
        to_the_cable(&fake);
        into(&fake, &mut e, false);
        assert_eq!(view(&shared), (Phase::Parked, None));
        let open = " ev=open on=1 vpn=reconnecting held=0 guard=nocore f_tun=0 f_up=1 f_hs=na";
        assert!(wrote(&fake, open), "{:?}", fake.lines());
        ticks(&fake, &mut e, 60);
        assert_eq!(event_lines(&fake, "open").len(), 2, "{:?}", fake.lines());
    }

    #[test]
    fn a_way_that_is_guarded_or_leads_nowhere_is_not_open() {
        // An armed guard, a tunnel that still forwards, a cable that does not, no flags at all.
        type Way = fn(&Fake);
        let ways: [Way; 4] = [
            to_the_cable,
            |f| {
                f.core_ends();
                f.set_live(TsWord::On, Some(true), Some(true));
            },
            |f| {
                f.core_ends();
                f.set_live(TsWord::On, Some(false), Some(false));
            },
            |f| {
                f.core_ends();
                f.set_live(TsWord::On, None, None);
            },
        ];
        for (number, way) in ways.into_iter().enumerate() {
            let (fake, mut e, _shared) = protected_sharing();
            way(&fake);
            into(&fake, &mut e, false);
            ticks(&fake, &mut e, 5);
            assert!(event_lines(&fake, "open").is_empty(), "way {number}");
        }
        // Without a Kill Switch nothing was promised to the devices.
        let (fake, mut e, _shared) = started();
        to_the_cable(&fake);
        into(&fake, &mut e, false);
        ticks(&fake, &mut e, 5);
        assert!(event_lines(&fake, "open").is_empty());
        // Nor is it once the VPN is back without one.
        let (fake, mut e, _shared) = protected_sharing();
        into(&fake, &mut e, false);
        fake.new_core(false);
        to_the_cable(&fake);
        fake.set_vpn(connected());
        ticks(&fake, &mut e, 1);
        assert!(event_lines(&fake, "open").is_empty(), "{:?}", fake.lines());
    }

    #[test]
    fn a_way_that_opens_while_windows_is_waited_for_has_its_line() {
        // The core ends in the middle, and nobody ticks then.
        fn opens(world: &mut World) {
            world.core_ends();
            world.live.fwd.tunnel = None;
            world.live.fwd.uplink = Some(true);
        }
        let first = " ev=open on=1 vpn=connected held=0 guard=nocore f_tun=na f_up=1 f_hs=na";
        // The stop of a sharing.
        let (fake, mut e, shared) = protected_sharing();
        in_the_call(&fake, "stop", opens);
        fake.queue_stop(Step::later(timed_out(10_000), secs(5)));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(wrote(&fake, first), "{:?}", fake.lines());
        assert!(wrote(&fake, " ev=open on=0 ms=15000"), "{:?}", fake.lines());
        assert_eq!(event_lines(&fake, "open").len(), 2);

        // The stop that a start begins with: the devices of the user's own hotspot were held back
        // until then. It is given back to wait for the next core, so the way is open again.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        let (mut e, shared) = engine(&fake);
        in_the_call(&fake, "stop", opens);
        fake.queue_stop(Step::later(timed_out(10_000), secs(5)));
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert_eq!(fake.hotspot(), TsWord::On);
        assert!(wrote(&fake, first), "{:?}", fake.lines());
        assert_eq!(event_lines(&fake, "open").len(), 3, "{:?}", fake.lines());

        // The look at a hotspot whose VPN is back.
        let (fake, mut e, shared) = protected_sharing();
        into(&fake, &mut e, false);
        fake.advance(secs(1));
        to_the_cable(&fake);
        fake.set_vpn(connected());
        in_the_wait(&fake, opens);
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert!(wrote(&fake, first), "{:?}", fake.lines());
        assert_eq!(event_lines(&fake, "open").len(), 3, "{:?}", fake.lines());
    }

    #[test]
    fn a_way_that_opens_and_closes_in_one_call_has_its_line_too() {
        let first = " ev=open on=1 vpn=connected held=0 guard=nocore f_tun=0 f_up=1 f_hs=na";
        // The core ends at the beginning of a stop that takes nine seconds: the first reading after
        // it is off. First the user's own hotspot at a start.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.kill_switch_on();
        let (mut e, shared) = engine(&fake);
        in_the_call(&fake, "stop", World::core_ends);
        fake.queue_stop(Step::at_once(ok(9_000)));
        share(&fake, &mut e);
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert!(wrote(&fake, first), "{:?}", fake.lines());
        assert!(wrote(&fake, " ev=open on=0 ms=9000"), "{:?}", fake.lines());
        // It is given back to wait for the next core: open again.
        assert_eq!(event_lines(&fake, "open").len(), 3, "{:?}", fake.lines());

        // Then a sharing that Windows has moved to the cable, behind its guard, at a server switch. With
        // its core alive a slow stop opens nothing.
        for ends in [true, false] {
            let (fake, mut e, shared) = protected_sharing();
            to_the_cable(&fake);
            ticks(&fake, &mut e, 2);
            if ends {
                in_the_call(&fake, "stop", World::core_ends);
            }
            fake.queue_stop(Step::at_once(ok(9_000)));
            let goes = CoreGoes::begin(Some(&shared));
            e.handle(Msg::Park);
            drop(goes);
            assert_eq!(view(&shared), (Phase::Parked, None));
            assert_eq!(wrote(&fake, first), ends, "{:?}", fake.lines());
            assert_eq!(wrote(&fake, " ev=open on=0 ms=9000"), ends);
            assert_eq!(event_lines(&fake, "open").is_empty(), !ends);
        }

        // A reading that took five seconds, with another guarded core behind it.
        let (fake, mut e, _shared) = protected_sharing();
        to_the_cable(&fake);
        ticks(&fake, &mut e, 1);
        fake.new_core(true);
        fake.advance(secs(4));
        ticks(&fake, &mut e, 1);
        assert!(wrote(&fake, first), "{:?}", fake.lines());
        assert!(wrote(&fake, " ev=open on=0 ms=5000"), "{:?}", fake.lines());
        assert_eq!(event_lines(&fake, "open").len(), 2);
    }

    #[test]
    fn a_reading_that_failed_does_not_end_an_open_way() {
        let (fake, mut e, _shared) = protected_sharing();
        fake.core_says(RELEASED);
        to_the_cable(&fake);
        into(&fake, &mut e, true);
        for (ts, tunnel, uplink) in [
            (TsWord::Err, None, None),
            (TsWord::Unk, Some(false), Some(false)),
            (TsWord::Trans, Some(false), Some(true)),
            (TsWord::On, None, None),
            (TsWord::On, Some(false), Some(true)),
        ] {
            fake.set_live(ts, tunnel, uplink);
            ticks(&fake, &mut e, 1);
            assert_eq!(event_lines(&fake, "open").len(), 1, "{ts:?} {uplink:?}");
        }
        fake.core_says(ARMED);
        ticks(&fake, &mut e, 1);
        assert!(wrote(&fake, " ev=open on=0 ms=7000"), "{:?}", fake.lines());
    }

    #[test]
    fn an_open_way_of_a_stuck_sharing_has_its_line_too() {
        // The sharing ended, its hotspot does not go off, and the core ends: the devices may use the cable.
        let (fake, mut e, shared) = protected_sharing();
        fake.queue_stop(Step::nothing_happens(ok(10)));
        e.finish(Some(Cause::of(Reason::Cable)));
        assert_eq!(view(&shared), (Phase::Stuck, None));
        to_the_cable(&fake);
        ticks(&fake, &mut e, 2);
        assert!(event_lines(&fake, "open").is_empty(), "the guard is armed");
        fake.core_ends();
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(event_lines(&fake, "open").len(), 1);

        // A hotspot that never left its cable was held back too, until the core ended.
        let fake = Fake::new();
        let (mut e, shared) = stuck_before_the_start(&fake);
        fake.set_live(TsWord::On, Some(false), Some(true));
        ticks(&fake, &mut e, 2);
        assert!(event_lines(&fake, "open").is_empty());
        fake.core_ends();
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(event_lines(&fake, "open").len(), 1);
        // With the setting off nothing is promised to its devices any more.
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Off);
        assert!(wrote(&fake, " ev=open on=0 ms="), "{:?}", fake.lines());
        assert_eq!(event_lines(&fake, "open").len(), 2);

        // The Kill Switch was off at the start; the core of now has it, and its guard failed.
        let (fake, mut e, shared) = started();
        fake.queue_stop(Step::nothing_happens(ok(10)));
        e.finish(Some(Cause::of(Reason::Cable)));
        assert_eq!(view(&shared), (Phase::Stuck, None));
        fake.core_answers(Duration::ZERO, FAILED);
        fake.new_core(true);
        to_the_cable(&fake);
        ticks(&fake, &mut e, 2);
        assert!(wrote(&fake, " ev=open on=1 "), "{:?}", fake.lines());
        assert!(wrote(&fake, " guard=failed "), "{:?}", fake.lines());
    }

    #[test]
    fn bytes_over_the_cable_end_an_unguarded_gap_whatever_the_flags_say() {
        for guarded in [false, true] {
            let (fake, mut e, shared) = protected_sharing();
            if !guarded {
                fake.core_says(RELEASED);
            }
            fake.set_live(TsWord::On, None, None);
            into(&fake, &mut e, false);
            for _ in 0..60 {
                fake.grow(cable_second());
                ticks(&fake, &mut e, 1);
            }
            let expected = if guarded {
                (Phase::Gap, None)
            } else {
                (Phase::Waiting, None)
            };
            assert_eq!(view(&shared), expected, "guarded={guarded}");
            let word = (!guarded).then_some("cable");
            assert_eq!(ended(&fake).as_deref(), word, "guarded={guarded}");
        }
    }

    #[test]
    fn a_flood_ends_a_guarded_hold() {
        let (fake, mut e, shared) = protected_sharing();
        into(&fake, &mut e, true);
        for _ in 0..60 {
            fake.grow(Sums {
                tun_out: 30 * 1024 * 1024,
                up_out: 1024 * 1024,
                ..Sums::default()
            });
            ticks(&fake, &mut e, 1);
        }
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Runaway)));
        assert!(fake.signal(), "the hold goes on, and so does the guard");
        assert_eq!(fake.count("start:tunnel"), 1, "it is not tried again");
    }

    #[test]
    fn a_gap_is_watched_while_the_core_cannot_answer() {
        // The VPN reads connected, but a switch is still going on: no answer is waited for.
        let (fake, mut e, shared) = protected_sharing();
        into(&fake, &mut e, false);
        fake.core_says(RELEASED);
        to_the_cable(&fake);
        fake.set_vpn(VpnFacts {
            switching: true,
            ..connected()
        });
        ticks(&fake, &mut e, 8);
        assert_eq!(view(&shared), (Phase::Gap, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Cable));
        assert!(fake.signal());
    }

    #[test]
    fn a_new_core_that_already_said_failed_ends_the_sharing_at_once() {
        let (fake, mut e, shared) = protected_sharing();
        fake.core_answers(Duration::ZERO, FAILED);
        fake.new_core(true);
        into(&fake, &mut e, false);
        assert_eq!(view(&shared), (Phase::Parked, None));
        fake.set_vpn(connected());
        e.tick();
        assert!(waits_after(&fake, &shared, Reason::Guard));
        assert_eq!(fake.count("start:tunnel"), 1, "the one of the press");
        assert!(
            wrote(&fake, " ev=guard word=failed ms=0"),
            "{:?}",
            fake.lines()
        );
    }

    #[test]
    fn another_rule_starts_its_time_anew() {
        let (fake, mut e, shared) = protected_sharing();
        fake.core_says(RELEASED);
        ticks(&fake, &mut e, 3);
        fake.core_says(ARMED);
        to_the_cable(&fake);
        ticks(&fake, &mut e, 5);
        assert_eq!(view(&shared), (Phase::On, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Cable));
    }

    #[test]
    fn a_gap_that_leaves_the_cable_counts_anew() {
        let (fake, mut e, shared) = protected_sharing();
        fake.core_says(RELEASED);
        to_the_cable(&fake);
        into(&fake, &mut e, false);
        ticks(&fake, &mut e, 5);
        fake.set_live(TsWord::On, Some(false), Some(false));
        ticks(&fake, &mut e, 1);
        to_the_cable(&fake);
        ticks(&fake, &mut e, 8);
        assert_eq!(view(&shared), (Phase::Gap, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Cable));
    }

    #[test]
    fn a_connected_vpn_without_a_guard_ends_after_three_seconds() {
        let (fake, mut e, shared) = protected_sharing();
        fake.core_says(RELEASED);
        ticks(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::On, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Guard));
        assert!(wrote(&fake, " ev=end why=guard"));

        let (fake, mut e, shared) = protected_sharing();
        fake.core_says(FAILED);
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Guard));
    }

    #[test]
    fn a_hotspot_moved_to_the_cable_ends_after_five_seconds() {
        let (fake, mut e, shared) = protected_sharing();
        to_the_cable(&fake);
        ticks(&fake, &mut e, 5);
        assert_eq!(view(&shared), (Phase::On, None));
        ticks(&fake, &mut e, 1);
        assert!(waits_after(&fake, &shared, Reason::Cable));
    }

    #[test]
    fn the_new_core_of_a_reconnect_must_confirm_before_the_sharing_counts() {
        let (fake, mut e, shared) = protected_sharing();
        fake.core_answers(secs(1), ARMED);
        fake.new_core(true);
        fake.set_vpn(connected());
        // One tick turns the hotspot off, the next one asks the core.
        e.tick();
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(wrote(&fake, " ev=guard word=armed ms=1000"));
        let told = events(&fake);
        assert_eq!(told[told.len() - 3..], ["guard", "call", "resume"]);

        let (fake, mut e, shared) = protected_sharing();
        fake.core_silent();
        fake.new_core(true);
        e.tick();
        e.tick();
        assert!(waits_after(&fake, &shared, Reason::Guard));
        assert!(wrote(&fake, " ev=guard word=late ms=3000"));
        assert!(fake.signal());
    }

    #[test]
    fn a_new_core_without_a_block_has_the_trial_rules() {
        let (fake, mut e, shared) = protected_sharing();
        the_vpn_is_back(&fake);
        ticks(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(event_lines(&fake, "resume").len(), 1);
        // No guard rule holds it any more: a gap over the cable has the 15 s of the trial.
        to_the_cable(&fake);
        into(&fake, &mut e, false);
        ticks(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::Gap, None));
    }

    #[test]
    fn a_restart_after_a_reconnect_keeps_the_signal() {
        let (fake, mut e, shared) = protected_sharing();
        into(&fake, &mut e, false);
        fake.set_vpn(connected());
        fake.set_live(TsWord::On, Some(false), Some(false));
        e.tick();
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.count("start:tunnel"), 2, "one restart");
        assert!(fake.signal());
        assert!(!fake.0.borrow().guard_log.contains(&"cleared"));
    }

    #[test]
    fn with_a_kill_switch_a_hotspot_outside_the_range_ends_after_five_seconds() {
        for range in [Some(false), None] {
            let fake = Fake::new();
            fake.kill_switch_on();
            fake.0.borrow_mut().live.hs_in_range = range;
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::SubnetChanged)));
            assert_eq!(
                fake.calls(),
                [
                    "save:intended",
                    "stop",
                    "start:tunnel",
                    "save:restoring",
                    "stop",
                    "start:prior",
                    "clear"
                ]
            );
            // 10 ms of each call and the 5 s of the range.
            let calls = Duration::from_millis(40);
            assert_eq!(fake.0.borrow().elapsed, MOVE_DELAY + RANGE_LIMIT + calls);
        }

        // An address that appears after 4 s is in time.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.0.borrow_mut().live.hs_in_range = Some(false);
        fake.0.borrow_mut().on_pause = Some(Box::new(|world| {
            if world.elapsed >= secs(4) {
                world.live.hs_in_range = Some(true);
            }
        }));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));

        // The app closes during the wait: it does not sit it out.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.0.borrow_mut().live.hs_in_range = Some(false);
        let (mut e, shared) = engine(&fake);
        let closing = Arc::clone(&shared);
        in_the_wait(&fake, move |_| {
            closing.begin_exit();
        });
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Vpn)));
        assert!(fake.0.borrow().elapsed < MOVE_DELAY + secs(1));
    }

    #[test]
    fn without_a_block_the_range_is_not_asked() {
        let fake = Fake::new();
        fake.0.borrow_mut().live.hs_in_range = Some(false);
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(!fake
            .0
            .borrow()
            .trace
            .iter()
            .any(|(_, what)| what == "pause"));
    }

    /// A started app with a connected VPN and nothing shared.
    fn online(fake: &Fake) -> (Engine<Fake>, Arc<Shared>) {
        let (mut e, shared) = engine(fake);
        e.sweep();
        e.handle(Msg::Wake);
        (e, shared)
    }

    /// An adapter event and the second after it.
    fn look(fake: &Fake, e: &mut Engine<Fake>) {
        e.handle(Msg::Look);
        fake.advance(LOOK_DELAY);
        e.on_timer();
    }

    fn traced(fake: &Fake, what: &str) -> usize {
        let world = fake.0.borrow();
        world.trace.iter().filter(|(_, w)| w == what).count()
    }

    fn watches(fake: &Fake) -> Vec<String> {
        let world = fake.0.borrow();
        let all = world.trace.iter().map(|(_, what)| what.clone());
        all.filter(|what| what.starts_with("watch:")).collect()
    }

    #[test]
    fn two_hundred_callbacks_give_one_look() {
        let (shared, receiver) = Shared::new();
        let looks = || {
            receiver
                .try_iter()
                .filter(|msg| matches!(msg, Msg::Look))
                .count()
        };
        for _ in 0..200 {
            shared.ask_look();
        }
        assert_eq!(looks(), 1);
        shared.take_look();
        shared.ask_look();
        assert_eq!(
            looks(),
            1,
            "after the worker took it, the next one is queued"
        );
    }

    /// The VPN is not there but on its way, or in a hold.
    fn on_its_way() -> [VpnFacts; 5] {
        let held = |status| VpnFacts {
            held: true,
            ..vpn(status)
        };
        [
            vpn(VpnStatus::Connecting),
            vpn(VpnStatus::Reconnecting),
            vpn(VpnStatus::Recovering),
            held(VpnStatus::Reconnecting),
            held(VpnStatus::Error),
        ]
    }

    #[test]
    fn the_worker_listens_while_the_vpn_is_on_its_way() {
        for facts in on_its_way() {
            let fake = Fake::new();
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            let (mut e, _shared) = online(&fake);
            assert!(watches(&fake).is_empty());
            wake(&fake, &mut e, facts);
            assert_eq!(watches(&fake), ["watch:on"], "{facts:?}");
            wake(&fake, &mut e, connected());
            wake(&fake, &mut e, facts);
            assert_eq!(watches(&fake), ["watch:on"], "{facts:?}");
            wake(&fake, &mut e, vpn(VpnStatus::Error));
            assert_eq!(watches(&fake), ["watch:on", "watch:off"], "{facts:?}");
        }
    }

    fn notices(fake: &Fake) -> Vec<String> {
        let world = fake.0.borrow();
        let all = world.trace.iter().map(|(_, what)| what.clone());
        all.filter(|what| what.starts_with("notice:")).collect()
    }

    fn wake(fake: &Fake, e: &mut Engine<Fake>, facts: VpnFacts) {
        fake.set_vpn(facts);
        e.handle(Msg::Wake);
    }

    /// The wait that is pending, to its end.
    fn wait_out(fake: &Fake, e: &mut Engine<Fake>) {
        let wait = e.next_wait().expect("something is due");
        fake.advance(wait);
        e.on_timer();
    }

    // ---- the user's own hotspot beside the VPN (D-36) ----

    /// The user turns the hotspot on in Windows beside a running VPN, and the worker has just seen it.
    fn seen_on(fake: &Fake) -> (Engine<Fake>, Arc<Shared>) {
        let (mut e, shared) = online(fake);
        assert!(run_for(fake, &mut e, 10), "nothing to look at");
        fake.hotspot_on_over_the_cable();
        look(fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        (e, shared)
    }

    /// The same on a computer where every move fails.
    fn refused_every_time(fake: &Fake) -> (Engine<Fake>, Arc<Shared>) {
        for _ in 0..20 {
            fake.queue_start(Step::nothing_happens(status(1)));
        }
        seen_on(fake)
    }

    const FAILED_MOVE: [&str; 6] = [
        "save:intended",
        "stop",
        "start:tunnel",
        "save:restoring",
        "start:prior",
        "clear",
    ];

    #[test]
    fn a_hotspot_turned_on_in_windows_goes_to_the_vpn_by_itself() {
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = seen_on(&fake);
            let seen = fake.now();
            assert!(
                fake.signal(),
                "from here on a Kill Switch holds its devices"
            );
            assert!(fake.calls().is_empty() || fake.calls() == ["load"]);
            assert!(!run_for(&fake, &mut e, 2));
            assert_eq!(view(&shared), (Phase::On, None));
            assert_eq!(
                fake.calls()[1..],
                ["save:intended", "stop", "start:tunnel", "save:applied"]
            );
            assert!(fake.now() - seen <= secs(3), "within seconds");
            assert!(wrote(&fake, " ev=windows on=1 share=1"));
            assert!(notices(&fake).is_empty(), "nobody has to be told");
        }
    }

    #[test]
    fn a_hotspot_that_was_on_before_the_vpn_goes_to_it_too() {
        // No adapter changes, so no event comes: the connection itself is the reason to look.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.set_vpn(vpn(VpnStatus::Disconnected));
        let (mut e, shared) = online(&fake);
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.0.borrow().glances, 0, "without the VPN nobody looks");
        wake(&fake, &mut e, vpn(VpnStatus::Connecting));
        assert!(!run_for(&fake, &mut e, 5));
        assert_eq!(view(&shared), (Phase::Waiting, None));
        assert_eq!(
            fake.calls(),
            ["load"],
            "nothing is touched before it is there"
        );
        // Windows lists the new connection a little later.
        fake.tunnel_profile_in(secs(3));
        wake(&fake, &mut e, connected());
        assert!(!run_for(&fake, &mut e, 2));
        assert_eq!(fake.calls(), ["load"]);
        assert!(!run_for(&fake, &mut e, 2));
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(notices(&fake).is_empty());
        // The user turns it off, and nobody turns it on again.
        fake.turn_hotspot_off_outside();
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(fake.hotspot(), TsWord::Off);
        // Once more on: once more to the VPN.
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        assert!(!run_for(&fake, &mut e, 3));
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn with_the_setting_off_a_hotspot_is_left_alone() {
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = online(&fake);
        switch(&mut e, false);
        assert!(run_for(&fake, &mut e, 10));
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        assert!(run_for(&fake, &mut e, 600));
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(!fake.signal(), "nobody holds its devices back");
        assert_eq!(fake.calls(), ["load"]);
        assert!(wrote(&fake, " ev=windows on=1 share=0"));
        assert!(notices(&fake).is_empty());

        // Switched on, it goes to the VPN without a new look of the user at Windows.
        switch(&mut e, true);
        assert!(!run_for(&fake, &mut e, 3));
        assert_eq!(view(&shared), (Phase::On, None));
        // And off again: the ordinary internet, without a Kill Switch in the way.
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        back_on_its_cable(&fake);
        assert!(!fake.signal());
    }

    #[test]
    fn the_setting_ends_every_wait() {
        type Before = fn(&Fake) -> (Engine<Fake>, Arc<Shared>);
        let befores: [(&str, Before); 4] = [
            ("just seen", seen_on),
            ("between two tries", |f| {
                let (mut e, shared) = refused_every_time(f);
                run_for(f, &mut e, 4);
                assert!(waits_after(f, &shared, Reason::Refused));
                (e, shared)
            }),
            ("given up", |f| {
                let (mut e, shared) = refused_every_time(f);
                run_for(f, &mut e, 60);
                assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Refused)));
                (e, shared)
            }),
            ("hindered", |f| {
                f.0.borrow_mut().live.overlap = true;
                let (mut e, shared) = seen_on(f);
                run_for(f, &mut e, 10);
                (e, shared)
            }),
        ];
        for (what, before) in befores {
            let fake = Fake::new();
            fake.kill_switch_on();
            let (mut e, shared) = before(&fake);
            assert!(fake.signal(), "{what}");
            let calls = fake.calls();
            let told = notices(&fake).len();
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Off, None), "{what}");
            // Its devices are not held back any more, so a plate that says so goes.
            assert_eq!(notices(&fake).len(), 2 * told, "{what}");
            assert!(!fake.signal(), "{what}");
            assert_eq!(fake.calls(), calls, "{what}: Windows is not touched");
            assert!(run_for(&fake, &mut e, 60), "{what}");
            assert_eq!(view(&shared), (Phase::Off, None), "{what}");
            assert_eq!(fake.hotspot(), TsWord::On, "{what}");
        }
    }

    #[test]
    fn a_quick_change_of_the_setting_and_back_is_no_failure() {
        let (fake, mut e, shared) = protected_sharing();
        for _ in 0..3 {
            switch(&mut e, false);
            switch(&mut e, true);
            assert!(!run_for(&fake, &mut e, 4));
            assert_eq!(view(&shared), (Phase::On, None), "{:?}", fake.lines());
        }
        assert!(notices(&fake).is_empty());
        assert!(!wrote(&fake, "word=late") && !wrote(&fake, "word=failed"));

        // Two changes before the worker reads the first one are none.
        let calls = fake.calls().len();
        e.shared.wanted.store(true, Ordering::SeqCst);
        e.handle(Msg::Setting);
        e.handle(Msg::Setting);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.calls().len(), calls);
    }

    #[test]
    fn a_move_that_fails_is_tried_three_times() {
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = refused_every_time(&fake);
            let mut tries = Vec::new();
            for second in 0..120 {
                let before = fake.count("start:tunnel");
                run_for(&fake, &mut e, 1);
                if fake.count("start:tunnel") > before {
                    tries.push(second);
                }
                let left = fake.count("start:tunnel") < 3;
                assert_eq!(notices(&fake).is_empty(), left, "told with the last one");
            }
            assert_eq!(tries.len(), 3, "{tries:?}");
            assert!((9..=11).contains(&(tries[1] - tries[0])), "{tries:?}");
            assert!((9..=11).contains(&(tries[2] - tries[1])), "{tries:?}");
            assert_eq!(fake.calls()[1..], FAILED_MOVE.repeat(3));
            assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Refused)));
            back_on_its_cable(&fake);
            // What the devices are left with depends on the Kill Switch alone.
            assert!(fake.signal());
            let (notice, held) = if block {
                ("notice:blocked", 1)
            } else {
                ("notice:direct", 0)
            };
            assert_eq!(notices(&fake), [notice]);
            let standing = format!(" ev=standing why=refused held={held}");
            assert!(wrote(&fake, &standing), "{:?}", fake.lines());
            assert_eq!(event_lines(&fake, "standing").len(), 1);
        }
    }

    #[test]
    fn what_begins_anew_has_its_tries_again() {
        type Anew = fn(&Fake, &mut Engine<Fake>);
        let anews: [(&str, Anew, usize); 3] = [
            // As the plate says: off and on in Windows.
            (
                "the hotspot",
                |f, e| {
                    f.turn_hotspot_off_outside();
                    run_for(f, e, 5);
                    assert_eq!(notices(f), ["notice:direct", "notice:gone"]);
                    f.hotspot_on_over_the_cable();
                    look(f, e);
                },
                3,
            ),
            (
                "the setting",
                |_, e| {
                    switch(e, false);
                    switch(e, true);
                },
                3,
            ),
            // One more: a server that Windows cannot share would blink three times at every switch.
            (
                "the connection",
                |f, e| {
                    wake(f, e, vpn(VpnStatus::Reconnecting));
                    run_for(f, e, 3);
                    assert_eq!(e.reason, None, "the old reason is gone");
                    wake(f, e, connected());
                },
                1,
            ),
        ];
        for (what, anew, tries) in anews {
            let fake = Fake::new();
            let (mut e, shared) = refused_every_time(&fake);
            run_for(&fake, &mut e, 60);
            assert_eq!(fake.count("start:tunnel"), 3, "{what}");
            anew(&fake, &mut e);
            if tries == 3 {
                assert_eq!(view(&shared).1, None, "{what}: the old reason is gone");
            }
            run_for(&fake, &mut e, 120);
            assert_eq!(fake.count("start:tunnel"), 3 + tries, "{what}");
            assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Refused)));

            // Or it works now.
            let fake = Fake::new();
            let (mut e, shared) = refused_every_time(&fake);
            run_for(&fake, &mut e, 60);
            fake.0.borrow_mut().starts.clear();
            anew(&fake, &mut e);
            run_for(&fake, &mut e, 5);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            let last = notices(&fake).pop();
            assert_eq!(last.as_deref(), Some("notice:gone"), "{what}");
        }
    }

    #[test]
    fn the_end_of_a_sharing_that_lasted_begins_the_count_anew() {
        // Its counters say every few minutes that the devices are over the cable.
        let fake = Fake::new();
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 3);
        for round in 1..6 {
            assert_eq!(view(&shared), (Phase::On, None), "{round}");
            run_for(&fake, &mut e, 70);
            e.finish(Some(Cause::of(Reason::Cable)));
            assert!(waits_after(&fake, &shared, Reason::Cable), "{round}");
            run_for(&fake, &mut e, 12);
        }
        assert!(notices(&fake).is_empty());

        // One that ends right after it came up adds to it.
        for round in 1..=2 {
            assert_eq!(view(&shared), (Phase::On, None), "{round}");
            run_for(&fake, &mut e, 20);
            e.finish(Some(Cause::of(Reason::Cable)));
            run_for(&fake, &mut e, 12);
        }
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Cable)));
        assert_eq!(notices(&fake), ["notice:direct"]);
    }

    #[test]
    fn what_would_end_the_same_way_again_is_tried_once() {
        type Trouble = fn(&Fake);
        let troubles: [(Trouble, Reason); 2] = [
            (
                |f| f.0.borrow_mut().live.hs_in_range = Some(false),
                Reason::SubnetChanged,
            ),
            (
                |f| f.0.borrow_mut().fail_save.push(Stage::Applied),
                Reason::Record,
            ),
        ];
        for (trouble, reason) in troubles {
            let fake = Fake::new();
            fake.kill_switch_on();
            trouble(&fake);
            let (mut e, shared) = seen_on(&fake);
            run_for(&fake, &mut e, 120);
            assert_eq!(view(&shared), (Phase::Waiting, Some(reason)));
            assert_eq!(fake.count("start:tunnel"), 1, "{reason:?}");
            assert_eq!(notices(&fake), ["notice:blocked"], "{reason:?}");
            back_on_its_cable(&fake);
        }
    }

    #[test]
    fn what_may_pass_is_waited_for_and_told_only_when_it_lasts() {
        type Set = fn(&Fake, bool);
        let hindrances: [(Set, Reason, u64); 3] = [
            // Another sharing of Windows (D-25).
            (
                |f, on| f.set_live(TsWord::On, Some(false), Some(!on)),
                Reason::Foreign,
                5,
            ),
            // The network of the computer uses the addresses of the hotspot (D-26).
            (
                |f, on| f.0.borrow_mut().live.overlap = on,
                Reason::SubnetOverlap,
                5,
            ),
            // Windows does not list the connection of the tunnel yet.
            (
                |f, on| f.tunnel_profile_in(secs(if on { 3600 } else { 0 })),
                Reason::NoProfile,
                20,
            ),
        ];
        for (set, reason, limit) in hindrances {
            // It passes in time: nobody notices.
            let fake = Fake::new();
            let (mut e, shared) = seen_on(&fake);
            set(&fake, true);
            run_for(&fake, &mut e, limit);
            assert_eq!(view(&shared), (Phase::Waiting, None), "{reason:?}");
            set(&fake, false);
            run_for(&fake, &mut e, 2);
            assert_eq!(view(&shared), (Phase::On, None), "{reason:?}");
            assert!(notices(&fake).is_empty(), "{reason:?}");

            // It stays: told once, and Windows is not touched for it.
            let fake = Fake::new();
            let (mut e, shared) = seen_on(&fake);
            set(&fake, true);
            run_for(&fake, &mut e, limit + 3);
            assert_eq!(view(&shared), (Phase::Waiting, Some(reason)));
            run_for(&fake, &mut e, 600);
            assert_eq!(fake.calls(), ["load"], "{reason:?}");
            // What turning the hotspot off and on would not help has a plate of its own.
            let told = match reason {
                Reason::NoProfile => "notice:direct",
                _ => "notice:hindered",
            };
            assert_eq!(notices(&fake), [told], "{reason:?}");
            assert_eq!(event_lines(&fake, "standing").len(), 1, "{reason:?}");
            // It passes after all, however late.
            set(&fake, false);
            run_for(&fake, &mut e, 3);
            assert_eq!(view(&shared), (Phase::On, None), "{reason:?}");
            assert_eq!(notices(&fake), [told, "notice:gone"]);
        }
    }

    #[test]
    fn a_computer_that_cannot_share_is_told_once() {
        for refused in [Support::Unsupported, Support::Policy, Support::NoAdapter] {
            let fake = Fake::new();
            fake.kill_switch_on();
            fake.0.borrow_mut().capability = refused;
            let (mut e, shared) = seen_on(&fake);
            run_for(&fake, &mut e, 3);
            assert_eq!(view(&shared), (Phase::Off, None));
            assert_eq!(shared.peek().support, refused);
            assert!(!fake.signal(), "its devices are not held back");
            assert_eq!(fake.calls(), ["load"], "nothing was touched");
            assert_eq!(notices(&fake), ["notice:unable"]);
            let standing = format!(" ev=standing why={} held=0", refused.word());
            assert!(wrote(&fake, &standing), "{:?}", fake.lines());

            // Windows is not asked again, whatever is switched, and its word stands.
            let asked = fake.0.borrow().capability_asked;
            fake.turn_hotspot_off_outside();
            look(&fake, &mut e);
            fake.hotspot_on_over_the_cable();
            look(&fake, &mut e);
            switch(&mut e, false);
            switch(&mut e, true);
            reconnect(&fake, &mut e);
            assert!(run_for(&fake, &mut e, 60));
            assert_eq!(view(&shared), (Phase::Off, None));
            assert_eq!(shared.peek().support, refused);
            assert_eq!(fake.0.borrow().capability_asked, asked);
            let told = notices(&fake);
            assert_eq!(told.iter().filter(|w| *w == "notice:unable").count(), 1);
        }

        // No answer refuses nothing.
        let fake = Fake::new();
        fake.0.borrow_mut().capability = Support::Unknown;
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_hotspot_its_user_turns_off_again_is_not_turned_on() {
        // Before the move, during the wait for the core, and on its way off at that moment.
        let fake = Fake::new();
        let (mut e, shared) = seen_on(&fake);
        fake.turn_hotspot_off_outside();
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.calls(), ["load"]);
        assert!(wrote(&fake, " ev=windows on=0 share=1"));

        for takes in [Duration::ZERO, secs(3)] {
            let fake = Fake::new();
            fake.kill_switch_on();
            fake.core_answers(secs(3), ARMED);
            let (mut e, shared) = seen_on(&fake);
            fake.advance(MOVE_DELAY);
            let user = fake.clone();
            let mut left = 1;
            fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
                if left > 0 {
                    left -= 1;
                    let nothing = Fwd {
                        tunnel: Some(false),
                        uplink: Some(false),
                        hotspot: None,
                    };
                    world.live.ts = TsWord::Trans;
                    let at = world.elapsed + takes;
                    world.due.push((at, Some(TsWord::Off), Some(nothing)));
                }
            }));
            e.on_timer();
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
            assert_eq!(user.count("stop") + user.count("start:tunnel"), 0);
            assert_eq!(user.stored_stage(), None);
            assert!(!user.signal());
            assert!(run_for(&user, &mut e, 60));
            assert_eq!(user.hotspot(), TsWord::Off);
            assert!(notices(&user).is_empty());
        }
    }

    #[test]
    fn a_hotspot_that_shares_the_tunnel_already_is_taken_over_as_it_is() {
        // Its user chose the connection of the VPN in Windows, or another program did.
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = online(&fake);
            assert!(run_for(&fake, &mut e, 10));
            fake.set_live(TsWord::On, Some(true), Some(false));
            look(&fake, &mut e);
            assert!(!run_for(&fake, &mut e, 3));
            assert_eq!(view(&shared), (Phase::On, None));
            assert_eq!(
                fake.calls(),
                ["load", "save:intended", "save:applied"],
                "no blink"
            );
            assert_eq!(fake.0.borrow().capability_asked, 0);
            assert!(shared.tunnel().shared, "a stop of the core waits for it");
            // Its end gives the devices the ordinary connection.
            fake.set_vpn(vpn(VpnStatus::Disconnected));
            e.handle(Msg::Wake);
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::VpnEnded)));
            back_on_its_cable(&fake);
        }

        // Without a connection to give back later it is left as it is.
        let fake = Fake::new();
        let (mut e, shared) = online(&fake);
        fake.set_live(TsWord::On, Some(true), Some(false));
        fake.0.borrow_mut().live.ids.uplink_guid = None;
        look(&fake, &mut e);
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        assert_eq!(fake.calls(), ["load"]);

        // Its core is told to go in that moment.
        let fake = Fake::new();
        fake.kill_switch_on();
        fake.core_answers(secs(3), ARMED);
        let (mut e, shared) = online(&fake);
        fake.set_live(TsWord::On, Some(true), Some(false));
        look(&fake, &mut e);
        fake.advance(MOVE_DELAY);
        let window = Arc::clone(&shared);
        let goes = Arc::new(Mutex::new(None));
        let out = Arc::clone(&goes);
        in_the_wait(&fake, move |_| {
            *out.lock().expect("goes") = Some(CoreGoes::begin(Some(&window)));
        });
        e.on_timer();
        assert!(waits_after(&fake, &shared, Reason::Vpn));
        assert!(!shared.tunnel().shared, "the stop has nothing to wait for");
    }

    #[test]
    fn a_vpn_that_stays_away_gives_the_ordinary_internet_back() {
        // Without a Kill Switch this computer is online too (D-19).
        let away = [
            vpn(VpnStatus::Reconnecting),
            vpn(VpnStatus::Recovering),
            switching(VpnStatus::Connecting),
        ];
        for facts in away {
            let (fake, mut e, shared) = parked();
            fake.set_vpn(facts);
            ticks(&fake, &mut e, 29);
            assert_eq!(view(&shared), (Phase::Parked, None), "{facts:?}");
            ticks(&fake, &mut e, 1);
            assert_eq!(view(&shared), (Phase::Waiting, None), "{facts:?}");
            assert_eq!(ended(&fake).as_deref(), Some("away"));
            back_on_its_cable(&fake);
            let calls = fake.calls().len();
            run_for(&fake, &mut e, 600);
            assert_eq!(fake.calls().len(), calls, "{facts:?}: it stays there");
            // The VPN is back, and so is its hotspot.
            the_vpn_is_back(&fake);
            e.handle(Msg::Wake);
            run_for(&fake, &mut e, 2);
            assert_eq!(view(&shared), (Phase::On, None), "{facts:?}");
            assert!(notices(&fake).is_empty(), "{facts:?}");
        }

        // With one the devices wait like the computer itself.
        let (fake, mut e, shared) = parked_behind_a_guard();
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        run_for(&fake, &mut e, 3600);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.count("start:prior"), 0);
    }

    #[test]
    fn a_hotspot_that_waits_ends_with_its_vpn() {
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = refused_every_time(&fake);
            run_for(&fake, &mut e, 60);
            assert_eq!(notices(&fake).len(), 1);
            let calls = fake.calls().len();
            // Away for a while: it waits. The plate was about a VPN that is connected.
            wake(&fake, &mut e, vpn(VpnStatus::Reconnecting));
            assert_eq!(view(&shared), (Phase::Waiting, None));
            assert_eq!(notices(&fake).len(), 2);
            assert_eq!(notices(&fake)[1], "notice:gone");
            assert!(!run_for(&fake, &mut e, 60));
            assert!(fake.signal());
            // Disconnected: it is its user's alone.
            wake(&fake, &mut e, vpn(VpnStatus::Disconnected));
            assert_eq!(view(&shared), (Phase::Off, None));
            assert!(!fake.signal());
            assert!(run_for(&fake, &mut e, 60));
            assert_eq!(fake.calls().len(), calls);
            assert_eq!(watches(&fake).last().map(String::as_str), Some("watch:off"));
            back_on_its_cable(&fake);
        }
    }

    #[test]
    fn a_wait_behind_a_hold_goes_on() {
        // The core of the hold arms itself from the set signal, and the devices stay behind it.
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = seen_on(&fake);
        fake.set_vpn(VpnFacts {
            held: true,
            ..vpn(VpnStatus::Reconnecting)
        });
        for _ in 0..5 {
            fake.new_core(true);
            run_for(&fake, &mut e, 30);
            assert_eq!(view(&shared), (Phase::Waiting, None));
            assert_eq!(fake.0.borrow().core.facts().word, GuardWord::Armed);
        }
        assert_eq!(fake.calls(), ["load"]);
        fake.set_vpn(connected());
        run_for(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_way_past_the_vpn_while_the_hotspot_waits_has_its_line() {
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, _shared) = refused_every_time(&fake);
        run_for(&fake, &mut e, 60);
        let before = event_lines(&fake, "open").len();
        run_for(&fake, &mut e, 60);
        assert_eq!(event_lines(&fake, "open").len(), before, "it is guarded");
        // A server switch takes the guard along with its core.
        fake.set_vpn(switching(VpnStatus::Disconnected));
        fake.core_ends();
        run_for(&fake, &mut e, 5);
        assert_eq!(event_lines(&fake, "open").len(), before + 1);
        assert!(wrote(&fake, " guard=nocore "), "{:?}", fake.lines());
        fake.new_core(true);
        fake.set_vpn(switching(VpnStatus::Connecting));
        run_for(&fake, &mut e, 5);
        assert_eq!(event_lines(&fake, "open").len(), before + 2);
        assert!(fake
            .lines()
            .last()
            .is_some_and(|l| l.contains(" ev=open on=0 ")));
    }

    // ---- when Windows is asked ----

    #[test]
    fn a_look_asks_windows_only_with_a_reason() {
        let fake = Fake::new();
        let (mut e, _shared) = online(&fake);
        assert!(run_for(&fake, &mut e, 60));
        // The looks after a connect, for a hotspot that goes on together with it.
        assert_eq!(fake.0.borrow().glances, usize::from(LOOK_TRIES_WITHOUT));
        assert_eq!(traced(&fake, "live"), 0, "no hotspot, no question");
        // Every change of an adapter is a look or two at the adapters, no more.
        look(&fake, &mut e);
        assert_eq!(fake.0.borrow().glances, usize::from(LOOK_TRIES_WITHOUT) + 1);
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(fake.0.borrow().glances, 2 * usize::from(LOOK_TRIES_WITHOUT));
        assert_eq!(traced(&fake, "live"), 0);
        assert_eq!(fake.0.borrow().capability_asked, 0);
        assert!(fake.lines().is_empty(), "{:?}", fake.lines());
    }

    #[test]
    fn a_flag_that_comes_behind_the_last_event_is_seen() {
        for late in 1..u64::from(LOOK_TRIES_WITHOUT) {
            let fake = Fake::new();
            let (mut e, shared) = online(&fake);
            assert!(run_for(&fake, &mut e, 10));
            fake.hotspot_on_over_the_cable();
            fake.0.borrow_mut().flag_late = true;
            look(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Off, None));
            run_for(&fake, &mut e, late - 1);
            fake.0.borrow_mut().flag_late = false;
            run_for(&fake, &mut e, 3);
            assert_eq!(view(&shared), (Phase::On, None), "{late}");
        }
    }

    #[test]
    fn a_hotspot_that_cannot_be_read_is_asked_ten_times_and_written_once() {
        for ts in [TsWord::Unk, TsWord::Err, TsWord::Na, TsWord::Trans] {
            let fake = Fake::new();
            let (mut e, shared) = online(&fake);
            assert!(run_for(&fake, &mut e, 10));
            fake.hotspot_on_over_the_cable();
            fake.set_live(ts, Some(false), Some(true));
            fake.0.borrow_mut().glance = Some(Glance {
                hotspot_forwards: true,
                ..plain_glance()
            });
            look(&fake, &mut e);
            assert!(run_for(&fake, &mut e, 60), "{ts:?}: not for ever");
            assert_eq!(traced(&fake, "live"), usize::from(LOOK_TRIES), "{ts:?}");
            assert_eq!(fake.lines().len(), 1, "{ts:?}: {:?}", fake.lines());
            assert!(wrote(&fake, " ev=windows on=unk share=1"));
            // The next change asks again, and the log is not filled with it.
            look(&fake, &mut e);
            assert!(run_for(&fake, &mut e, 60));
            assert_eq!(traced(&fake, "live"), 2 * usize::from(LOOK_TRIES));
            assert_eq!(fake.lines().len(), 1);
            // It can be read again.
            fake.hotspot_on_over_the_cable();
            look(&fake, &mut e);
            run_for(&fake, &mut e, 3);
            assert_eq!(view(&shared), (Phase::On, None), "{ts:?}");
        }
    }

    #[test]
    fn an_adapter_list_that_cannot_be_read_is_asked_again() {
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        fake.0.borrow_mut().glance = None;
        let (mut e, shared) = online(&fake);
        run_for(&fake, &mut e, 3);
        assert_eq!(traced(&fake, "live"), 0);
        fake.0.borrow_mut().glance = Some(plain_glance());
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::On, None));
    }

    #[test]
    fn a_look_that_is_asked_during_a_sharing_waits_for_its_end() {
        let (fake, mut e, shared) = started();
        let glances = fake.0.borrow().glances;
        shared.ask_look();
        for _ in 0..5 {
            e.handle(Msg::Look);
        }
        ticks(&fake, &mut e, 60);
        assert_eq!(fake.0.borrow().glances, glances);
        assert!(shared.look_asked.load(Ordering::SeqCst), "one is enough");
        // Its user turns it off and on again faster than a second look comes.
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        fake.hotspot_on_over_the_cable();
        run_for(&fake, &mut e, 3);
        assert!(!shared.look_asked.load(Ordering::SeqCst));
        assert_eq!(view(&shared), (Phase::On, None));
    }

    // ---- the plates ----

    #[test]
    fn a_hotspot_left_off_is_told_unless_the_app_closes() {
        for exits in [false, true] {
            // The adapter of its connection is gone, so there is nothing to turn it on with.
            let (fake, mut e, shared) = started();
            fake.prior_adapter_gone();
            let told = if exits {
                closes(&mut e);
                vec![]
            } else {
                switch(&mut e, false);
                vec!["notice:off"]
            };
            assert_eq!(view(&shared), (Phase::Off, Some(Reason::PriorGone)));
            assert_eq!(fake.hotspot(), TsWord::Off);
            assert_eq!(notices(&fake), told);
            assert!(wrote(&fake, " ev=end why=prior_gone"), "{:?}", fake.lines());
            if exits {
                continue;
            }
            // Its user turns it on: the plate goes with the reason.
            switch(&mut e, true);
            fake.online();
            fake.hotspot_on_over_the_cable();
            look(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Waiting, None));
            assert_eq!(notices(&fake), ["notice:off", "notice:gone"]);
        }
    }

    #[test]
    fn a_hotspot_that_does_not_come_on_again_is_left_off_after_four_tries() {
        let fake = Fake::new();
        for _ in 0..20 {
            fake.queue_start(Step::nothing_happens(status(1)));
            fake.queue_prior(Step::nothing_happens(status(1)));
        }
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(notices(&fake).is_empty());
        let began = fake.0.borrow().elapsed;
        assert!(run_for(&fake, &mut e, 600), "it comes to an end");
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.count("start:prior"), 1 + STUCK_TRIES as usize);
        assert_eq!(notices(&fake), ["notice:off"]);
        assert_eq!(fake.stored_stage(), None);
        assert!(!fake.signal());
        let took = fake
            .0
            .borrow()
            .trace
            .iter()
            .rfind(|(_, what)| what == "notice:off")
            .map(|(at, _)| *at)
            .expect("told");
        assert!(took - began < secs(240), "{:?}", took - began);
    }

    #[test]
    fn a_plate_is_shown_only_beside_a_connected_vpn() {
        // The third try fails while the VPN goes away: its own plate is not covered.
        let fake = Fake::new();
        let (mut e, shared) = refused_every_time(&fake);
        run_for(&fake, &mut e, 15);
        assert_eq!(fake.count("start:tunnel"), 2);
        in_the_call(&fake, "start:prior", |world| {
            world.vpn = vpn(VpnStatus::Reconnecting);
        });
        run_for(&fake, &mut e, 15);
        assert_eq!(fake.count("start:tunnel"), 3);
        assert_eq!(view(&shared).0, Phase::Waiting);
        assert!(notices(&fake).is_empty(), "{:?}", notices(&fake));
    }

    // ---- no network, another network, and an `off` in the middle ----

    /// The core is stopped because this computer lost its network: the cable has no carrier any more.
    fn an_outage(fake: &Fake, e: &mut Engine<Fake>, shared: &Arc<Shared>) {
        fake.offline();
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        stop_the_core(fake, e, shared);
        assert_eq!(view(shared), (Phase::Parked, None));
    }

    /// The user disconnects while the router is off: the hotspot is off, and nothing can turn it on.
    fn disconnected_without_a_network(block: bool) -> (Fake, Engine<Fake>, Arc<Shared>) {
        let (fake, mut e, shared) = if block {
            protected_sharing()
        } else {
            started()
        };
        an_outage(&fake, &mut e, &shared);
        fake.set_live(TsWord::Na, None, None);
        wake(&fake, &mut e, user_disconnect(VpnStatus::Disconnected));
        assert_eq!(view(&shared).0, Phase::Stuck);
        ticks(&fake, &mut e, 1);
        assert!(!fake.signal(), "no Kill Switch holds an ordinary hotspot");
        (fake, e, shared)
    }

    /// The router is on again: the hotspot can be read, and it is off.
    fn the_router_is_back(fake: &Fake) {
        fake.online();
        fake.set_live(TsWord::Off, Some(false), Some(false));
    }

    #[test]
    fn a_long_outage_does_not_leave_the_hotspot_off() {
        for (minutes, block) in [(2, false), (15, true), (300, false), (300, true)] {
            let (fake, mut e, shared) = if block {
                protected_sharing()
            } else {
                started()
            };
            an_outage(&fake, &mut e, &shared);
            run_for(&fake, &mut e, 60 * minutes);
            assert_eq!(view(&shared), (Phase::Parked, None), "{minutes} {block}");
            assert_eq!(traced(&fake, "start:prior?"), 0, "nothing to start it over");
            fake.online();
            fake.new_core(block);
            fake.set_vpn(connected());
            run_for(&fake, &mut e, 10);
            assert_eq!(view(&shared), (Phase::On, None), "{minutes} {block}");
            assert_eq!(fake.count("start:tunnel"), 2, "one start is enough");
            assert_eq!(fake.count("start:prior"), 0);
        }
    }

    #[test]
    fn the_wait_without_a_kill_switch_begins_when_the_computer_is_online() {
        let (fake, mut e, shared) = started();
        an_outage(&fake, &mut e, &shared);
        run_for(&fake, &mut e, 300);
        fake.online();
        run_for(&fake, &mut e, AWAY_LIMIT.as_secs() - 1);
        assert_eq!(view(&shared), (Phase::Parked, None));
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_hotspot_that_waits_for_a_network_comes_on_with_it() {
        for block in [false, true] {
            let (fake, mut e, shared) = disconnected_without_a_network(block);
            let lines = fake.lines().len();
            let asked = traced(&fake, "start:prior?");
            run_for(&fake, &mut e, 15 * 60);
            assert_eq!(view(&shared).0, Phase::Stuck);
            assert_eq!(
                traced(&fake, "start:prior?"),
                asked,
                "Windows is left alone"
            );
            assert_eq!(fake.lines().len(), lines, "{:?}", fake.lines());
            the_router_is_back(&fake);
            run_for(&fake, &mut e, 2);
            assert_eq!(view(&shared).0, Phase::Off);
            back_on_its_cable(&fake);
            assert!(run_for(&fake, &mut e, 60));
            assert_eq!(fake.count("start:prior"), 1);
        }
    }

    #[test]
    fn a_hotspot_that_waited_too_long_for_a_network_stays_off_and_that_is_told() {
        let (fake, mut e, shared) = disconnected_without_a_network(false);
        run_for(&fake, &mut e, STUCK_LIMIT.as_secs() + 60);
        assert_eq!(view(&shared).0, Phase::Stuck);
        the_router_is_back(&fake);
        assert!(run_for(&fake, &mut e, 600));
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.count("start:prior"), 0, "not hours later");
        assert_eq!(fake.stored_stage(), None);
        assert!(notices(&fake).is_empty(), "no VPN to say it beside");

        // The settings go on saying it, and the desktop says it once beside the next connection.
        fake.new_core(false);
        wake(&fake, &mut e, connected());
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert!(notices(&fake).is_empty(), "first it is looked for");
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(notices(&fake), ["notice:off"]);
        look(&fake, &mut e);
        run_for(&fake, &mut e, 10);
        reconnect(&fake, &mut e);
        run_for(&fake, &mut e, 10);
        let told = notices(&fake);
        assert_eq!(told.iter().filter(|w| *w == "notice:off").count(), 1);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));

        // Until its user turns it on.
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
    }

    #[test]
    fn a_hotspot_left_off_and_found_on_beside_the_vpn_has_no_plate() {
        let (fake, mut e, shared) = disconnected_without_a_network(false);
        run_for(&fake, &mut e, STUCK_LIMIT.as_secs() + 60);
        the_router_is_back(&fake);
        assert!(run_for(&fake, &mut e, 60));
        fake.hotspot_on_over_the_cable();
        fake.new_core(false);
        wake(&fake, &mut e, connected());
        run_for(&fake, &mut e, 10);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(notices(&fake).is_empty(), "{:?}", notices(&fake));
    }

    #[test]
    fn the_settings_learn_of_a_hotspot_turned_on_without_the_vpn() {
        // Nobody watches it then; the settings ask while they are open.
        let (fake, mut e, shared) = disconnected_without_a_network(false);
        run_for(&fake, &mut e, STUCK_LIMIT.as_secs() + 60);
        the_router_is_back(&fake);
        assert!(run_for(&fake, &mut e, 60));
        e.handle(Msg::Glance);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        fake.hotspot_on_over_the_cable();
        let calls = fake.calls();
        e.handle(Msg::Glance);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(!fake.signal());
        assert!(run_for(&fake, &mut e, 60), "it is its user's alone");
        assert_eq!(fake.calls(), calls);
    }

    #[test]
    fn a_refusal_for_want_of_internet_does_not_count() {
        // The router is there and the internet is not: Windows answers 8.
        let (fake, mut e, shared) = started();
        for _ in 0..200 {
            fake.queue_prior(Step::nothing_happens(status(8)));
        }
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Stuck);
        run_for(&fake, &mut e, 15 * 60);
        assert_eq!(view(&shared).0, Phase::Stuck, "it is not given up");
        let tries = fake.count("start:prior");
        assert!((15..=20).contains(&tries), "about once a minute: {tries}");
        // The internet is back.
        fake.0.borrow_mut().priors.clear();
        run_for(&fake, &mut e, STUCK_OFFLINE.as_secs() + 2);
        assert_eq!(view(&shared).0, Phase::Off);
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_vpn_that_connects_brings_the_next_try_at_once() {
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 3);
        for _ in 0..200 {
            fake.queue_prior(Step::nothing_happens(status(8)));
        }
        fake.set_vpn(user_disconnect(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        wake(&fake, &mut e, user_disconnect(VpnStatus::Disconnected));
        run_for(&fake, &mut e, 300);
        assert_eq!(view(&shared).0, Phase::Stuck);
        assert!(!fake.signal());
        fake.0.borrow_mut().priors.clear();
        let before = fake.count("start:prior");
        // The start stands behind the guard of the new core.
        in_the_call(&fake, "start:prior", |world| {
            assert_eq!(world.core.facts().word, GuardWord::Armed);
        });
        fake.new_core(true);
        wake(&fake, &mut e, connected());
        assert!(fake.signal(), "the guard is asked for before the start");
        assert_eq!(fake.count("start:prior"), before);
        run_for(&fake, &mut e, 5);
        assert_eq!(fake.count("start:prior"), before + 1);
        assert_eq!(view(&shared), (Phase::On, None), "and it shares the VPN");
        assert!(!wrote(&fake, " ev=open on=1"), "{:?}", fake.lines());
    }

    #[test]
    fn a_hotspot_turned_on_by_hand_while_the_app_still_tries_is_behind_a_guard() {
        let (fake, mut e, shared) = protected_sharing();
        for _ in 0..20 {
            fake.queue_prior(Step::nothing_happens(status(1)));
        }
        fake.set_vpn(user_disconnect(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        wake(&fake, &mut e, user_disconnect(VpnStatus::Disconnected));
        run_for(&fake, &mut e, 10);
        assert_eq!(view(&shared).0, Phase::Stuck);
        assert!(!fake.signal());
        fake.new_core(true);
        wake(&fake, &mut e, connected());
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared).0, Phase::Stuck);
        fake.hotspot_on_over_the_cable();
        ticks(&fake, &mut e, 1);
        assert!(fake.signal());
        assert_eq!(fake.0.borrow().core.facts().word, GuardWord::Armed);
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(!wrote(&fake, " ev=open on=1"), "{:?}", fake.lines());
    }

    #[test]
    fn a_hotspot_is_given_back_over_the_connection_of_now() {
        // A laptop leaves its cable, or its dock, during the sharing.
        for docked in [false, true] {
            let (fake, mut e, shared) = started();
            fake.on_the_radio();
            if docked {
                fake.0.borrow_mut().prior_adapter = Some(false);
            }
            let began = fake.now();
            switch(&mut e, false);
            assert_eq!(view(&shared), (Phase::Off, None));
            assert_eq!(fake.hotspot(), TsWord::On);
            assert_eq!(fake.0.borrow().started_over, Some(RADIO));
            assert_eq!(fake.count("start:prior"), 1);
            assert_eq!(fake.stored_stage(), None);
            assert!(fake.now() - began < secs(2), "nothing was waited for");
        }

        // The other connection comes a little later.
        let (fake, mut e, shared) = started();
        fake.offline();
        let mut later = Some(());
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            if world.elapsed >= secs(6) && later.take().is_some() {
                world.live.ids.uplink_guid = Some(RADIO);
            }
        }));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.0.borrow().started_over, Some(RADIO));
    }

    /// Its user switches the hotspot off while the app's own start still runs: Windows ends the start
    /// first and answers it, then the hotspot goes off.
    fn switched_off_meanwhile(world: &mut World) {
        world
            .starts
            .push_front(Step::becomes(ok(300), TsWord::Trans));
        world
            .priors
            .push_front(Step::becomes(ok(300), TsWord::Trans));
        world.goes_off_in(secs(2));
    }

    fn stays_off(fake: &Fake, e: &mut Engine<Fake>, shared: &Shared) {
        let starts = fake.count("start:prior") + fake.count("start:tunnel");
        assert_eq!(view(shared), (Phase::Off, Some(Reason::StaysOff)));
        assert!(run_for(fake, e, 120), "nothing is left to do");
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(
            fake.count("start:prior") + fake.count("start:tunnel"),
            starts
        );
        assert_eq!(fake.stored_stage(), None);
        assert!(!fake.signal());
        // It may have been Windows all the same, so it is said, but only beside a connected VPN.
        let online = fake.0.borrow().vpn.status == VpnStatus::Connected;
        assert_eq!(
            notices(fake).len(),
            usize::from(online),
            "{:?}",
            notices(fake)
        );
        assert!(notices(fake).iter().all(|told| told == "notice:off"));
    }

    #[test]
    fn a_hotspot_switched_off_during_a_move_stays_off() {
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            in_the_call(&fake, "start:tunnel", switched_off_meanwhile);
            let (mut e, shared) = seen_on(&fake);
            run_for(&fake, &mut e, 2);
            assert_eq!(fake.count("start:tunnel"), 1);
            assert_eq!(fake.count("start:prior"), 0, "nothing is given back");
            stays_off(&fake, &mut e, &shared);
        }
    }

    #[test]
    fn a_computer_that_ends_every_start_keeps_the_ordinary_hotspot() {
        let fake = Fake::new();
        let (mut e, shared) = seen_on(&fake);
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            if what == "start:tunnel" {
                world
                    .starts
                    .push_front(Step::becomes(ok(300), TsWord::Trans));
                world.goes_off_in(secs(2));
            }
        }));
        // The first time it could be its user.
        run_for(&fake, &mut e, 2);
        stays_off(&fake, &mut e, &shared);

        // Its user turns it on again: now it is given back, and after three tries that is told.
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        run_for(&fake, &mut e, 2);
        assert_eq!(ended(&fake).as_deref(), Some("timeout"));
        assert_eq!(view(&shared), (Phase::Waiting, None));
        back_on_its_cable(&fake);
        run_for(&fake, &mut e, 300);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Timeout)));
        assert_eq!(fake.count("start:tunnel"), 1 + usize::from(MOVES));
        assert_eq!(
            notices(&fake),
            ["notice:off", "notice:gone", "notice:direct"]
        );
        back_on_its_cable(&fake);

        // Hours later the first one is its user's again.
        fake.turn_hotspot_off_outside();
        ticks(&fake, &mut e, 1);
        fake.advance(OFF_AGAIN);
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        run_for(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.hotspot(), TsWord::Off);
    }

    #[test]
    fn a_computer_that_ends_the_ordinary_start_too_is_tried_again_and_told() {
        let fake = Fake::new();
        let (mut e, shared) = seen_on(&fake);
        fake.0.borrow_mut().on_call = Some(Box::new(|world, what| {
            let step = Step::becomes(ok(300), TsWord::Trans);
            match what {
                "start:tunnel" => world.starts.push_front(step),
                "start:prior" => world.priors.push_front(step),
                _ => return,
            }
            world.goes_off_in(secs(2));
        }));
        run_for(&fake, &mut e, 2);
        stays_off(&fake, &mut e, &shared);
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        run_for(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Stuck, None), "not given up yet");
        assert!(run_for(&fake, &mut e, 600));
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(fake.count("start:prior"), 1 + STUCK_TRIES as usize);
        assert_eq!(notices(&fake), ["notice:off", "notice:gone", "notice:off"]);
    }

    #[test]
    fn a_sharing_in_between_makes_the_next_off_its_users_again() {
        let fake = Fake::new();
        in_the_call(&fake, "start:tunnel", switched_off_meanwhile);
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 2);
        stays_off(&fake, &mut e, &shared);
        fake.0.borrow_mut().on_call = None;
        fake.0.borrow_mut().priors.clear();
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        run_for(&fake, &mut e, 300);
        assert_eq!(view(&shared), (Phase::On, None));

        // At a server switch, minutes after the first one, its user switches it off while it comes back.
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        in_the_call(&fake, "start:tunnel", switched_off_meanwhile);
        the_vpn_is_back(&fake);
        run_for(&fake, &mut e, 5);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert!(run_for(&fake, &mut e, 120));
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(fake.count("start:prior"), 0);
    }

    #[test]
    fn a_connection_that_changes_during_the_start_is_no_switch_off() {
        // The laptop leaves its dock right after the start over the cable, with its Wi-Fi connected.
        let (fake, mut e, shared) = started();
        in_the_call(&fake, "start:prior", |world| {
            switched_off_meanwhile(world);
            world.live.ids.uplink_guid = Some(RADIO);
        });
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Stuck);
        fake.0.borrow_mut().on_call = None;
        run_for(&fake, &mut e, 6);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.0.borrow().started_over, Some(RADIO));
    }

    #[test]
    fn a_connection_that_is_replaced_within_seconds_is_not_gone() {
        // The dock is unplugged, and the Wi-Fi of the laptop connects some seconds later.
        let (fake, mut e, shared) = started();
        fake.prior_adapter_gone();
        let at = fake.0.borrow().elapsed + secs(4);
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            if world.elapsed >= at {
                world.live.ids.uplink_guid = Some(RADIO);
            }
        }));
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.0.borrow().started_over, Some(RADIO));
    }

    #[test]
    fn an_uplink_that_windows_does_not_list_leaves_the_recorded_connection() {
        // The adapter of another VPN, for example.
        let (fake, mut e, shared) = started();
        fake.0.borrow_mut().live.ids.uplink_guid = Some(RADIO);
        fake.0.borrow_mut().unlisted = Some(RADIO);
        let began = fake.now();
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.0.borrow().started_over, Some(CABLE));
        assert_eq!(fake.count("start:prior"), 1);
        assert!(fake.now() - began < secs(2), "nothing was waited for");
    }

    #[test]
    fn a_refusal_after_a_long_outage_is_tried_again_within_seconds() {
        let (fake, mut e, shared) = started();
        for _ in 0..200 {
            fake.queue_prior(Step::nothing_happens(status(8)));
        }
        switch(&mut e, false);
        run_for(&fake, &mut e, 300);
        assert_eq!(view(&shared).0, Phase::Stuck);
        fake.0.borrow_mut().priors.clear();
        fake.queue_prior(Step::nothing_happens(status(1)));
        let longest = STUCK_OFFLINE + STUCK_AGAIN + secs(2);
        run_for(&fake, &mut e, longest.as_secs());
        assert_eq!(view(&shared).0, Phase::Off);
        back_on_its_cable(&fake);
    }

    #[test]
    fn a_start_that_lands_late_keeps_its_core_waiting() {
        // Windows brings the hotspot up through the tunnel long after the app gave up on that start.
        let fake = Fake::new();
        fake.queue_start(Step::later(ok(300), START_LIMIT + secs(1)));
        fake.queue_prior(Step::nothing_happens(ok(300)));
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 2);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.0.borrow().live.fwd.tunnel, Some(true));
        ticks(&fake, &mut e, 1);
        assert!(shared.tunnel().shared, "its core lets it go first");
        // The next try stops it in order and gives it back, and then it is moved again.
        run_for(&fake, &mut e, 20);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.count("start:prior"), 2);
        assert_eq!(fake.count("start:tunnel"), 2);
    }

    #[test]
    fn a_start_that_lands_after_its_connection_went_is_not_left_alone() {
        // As above, and the cable is pulled while the hotspot is awaited.
        let fake = Fake::new();
        fake.queue_start(Step::later(ok(300), START_LIMIT + secs(2)));
        in_the_call(&fake, "start:tunnel", |world| {
            world.prior_adapter = Some(false);
            world.live.ids.uplink_guid = None;
            world.prior_profile_after = Some(secs(3600));
        });
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 2);
        assert_eq!(view(&shared).0, Phase::Stuck, "it is on");
        assert_eq!(fake.hotspot(), TsWord::On);
        ticks(&fake, &mut e, 1);
        assert!(shared.tunnel().shared, "its core lets it go first");
        // Off again after a return that had failed: nobody knows by whom, so it is told once.
        fake.turn_hotspot_off_outside();
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(notices(&fake), ["notice:off"]);
        assert!(!shared.tunnel().shared);
    }

    #[test]
    fn a_hotspot_used_without_the_vpn_since_is_not_told_as_left_off() {
        let (fake, mut e, shared) = disconnected_without_a_network(false);
        run_for(&fake, &mut e, STUCK_LIMIT.as_secs() + 60);
        the_router_is_back(&fake);
        assert!(run_for(&fake, &mut e, 60), "nothing is asked meanwhile");
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        assert_eq!(watches(&fake).last().map(String::as_str), Some("watch:on"));

        // Something else changes: four looks, and it is still to be told.
        let before = fake.0.borrow().glances;
        look(&fake, &mut e);
        assert!(run_for(&fake, &mut e, 60));
        let looks = fake.0.borrow().glances - before;
        assert_eq!(looks, usize::from(LOOK_TRIES_WITHOUT));
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));

        // Its user turns it on, and off again an hour later. All that without a VPN.
        fake.hotspot_on_over_the_cable();
        look(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(watches(&fake).last().map(String::as_str), Some("watch:off"));
        fake.advance(secs(3600));
        fake.turn_hotspot_off_outside();
        fake.new_core(false);
        wake(&fake, &mut e, connected());
        assert!(run_for(&fake, &mut e, 10));
        assert!(notices(&fake).is_empty(), "{:?}", notices(&fake));
        assert_eq!(view(&shared), (Phase::Off, None));
    }

    #[test]
    fn a_radio_that_forwards_for_somebody_else_keeps_no_word_back() {
        let (fake, mut e, shared) = disconnected_without_a_network(false);
        run_for(&fake, &mut e, STUCK_LIMIT.as_secs() + 60);
        the_router_is_back(&fake);
        assert!(run_for(&fake, &mut e, 60));
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
        fake.0.borrow_mut().glance = Some(Glance {
            hotspot_forwards: true,
            ..plain_glance()
        });
        fake.new_core(false);
        wake(&fake, &mut e, connected());
        run_for(&fake, &mut e, 10);
        assert_eq!(notices(&fake), ["notice:off"]);
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::StaysOff)));
    }

    #[test]
    fn a_hotspot_switched_off_right_after_it_came_up_stays_off() {
        // While its flags are waited for.
        let fake = Fake::new();
        fake.queue_start(Step::at_once(ok(300)).flags_follow(secs(60)));
        let (mut e, shared) = seen_on(&fake);
        let mut once = Some(());
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            if world.live.ts == TsWord::On && once.take().is_some() {
                world.live.ts = TsWord::Trans;
                world.due.clear();
                world.goes_off_in(secs(2));
            }
        }));
        run_for(&fake, &mut e, 2);
        stays_off(&fake, &mut e, &shared);

        // While its address is waited for, behind a guard.
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = seen_on(&fake);
        fake.0.borrow_mut().live.hs_in_range = None;
        let mut once = Some(());
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            let up = world.live.ts == TsWord::On && world.live.fwd.tunnel == Some(true);
            if up && once.take().is_some() {
                world.live.ts = TsWord::Trans;
                world.goes_off_in(secs(2));
            }
        }));
        run_for(&fake, &mut e, 2);
        stays_off(&fake, &mut e, &shared);
    }

    #[test]
    fn a_hotspot_switched_off_while_it_comes_back_stays_off() {
        // After a server switch, through the next tunnel.
        for block in [false, true] {
            let (fake, mut e, shared) = if block {
                parked_behind_a_guard()
            } else {
                parked()
            };
            in_the_call(&fake, "start:tunnel", switched_off_meanwhile);
            fake.new_core(block);
            fake.set_vpn(connected());
            run_for(&fake, &mut e, 5);
            assert_eq!(fake.count("start:tunnel"), 2);
            stays_off(&fake, &mut e, &shared);
        }

        // At the end, over the cable; also by a later try.
        for tries in [1, 2] {
            let (fake, mut e, shared) = started();
            if tries == 2 {
                fake.queue_prior(Step::nothing_happens(status(1)));
                switch(&mut e, false);
                assert_eq!(view(&shared).0, Phase::Stuck);
            }
            in_the_call(&fake, "start:prior", switched_off_meanwhile);
            if tries == 1 {
                switch(&mut e, false);
            } else {
                run_for(&fake, &mut e, 6);
            }
            assert_eq!(fake.count("start:prior"), tries);
            stays_off(&fake, &mut e, &shared);
        }

        // And at the start of the app, with the record of an earlier run.
        let fake = Fake::new();
        fake.set_vpn(vpn(VpnStatus::Disconnected));
        fake.load_next(Loaded::Ours(record(Stage::Restoring, true)));
        in_the_call(&fake, "start:prior", switched_off_meanwhile);
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(fake.count("start:prior"), 1);
        stays_off(&fake, &mut e, &shared);
    }

    #[test]
    fn a_hotspot_that_goes_off_with_its_tunnel_or_its_network_comes_back() {
        // The core ends while its hotspot comes up: that `off` is Windows' own.
        let fake = Fake::new();
        in_the_call(&fake, "start:tunnel", |world| {
            switched_off_meanwhile(world);
            world.priors.clear();
            world.core_ends();
        });
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 2);
        assert_eq!(fake.count("start:prior"), 1, "it is given back");
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(view(&shared), (Phase::Waiting, None));

        // The cable goes while the hotspot comes up over it.
        let (fake, mut e, shared) = started();
        in_the_call(&fake, "start:prior", |world| {
            switched_off_meanwhile(world);
            world.live.ids.uplink = None;
            world.live.ids.uplink_guid = None;
        });
        switch(&mut e, false);
        assert_eq!(view(&shared).0, Phase::Stuck, "the app goes on trying");
        fake.0.borrow_mut().on_call = None;
        ticks(&fake, &mut e, 2);
        fake.online();
        run_for(&fake, &mut e, 1);
        back_on_its_cable(&fake);
    }

    #[test]
    fn devices_past_the_vpn_are_written_also_without_a_core() {
        // The hotspot shares a connection that is neither the tunnel nor the uplink.
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, shared) = seen_on(&fake);
        fake.set_live(TsWord::On, Some(false), Some(false));
        run_for(&fake, &mut e, 10);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Foreign)));
        assert!(!wrote(&fake, " ev=open"), "the guard holds them back");
        fake.set_vpn(switching(VpnStatus::Disconnected));
        fake.core_ends();
        ticks(&fake, &mut e, 1);
        assert!(wrote(&fake, " ev=open on=1"), "{:?}", fake.lines());
        fake.new_core(true);
        fake.set_vpn(connected());
        ticks(&fake, &mut e, 2);
        assert!(wrote(&fake, " ev=open on=0"), "{:?}", fake.lines());

        // The hotspot goes on between two servers: the core that would hold it back is not there yet.
        for block in [false, true] {
            let fake = Fake::new();
            if block {
                fake.kill_switch_on();
            }
            let (mut e, shared) = online(&fake);
            assert!(run_for(&fake, &mut e, 10));
            fake.core_ends();
            wake(&fake, &mut e, switching(VpnStatus::Disconnected));
            fake.hotspot_on_over_the_cable();
            look(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Waiting, None));
            ticks(&fake, &mut e, 1);
            assert_eq!(wrote(&fake, " ev=open on=1"), block, "{:?}", fake.lines());
        }

        // The Kill Switch of a VPN that has ended says nothing about the next one.
        let fake = Fake::new();
        fake.kill_switch_on();
        let (mut e, _shared) = online(&fake);
        run_for(&fake, &mut e, 10);
        assert!(e.protected);
        fake.core_ends();
        wake(&fake, &mut e, user_disconnect(VpnStatus::Disconnected));
        run_for(&fake, &mut e, 10);
        assert!(!e.protected);
    }

    #[test]
    fn an_event_brings_the_next_look_forward_and_never_puts_it_off() {
        let fake = Fake::new();
        let (mut e, shared) = online(&fake);
        assert!(run_for(&fake, &mut e, 10));
        look(&fake, &mut e);
        assert_eq!(e.next_wait(), Some(LOOK_AGAIN), "nothing was found yet");
        e.handle(Msg::Look);
        assert_eq!(e.next_wait(), Some(LOOK_DELAY));
        fake.advance(Duration::from_millis(200));
        e.handle(Msg::Look);
        assert_eq!(e.next_wait(), Some(Duration::from_millis(50)));
        fake.hotspot_on_over_the_cable();
        wait_out(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
    }

    #[test]
    fn nobody_waits_for_a_hotspot_that_is_off_already() {
        // The move was refused and so is the way back: the hotspot is off, and a core may go at once.
        let fake = Fake::new();
        for _ in 0..20 {
            fake.queue_start(Step::nothing_happens(status(1)));
            fake.queue_prior(Step::nothing_happens(status(1)));
        }
        let (mut e, shared) = seen_on(&fake);
        run_for(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert!(!shared.tunnel().shared);
    }

    // ---- the record of a living owner (D-31) ----

    const PASS: Duration = Duration::from_millis(250);
    const LEFT: &str = "ev=sweep plan=owner res=err";

    /// The next start of the app: the record says `applied` and the hotspot shares the tunnel.
    fn left_by_another() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let fake = Fake::new();
        fake.set_live(TsWord::On, Some(true), Some(false));
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        let (e, shared) = engine(&fake);
        (fake, e, shared)
    }

    /// A sweep that met a living owner.
    fn waiting() -> (Fake, Engine<Fake>, Arc<Shared>) {
        let (fake, mut e, shared) = left_by_another();
        fake.owner_ends_in(secs(1_000_000));
        e.sweep();
        (fake, e, shared)
    }

    fn pass_after(fake: &Fake, e: &mut Engine<Fake>, wait: Duration) {
        fake.advance(wait);
        e.on_timer();
    }

    /// The passes of the wait, as long as the engine asks for them.
    fn wait_until_the_limit(fake: &Fake, e: &mut Engine<Fake>) {
        for _ in 0..OWNER_LIMIT.as_millis() / PASS.as_millis() {
            pass_after(fake, e, PASS);
        }
    }

    fn left_lines(fake: &Fake) -> usize {
        fake.lines().iter().filter(|l| l.ends_with(LEFT)).count()
    }

    /// What one sweep of the same record writes when there is no owner to wait for.
    fn swept_alone() -> (Vec<String>, Vec<String>) {
        let (fake, mut e, _shared) = left_by_another();
        e.sweep();
        (fake.calls(), fake.lines())
    }

    #[test]
    fn a_record_of_a_living_owner_is_left_alone() {
        let (fake, mut e, shared) = waiting();
        assert_eq!(view(&shared), (Phase::Ending, None));
        let long_ago = Instant::now() - secs(1);
        for _ in 0..20 {
            assert_eq!(e.next_wait(), Some(PASS));
            shared.view.lock().expect("the view").beat = long_ago;
            pass_after(&fake, &mut e, PASS);
            let beat = shared.view.lock().expect("the view").beat;
            assert!(beat > long_ago, "every pass beats");
        }
        share(&fake, &mut e);
        switch(&mut e, false);
        e.handle(Msg::Wake);
        assert_eq!(fake.calls(), ["load"]);
        assert_eq!(view(&shared), (Phase::Ending, None));
        assert_eq!(events(&fake), ["setting"]);
        assert_eq!(e.next_wait(), Some(PASS));
    }

    #[test]
    fn the_owner_ends_and_took_the_record_with_him() {
        let (fake, mut e, shared) = waiting();
        fake.owner_ends_in(Duration::ZERO);
        pass_after(&fake, &mut e, PASS);
        assert_eq!(fake.calls(), ["load", "load"]);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert!(!fake.0.borrow().trace.iter().any(|(_, what)| what == "live"));
        assert_eq!(e.next_wait(), Some(LOOK_DELAY), "the ordinary look follows");
    }

    #[test]
    fn the_owner_ends_and_left_the_record() {
        let (fake, mut e, shared) = waiting();
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.owner_ends_in(Duration::ZERO);
        pass_after(&fake, &mut e, PASS);
        let (calls, lines) = swept_alone();
        assert_eq!(fake.calls()[1..], calls[..]);
        assert_eq!(fake.count("stop"), 1);
        assert_eq!(fake.lines().len(), lines.len());
        for (waited, alone) in fake.lines().iter().zip(&lines) {
            // The time of the restore may differ, the words may not.
            assert_eq!(waited.split(" ms=").next(), alone.split(" ms=").next());
        }
        // The VPN runs in this world, so the hotspot waits for its move right away.
        assert_eq!(view(&shared), (Phase::Waiting, None));
        back_on_its_cable(&fake);
    }

    #[test]
    fn an_owner_that_outlives_the_limit_keeps_his_record() {
        let (fake, mut e, shared) = waiting();
        for _ in 0..OWNER_LIMIT.as_millis() / PASS.as_millis() - 1 {
            pass_after(&fake, &mut e, PASS);
        }
        assert_eq!(view(&shared), (Phase::Ending, None));
        pass_after(&fake, &mut e, PASS);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(left_lines(&fake), 1, "{:?}", fake.lines());
        assert_eq!(fake.calls(), ["load"], "no clear, no save, no stop");
        assert!(fake.0.borrow().stored.is_some());
        assert_eq!(
            e.next_wait(),
            Some(LOOK_DELAY),
            "no more passes of the wait"
        );
    }

    #[test]
    fn a_new_owner_does_not_extend_the_limit() {
        let (fake, mut e, shared) = waiting();
        fake.advance(secs(20));
        // The first owner is gone, and the record names a second one that runs.
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.0.borrow_mut().owner_answers.push_back(false);
        e.on_timer();
        assert_eq!(fake.calls(), ["load", "load"]);
        assert_eq!(view(&shared), (Phase::Ending, None));
        pass_after(&fake, &mut e, secs(10));
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(left_lines(&fake), 1, "{:?}", fake.lines());
    }

    #[test]
    fn the_next_move_looks_at_the_record_first() {
        let left_over = || {
            let (fake, mut e, shared) = waiting();
            wait_until_the_limit(&fake, &mut e);
            (fake, e, shared)
        };

        // The owner lives: nothing is written over his record.
        let (fake, mut e, shared) = left_over();
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, Some(Reason::Record)));
        assert_eq!(fake.calls(), ["load", "load"]);

        // The owner is gone: given back, then moved.
        let (fake, mut e, shared) = left_over();
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.owner_ends_in(Duration::ZERO);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        share(&fake, &mut e);
        assert_eq!(
            fake.calls(),
            [
                "load",
                "load",
                "save:restoring",
                "stop",
                "start:prior",
                "clear",
                "save:intended",
                "stop",
                "start:tunnel",
                "save:applied"
            ]
        );
        assert_eq!(view(&shared), (Phase::On, None));
        // Settled: no later move loads anything.
        switch(&mut e, false);
        share(&fake, &mut e);
        assert_eq!(fake.count("load"), 2);

        // The record is gone: moved.
        let (fake, mut e, shared) = left_over();
        fake.set_live(TsWord::Off, Some(false), Some(false));
        share(&fake, &mut e);
        assert_eq!(
            fake.calls(),
            [
                "load",
                "load",
                "save:intended",
                "stop",
                "start:tunnel",
                "save:applied"
            ]
        );
        assert_eq!(view(&shared), (Phase::On, None));

        // A sweep that does not end in `off` starts nothing.
        let (fake, mut e, shared) = left_over();
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.owner_ends_in(Duration::ZERO);
        fake.queue_stop(Step::nothing_happens(ok(10)));
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        assert_eq!(fake.count("save:intended"), 0);
    }

    #[test]
    fn an_exit_during_the_wait_is_answered_at_once() {
        let (fake, mut e, shared) = waiting();
        assert!(super::super::begin_exit_with(Some(&shared)));
        closes(&mut e);
        assert!(super::super::finish_exit_with(
            Some(&shared),
            Duration::ZERO
        ));
        fake.load_next(Loaded::Ours(record(Stage::Applied, true)));
        fake.owner_ends_in(Duration::ZERO);
        pass_after(&fake, &mut e, PASS);
        assert_eq!(fake.calls(), ["load"]);
        assert!(fake.0.borrow().stored.is_some());
    }

    // ---- a hotspot that stays on while its sharing moves (D-37) ----

    /// The user's hotspot shares the tunnel, on a Windows that follows a change of the source.
    fn in_place(block: bool) -> (Fake, Engine<Fake>, Arc<Shared>) {
        let fake = Fake::new();
        fake.follows_in_place();
        if block {
            fake.kill_switch_on();
        }
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None), "block={block}");
        assert!(fake.stored().is_some_and(|record| record.is_in_place()));
        (fake, e, shared)
    }

    /// The same between two servers: the first core is gone.
    fn paused(block: bool) -> (Fake, Engine<Fake>, Arc<Shared>) {
        let (fake, mut e, shared) = in_place(block);
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        fake.tunnel_adapter_gone();
        fake.set_vpn(switching(VpnStatus::Disconnected));
        assert_eq!(view(&shared), (Phase::Parked, None), "block={block}");
        (fake, e, shared)
    }

    /// The Wi-Fi of the hotspot was there all the time.
    fn never_restarted(fake: &Fake, what: &str) {
        for call in ["stop", "start:tunnel", "start:prior"] {
            assert_eq!(fake.count(call), 0, "{what}: {call}: {:?}", fake.calls());
        }
        assert_eq!(fake.hotspot(), TsWord::On, "{what}");
    }

    fn on_the_tunnel(fake: &Fake, what: &str) {
        let wanted = Fwd {
            tunnel: Some(true),
            uplink: Some(false),
            hotspot: Some(true),
        };
        assert_eq!(fake.fwd(), wanted, "{what}");
        assert_eq!(fake.stored_stage(), Some(Stage::Applied), "{what}");
    }

    /// The ordinary internet is back at the devices, and nothing of the app is left.
    fn given_back_in_place(fake: &Fake, what: &str) {
        never_restarted(fake, what);
        let fwd = fake.fwd();
        assert_ne!(fwd.tunnel, Some(true), "{what}");
        assert_eq!(
            (fwd.uplink, fwd.hotspot),
            (Some(true), Some(true)),
            "{what}"
        );
        assert_eq!(fake.stored_stage(), None, "{what}");
    }

    #[test]
    fn a_hotspot_of_its_user_gets_the_tunnel_without_a_restart() {
        for block in [false, true] {
            let what = format!("block={block}");
            let (fake, _e, shared) = in_place(block);
            assert_eq!(
                fake.calls(),
                ["save:intended", "point:tunnel", "save:applied"],
                "{what}"
            );
            never_restarted(&fake, &what);
            on_the_tunnel(&fake, &what);
            assert!(shared.tunnel().shared, "{what}: a core has to wait for it");
            let line = " ev=point to=tunnel res=ok e=na src_b=uplink dev_b=hotspot";
            assert!(wrote(&fake, line), "{what}: {:?}", fake.lines());
            assert!(!wrote(&fake, " ev=call "), "{what}: {:?}", fake.lines());
        }
    }

    /// What broke the phone of the first live run: the setting off and on, again and again. The Wi-Fi went
    /// each time, and a phone that comes back within seconds may stay without internet.
    #[test]
    fn the_setting_off_and_on_never_takes_the_wifi_away() {
        for block in [false, true] {
            let (fake, mut e, shared) = in_place(block);
            for round in 0..12 {
                let what = format!("block={block}, round {round}");
                switch(&mut e, false);
                assert_eq!(view(&shared), (Phase::Off, None), "{what}");
                given_back_in_place(&fake, &what);
                assert!(!fake.signal(), "{what}: nobody holds the devices back");
                assert!(!shared.tunnel().shared, "{what}");
                ticks(&fake, &mut e, 3);
                share(&fake, &mut e);
                assert_eq!(view(&shared), (Phase::On, None), "{what}");
                never_restarted(&fake, &what);
                on_the_tunnel(&fake, &what);
            }
        }
    }

    #[test]
    fn a_server_switch_holds_the_devices_and_leaves_the_wifi_on() {
        for block in [false, true] {
            let what = format!("block={block}");
            let (fake, mut e, shared) = in_place(block);
            let before = fake.calls().len();
            fake.set_vpn(switching(VpnStatus::Disconnecting));
            e.handle(Msg::Wake);
            let goes = CoreGoes::begin(Some(&shared));
            e.handle(Msg::Park);
            assert_eq!(goes.wait(Duration::ZERO), None, "{what}: now it may go on");
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            // The sharing lets go of the tunnel first, behind the guard where there is one.
            assert_eq!(
                &fake.calls()[before..],
                ["point:ordinary", "pass:off"],
                "{what}"
            );
            assert_eq!(fake.fwd().hotspot, Some(false), "{what}: nothing goes on");
            assert!(wrote(
                &fake,
                " ev=park why=ordered vpn=disconnecting held=0 res=pause ms="
            ));
            assert!(wrote(&fake, " ev=pass on=0 res=ok e=na ms="));
            fake.core_ends();
            fake.tunnel_adapter_gone();
            drop(goes);
            fake.set_vpn(switching(VpnStatus::Disconnected));
            ticks(&fake, &mut e, 6);
            // The first server does not answer, and its core ends too.
            fake.new_core(block);
            fake.set_vpn(switching(VpnStatus::Connecting));
            ticks(&fake, &mut e, 10);
            let goes = CoreGoes::begin(Some(&shared));
            assert_eq!(goes.wait(Duration::ZERO), None, "{what}");
            e.handle(Msg::Park);
            fake.core_ends();
            drop(goes);
            fake.new_core(block);
            ticks(&fake, &mut e, 5);
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            assert_eq!(fake.calls().len(), before + 2, "{what}: nothing is touched");
            fake.set_vpn(connected());
            e.handle(Msg::Wake);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert_eq!(
                &fake.calls()[before + 2..],
                ["point:tunnel", "pass:on", "save:applied"],
                "{what}"
            );
            never_restarted(&fake, &what);
            on_the_tunnel(&fake, &what);
            assert!(wrote(&fake, " ev=resume "), "{what}: {:?}", fake.lines());
            // The devices were held all the time, so no way past the VPN was open, guard or not.
            assert!(event_lines(&fake, "open").is_empty(), "{what}");
            assert!(shared.tunnel().shared, "{what}");
            ticks(&fake, &mut e, 60);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
        }
    }

    #[test]
    fn a_tunnel_that_goes_by_itself_leaves_the_hotspot_on() {
        for block in [false, true] {
            for (loss, lose) in LOSSES {
                let what = format!("{loss}, block={block}");
                let (fake, mut e, shared) = in_place(block);
                let before = fake.calls().len();
                lose(&fake);
                into(&fake, &mut e, block);
                assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
                assert_eq!(fake.fwd().hotspot, Some(false), "{what}");
                // Without its guard the cable is no way for the devices of a Kill Switch, not even for the
                // moment before they are held.
                if block && !fake.0.borrow().core.facts().core {
                    assert_eq!(&fake.calls()[before..], ["pass:off"], "{what}");
                }
                assert!(wrote(&fake, " ev=park why=lost vpn=reconnecting"), "{what}");
                ticks(&fake, &mut e, 25);
                assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
                fake.new_core(block);
                fake.set_vpn(connected());
                ticks(&fake, &mut e, 5);
                assert_eq!(view(&shared), (Phase::On, None), "{what}");
                never_restarted(&fake, &what);
                on_the_tunnel(&fake, &what);
            }
        }
    }

    #[test]
    fn every_end_gives_the_ordinary_internet_back_without_a_restart() {
        type End = fn(&Fake, &mut Engine<Fake>);
        let ends: [(&str, End); 4] = [
            ("the setting", |_, e| switch(e, false)),
            ("the exit", |_, e| closes(e)),
            ("a disconnect", |f, e| {
                f.set_vpn(user_disconnect(VpnStatus::Disconnected));
                e.tick();
            }),
            ("a session error", |f, e| {
                f.set_vpn(vpn(VpnStatus::Error));
                e.tick();
            }),
        ];
        for block in [false, true] {
            for (name, end) in ends {
                for waits in [false, true] {
                    let what = format!("{name}, block={block}, waits={waits}");
                    let (fake, mut e, shared) = if waits {
                        paused(block)
                    } else {
                        in_place(block)
                    };
                    end(&fake, &mut e);
                    assert_eq!(view(&shared).0, Phase::Off, "{what}");
                    given_back_in_place(&fake, &what);
                    assert!(!fake.signal(), "{what}");
                    assert!(!shared.tunnel().shared, "{what}");
                    // The next sharing begins like the first.
                    if name == "the setting" && !waits {
                        share(&fake, &mut e);
                        on_the_tunnel(&fake, &what);
                    }
                }
            }
        }
    }

    /// D-19: without a Kill Switch this computer is online while its VPN is away, and after a while so are
    /// the devices. With one they are held for as long as it takes.
    #[test]
    fn held_devices_get_the_ordinary_internet_only_without_a_kill_switch() {
        let (fake, mut e, shared) = paused(false);
        fake.set_vpn(vpn(VpnStatus::Reconnecting));
        ticks(&fake, &mut e, 40);
        assert_eq!(view(&shared), (Phase::Waiting, None));
        given_back_in_place(&fake, "without");
        assert_eq!(ended(&fake).as_deref(), Some("away"));
        // The VPN is back: the hotspot is moved like a new one.
        the_vpn_is_back(&fake);
        ticks(&fake, &mut e, 10);
        assert_eq!(view(&shared), (Phase::On, None));
        never_restarted(&fake, "without");

        let (fake, mut e, shared) = paused(true);
        fake.set_vpn(VpnFacts {
            held: true,
            ..vpn(VpnStatus::Reconnecting)
        });
        let before = fake.calls().len();
        ticks(&fake, &mut e, 3600);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.fwd().hotspot, Some(false));
        assert_eq!(fake.calls().len(), before, "Windows is asked for nothing");
        assert!(event_lines(&fake, "open").is_empty());
    }

    /// The app never turns such a hotspot off, so an `off` is its user's, whatever the tunnel does.
    #[test]
    fn an_off_of_a_hotspot_that_stays_on_is_its_users() {
        type Change = fn(&Fake);
        let changes: [(&str, Change); 3] = [
            ("nothing else", |_| ()),
            ("the core ended", |f| f.core_ends()),
            ("the tunnel is gone", |f| {
                f.core_ends();
                f.tunnel_adapter_gone();
                f.set_vpn(vpn(VpnStatus::Reconnecting));
            }),
        ];
        for block in [false, true] {
            for (name, change) in changes {
                for waits in [false, true] {
                    let what = format!("{name}, block={block}, waits={waits}");
                    let (fake, mut e, shared) = if waits {
                        paused(block)
                    } else {
                        in_place(block)
                    };
                    change(&fake);
                    fake.turn_hotspot_off_outside();
                    ticks(&fake, &mut e, 1);
                    let off = (Phase::Off, Some(Reason::Windows));
                    assert_eq!(view(&shared), off, "{what}");
                    assert_eq!(fake.stored_stage(), None, "{what}");
                    fake.new_core(block);
                    fake.set_vpn(connected());
                    e.handle(Msg::Wake);
                    ticks(&fake, &mut e, 60);
                    assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
                    for call in ["start:tunnel", "start:prior"] {
                        assert_eq!(fake.count(call), 0, "{what}: {call}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_change_that_windows_does_not_follow_ends_in_a_restart() {
        for block in [false, true] {
            let what = format!("block={block}");
            let fake = Fake::new();
            fake.follows_in_place();
            if block {
                fake.kill_switch_on();
            }
            for _ in 0..POINTS {
                fake.queue_point(Step::nothing_happens(ok(20)));
            }
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            let restarted = [
                "save:intended",
                "point:tunnel",
                "point:tunnel",
                "save:intended",
                "stop",
                "start:tunnel",
                "save:applied",
            ];
            assert_eq!(fake.calls(), restarted, "{what}");
            // It hangs on the tunnel now, and an `off` of the app is on its way with every end.
            assert!(fake.stored().is_some_and(|record| !record.is_in_place()));
            switch(&mut e, false);
            assert_eq!(fake.count("start:prior"), 1, "{what}");
            back_on_its_cable(&fake);

            // The second time in a row is enough: from then on nobody waits for it any more.
            for _ in 0..POINTS {
                fake.queue_point(Step::nothing_happens(ok(20)));
            }
            share(&fake, &mut e);
            assert_eq!(fake.count("point:tunnel"), 4, "{what}");
            switch(&mut e, false);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert_eq!(fake.count("point:tunnel"), 4, "{what}");
            assert_eq!(fake.count("start:tunnel"), 3, "{what}");
        }
    }

    #[test]
    fn one_change_that_got_lost_is_asked_for_again() {
        let fake = Fake::new();
        fake.follows_in_place();
        fake.queue_point(Step::nothing_happens(ok(20)));
        fake.queue_point(Step::at_once(ok(20)).flags_follow(secs(2)));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.count("point:tunnel"), 2);
        never_restarted(&fake, "the second one counted");
        on_the_tunnel(&fake, "the second one counted");
    }

    /// No second call after a clear no, and none at all where the running sharing is not that of the
    /// hotspot: it could start one. Only the look for it is taken twice.
    #[test]
    fn a_refused_change_is_not_repeated() {
        type Setup = fn(&Fake);
        let refused: [(&str, usize, usize, Setup); 2] = [
            ("refused", 1, 1, |f| {
                f.queue_point(Step::nothing_happens(status(1)))
            }),
            ("another sharing", 0, 2, |f| {
                f.0.borrow_mut().other_sharing = true
            }),
        ];
        for (what, asked, lines, setup) in refused {
            let fake = Fake::new();
            fake.follows_in_place();
            setup(&fake);
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert_eq!(fake.count("point:tunnel"), asked, "{what}");
            assert_eq!(event_lines(&fake, "point").len(), lines, "{what}");
            assert_eq!(fake.count("stop"), 1, "{what}");
            assert_eq!(fake.count("start:tunnel"), 1, "{what}");
        }
    }

    /// The adapter of the tunnel comes a moment after the word of the VPN.
    #[test]
    fn a_tunnel_without_its_adapter_is_waited_for() {
        let (fake, mut e, shared) = paused(false);
        fake.new_core(false);
        fake.tunnel_adapter_gone();
        fake.set_vpn(connected());
        ticks(&fake, &mut e, 3);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.fwd().hotspot, Some(false), "still held");
        {
            let mut world = fake.0.borrow_mut();
            world.live.ids.tunnel = Some(7);
            world.live.fwd.tunnel = Some(false);
        }
        ticks(&fake, &mut e, 10);
        assert_eq!(view(&shared), (Phase::On, None));
        never_restarted(&fake, "the adapter came late");
        on_the_tunnel(&fake, "the adapter came late");
    }

    #[test]
    fn a_hotspot_that_goes_off_at_the_change_stays_off_once() {
        for refused in [false, true] {
            let what = format!("refused={refused}");
            let goes_off = || Step::becomes(if refused { status(1) } else { ok(20) }, TsWord::Off);
            let fake = Fake::new();
            fake.follows_in_place();
            fake.queue_point(goes_off());
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(
                view(&shared),
                (Phase::Off, Some(Reason::StaysOff)),
                "{what}"
            );
            assert_eq!(notices(&fake), ["notice:off"], "{what}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
            assert_eq!(fake.stored_stage(), None, "{what}");
            assert_eq!(fake.count("start:prior"), 0, "{what}");

            // Its user turns it on again and it goes off again: that is this computer, not its user.
            fake.hotspot_on_over_the_cable();
            look(&fake, &mut e);
            fake.queue_point(goes_off());
            share(&fake, &mut e);
            assert_eq!(fake.count("start:prior"), 1, "{what}");
            back_on_its_cable(&fake);
        }
    }

    #[test]
    fn devices_that_cannot_be_held_lose_the_hotspot_until_the_vpn_is_back() {
        for block in [false, true] {
            let what = format!("block={block}");
            let (fake, mut e, shared) = in_place(block);
            for _ in 0..HOLDS {
                fake.queue_pass(status(5));
            }
            let before = fake.calls().len();
            fake.set_vpn(switching(VpnStatus::Disconnecting));
            stop_the_core(&fake, &mut e, &shared);
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            let expected = [
                "point:ordinary",
                "pass:off",
                "pass:off",
                "pass:off",
                "save:intended",
                "stop",
            ];
            assert_eq!(&fake.calls()[before..], expected, "{what}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
            assert!(fake.stored().is_some_and(|record| !record.is_in_place()));
            fake.new_core(block);
            fake.set_vpn(connected());
            ticks(&fake, &mut e, 5);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            assert_eq!(fake.count("start:tunnel"), 1, "{what}");
        }
    }

    #[test]
    fn devices_that_windows_lets_go_on_are_held_again() {
        for block in [false, true] {
            let what = format!("block={block}");
            let (fake, mut e, shared) = paused(block);
            fake.set_vpn(VpnFacts {
                held: block,
                ..vpn(VpnStatus::Reconnecting)
            });
            for time in 1..=usize::from(HOLDS) {
                fake.set_hotspot_flag(true);
                ticks(&fake, &mut e, 1);
                assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
                assert_eq!(fake.fwd().hotspot, Some(false), "{what}, time {time}");
                assert_eq!(fake.count("pass:off"), 1 + time, "{what}");
                // With a Kill Switch and no guard that was a way past the VPN, and the log says so.
                let open = event_lines(&fake, "open").len();
                assert_eq!(
                    open,
                    if block { 2 * time } else { 0 },
                    "{what}, time {time}"
                );
            }
            // Windows does that again and again: the hotspot is off until the VPN is back.
            fake.set_hotspot_flag(true);
            ticks(&fake, &mut e, 1);
            assert_eq!(view(&shared), (Phase::Parked, None), "{what}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
            assert_eq!(fake.count("stop"), 1, "{what}");
            fake.new_core(block);
            fake.set_vpn(connected());
            ticks(&fake, &mut e, 5);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
        }
    }

    /// A move that is cut short lets nobody go on, and the wait goes on where it was: without a Kill Switch
    /// it ends after its half minute.
    #[test]
    fn a_move_that_is_cut_short_holds_the_devices_again() {
        let (fake, mut e, shared) = paused(true);
        fake.new_core(true);
        fake.set_vpn(connected());
        // The core goes in the middle of the call.
        in_the_call(&fake, "point:tunnel", World::core_ends);
        ticks(&fake, &mut e, 1);
        assert_eq!(fake.count("point:tunnel"), 2, "the first one and this one");
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.fwd().hotspot, Some(false));
        assert!(!shared.tunnel().shared);
        never_restarted(&fake, "cut short");
        fake.0.borrow_mut().on_call = None;
        fake.new_core(true);
        ticks(&fake, &mut e, 10);
        assert_eq!(view(&shared), (Phase::On, None));
        never_restarted(&fake, "cut short");
        on_the_tunnel(&fake, "cut short");
    }

    /// The app is gone in the middle, and the next start gives back what it finds: a hotspot that shares a
    /// tunnel that is no more, or one whose devices are held.
    #[test]
    fn the_next_start_of_the_app_gives_a_hotspot_that_stayed_on_back() {
        for waits in [false, true] {
            for vanished in [false, true] {
                let what = format!("waits={waits}, vanished={vanished}");
                let (fake, _gone, _) = if waits { paused(true) } else { in_place(true) };
                fake.core_ends();
                if vanished {
                    fake.tunnel_adapter_gone();
                }
                fake.set_vpn(vpn(VpnStatus::Disconnected));
                fake.0.borrow_mut().signal = false;
                let record = fake.stored().expect("a record");
                fake.load_next(Loaded::Ours(record));
                let (mut e, shared) = engine(&fake);
                e.sweep();
                assert_eq!(
                    view(&shared),
                    (Phase::Off, Some(Reason::Restored)),
                    "{what}"
                );
                given_back_in_place(&fake, &what);
            }
        }
        // Its user switched it off meanwhile, or the computer was restarted: it stays off.
        let (fake, _gone, _) = paused(false);
        fake.turn_hotspot_off_outside();
        fake.load_next(Loaded::Ours(fake.stored().expect("a record")));
        let (mut e, shared) = engine(&fake);
        e.sweep();
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(fake.stored_stage(), None);
    }

    /// The flag of the hotspot cannot be read just when it is given back: the devices are let go on all the
    /// same.
    #[test]
    fn devices_are_not_left_held_by_an_unreadable_flag() {
        let (fake, mut e, shared) = paused(false);
        fake.0.borrow_mut().live.fwd.hotspot = None;
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Off, None));
        given_back_in_place(&fake, "an unreadable flag");
        assert_eq!(fake.count("pass:on"), 1);
    }

    /// Flags that changed while the tunnel stood are put right in place too.
    #[test]
    fn a_changed_binding_is_put_right_without_a_restart() {
        let (fake, mut e, shared) = in_place(false);
        into(&fake, &mut e, false);
        assert_eq!(view(&shared), (Phase::Gap, None));
        fake.set_live(TsWord::On, Some(false), Some(true));
        fake.set_vpn(connected());
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(
            wrote(&fake, " ev=reattach how=restart"),
            "{:?}",
            fake.lines()
        );
        never_restarted(&fake, "a changed binding");
        on_the_tunnel(&fake, "a changed binding");
    }

    /// Its user chose the tunnel in Windows, so the hotspot goes with it: the app turns it off in time.
    #[test]
    fn a_hotspot_that_was_started_over_the_tunnel_does_not_stay_on() {
        let fake = Fake::new();
        fake.follows_in_place();
        fake.set_live(TsWord::On, Some(true), Some(false));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert!(fake.stored().is_some_and(|record| !record.is_in_place()));
        fake.set_vpn(switching(VpnStatus::Disconnecting));
        stop_the_core(&fake, &mut e, &shared);
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.hotspot(), TsWord::Off);
        assert_eq!(fake.count("point:ordinary"), 0);
    }

    /// Its user is faster than the guard of the next core. A hotspot that is off has no sharing that could
    /// follow, and that is no reason to start it.
    #[test]
    fn a_hotspot_switched_off_while_the_next_guard_is_awaited_stays_off() {
        let (fake, mut e, shared) = paused(true);
        fake.core_answers(secs(2), ARMED);
        fake.new_core(true);
        fake.set_vpn(connected());
        fake.0.borrow_mut().on_pause = Some(Box::new(|world| world.goes_off_in(Duration::ZERO)));
        ticks(&fake, &mut e, 10);
        assert!(wrote(&fake, " ev=guard word=armed ms=1000"), "in the wait");
        assert_eq!(e.not_followed, 0, "it says nothing about this Windows");
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(fake.hotspot(), TsWord::Off);
        for call in ["stop", "start:tunnel", "start:prior"] {
            assert_eq!(fake.count(call), 0, "{call}: {:?}", fake.calls());
        }
        assert_eq!(fake.stored_stage(), None);
        assert!(!fake.signal());
        assert!(notices(&fake).is_empty(), "who did it knows it");
    }

    /// The same while it gets its ordinary connection back. That may have been Windows, so its user is told.
    #[test]
    fn a_hotspot_switched_off_while_it_is_given_back_stays_off() {
        for answer in [status(1), ok(20)] {
            let what = format!("{answer:?}");
            let (fake, mut e, shared) = in_place(false);
            fake.queue_point(Step::nothing_happens(answer));
            in_the_call(&fake, "point:ordinary", |world| {
                world.goes_off_in(Duration::ZERO);
            });
            switch(&mut e, false);
            assert_eq!(
                view(&shared),
                (Phase::Off, Some(Reason::StaysOff)),
                "{what}"
            );
            assert_eq!(notices(&fake), ["notice:off"], "{what}");
            assert_eq!(fake.hotspot(), TsWord::Off, "{what}");
            for call in ["stop", "start:tunnel", "start:prior"] {
                assert_eq!(fake.count(call), 0, "{what}: {call}: {:?}", fake.calls());
            }
            assert_eq!(fake.stored_stage(), None, "{what}");
        }
    }

    /// Its user switches it off just when Windows cannot be read. Nobody takes that for a hotspot that is on
    /// and does not follow.
    #[test]
    fn an_off_that_cannot_be_read_at_once_is_an_off() {
        let (fake, mut e, shared) = paused(true);
        let asked = fake.count("point:tunnel");
        fake.core_answers(secs(2), ARMED);
        fake.new_core(true);
        fake.set_vpn(connected());
        let mut unread = false;
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            let looks = world
                .trace
                .iter()
                .filter(|(_, what)| what == "point:tunnel?");
            let looks = looks.count();
            if looks == 0 {
                world.live.ts = TsWord::Off;
            } else if looks == usize::from(POINTS) && !unread {
                unread = true;
                world.live.ts = TsWord::Unk;
                let at = world.elapsed + Duration::from_millis(600);
                world.due.push((at, Some(TsWord::Off), None));
            }
        }));
        ticks(&fake, &mut e, 10);
        assert_eq!(fake.count("point:tunnel"), asked, "it was off by then");
        assert_eq!(view(&shared), (Phase::Off, Some(Reason::Windows)));
        assert_eq!(fake.hotspot(), TsWord::Off);
        for call in ["stop", "start:tunnel", "start:prior"] {
            assert_eq!(fake.count(call), 0, "{call}: {:?}", fake.calls());
        }
    }

    /// From its first word on the record says that this hotspot stays on: after a crash in the middle of the
    /// change an `off` is its user's.
    #[test]
    fn a_crash_during_the_first_change_leaves_an_off_to_its_user() {
        let fake = Fake::new();
        fake.follows_in_place();
        let left = Rc::new(RefCell::new(None));
        let kept = Rc::clone(&left);
        fake.0.borrow_mut().on_call = Some(Box::new(move |world, what| {
            if what == "point:tunnel" {
                *kept.borrow_mut() = world.stored.clone();
            }
        }));
        let (mut e, _shared) = engine(&fake);
        share(&fake, &mut e);
        let crashed = Fake::new();
        crashed.0.borrow_mut().stored = left.take();
        assert_eq!(crashed.stored_stage(), Some(Stage::Intended));
        let (next, seen) = next_start(&crashed, TsWord::Off, Some(false), Some(false))
            .expect("the record of the change");
        assert_eq!(seen, (Phase::Off, None));
        assert_eq!(next.hotspot(), TsWord::Off);
        assert_eq!(next.count("start:prior"), 0);
        assert_eq!(next.stored_stage(), None);
    }

    /// Windows lets the held devices go on, and the guard of the next core stands before anybody looks. For
    /// that moment they went past the VPN.
    #[test]
    fn a_way_that_was_open_between_two_looks_has_its_line() {
        let (fake, mut e, shared) = paused(true);
        ticks(&fake, &mut e, 2);
        assert_eq!(event_lines(&fake, "open"), Vec::<String>::new());
        fake.set_hotspot_flag(true);
        fake.core_answers(Duration::ZERO, ARMED);
        fake.new_core(true);
        fake.set_vpn(switching(VpnStatus::Connecting));
        ticks(&fake, &mut e, 1);
        let open = event_lines(&fake, "open");
        assert_eq!(open.len(), 2, "{open:?}");
        assert!(open[0].contains(" on=1 ") && open[1].contains(" on=0 "));
        assert_eq!(view(&shared), (Phase::Parked, None));
        assert_eq!(fake.fwd().hotspot, Some(false), "held anew");
    }

    /// The same in the middle of the wait for that guard.
    #[test]
    fn a_way_that_opens_while_the_guard_is_awaited_has_its_line() {
        let (fake, mut e, shared) = paused(true);
        ticks(&fake, &mut e, 2);
        fake.core_answers(Duration::from_millis(1200), ARMED);
        fake.new_core(true);
        fake.set_vpn(connected());
        let mut held = true;
        fake.0.borrow_mut().on_pause = Some(Box::new(move |world| {
            if std::mem::take(&mut held) {
                world.live.fwd.hotspot = Some(true);
            }
        }));
        ticks(&fake, &mut e, 1);
        assert_eq!(view(&shared), (Phase::On, None));
        let open = event_lines(&fake, "open");
        assert_eq!(open.len(), 2, "{open:?}");
        assert!(open[0].contains(" on=1 ") && open[1].contains(" on=0 "));
    }

    /// One reading of Windows that fails right after the change decides nothing.
    #[test]
    fn a_state_that_cannot_be_read_once_after_the_change_is_read_again() {
        let fake = Fake::new();
        fake.follows_in_place();
        in_the_call(&fake, "point:tunnel", |world| {
            world.points.push_front(Step::becomes(ok(20), TsWord::Unk));
            let at = world.elapsed + secs(1);
            world.due.push((at, Some(TsWord::On), None));
        });
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        never_restarted(&fake, "one bad reading");
        on_the_tunnel(&fake, "one bad reading");
    }

    /// Neither does a sharing that is not to be seen for a moment.
    #[test]
    fn a_sharing_that_is_not_seen_once_is_looked_for_again() {
        let fake = Fake::new();
        fake.follows_in_place();
        fake.0.borrow_mut().other_sharing = true;
        fake.0.borrow_mut().on_pause = Some(Box::new(|world| world.other_sharing = false));
        let (mut e, shared) = engine(&fake);
        share(&fake, &mut e);
        assert_eq!(view(&shared), (Phase::On, None));
        assert_eq!(fake.count("point:tunnel"), 1);
        never_restarted(&fake, "not seen once");
        on_the_tunnel(&fake, "not seen once");
    }

    /// Windows changes nothing any more, neither the sharing nor the hotspot. Then at least nobody goes on
    /// holding its devices.
    #[test]
    fn devices_are_not_left_held_where_windows_does_nothing_any_more() {
        for block in [false, true] {
            let what = format!("block={block}");
            let (fake, mut e, _shared) = paused(block);
            for _ in 0..20 {
                fake.queue_point(Step::nothing_happens(status(1)));
                fake.queue_stop(Step::nothing_happens(ok(20)));
            }
            switch(&mut e, false);
            run_for(&fake, &mut e, 120);
            assert_eq!(fake.hotspot(), TsWord::On, "{what}");
            assert_eq!(fake.fwd().uplink, Some(true), "{what}");
            assert_eq!(fake.fwd().hotspot, Some(true), "{what}: the devices go on");
            assert!(!fake.signal(), "{what}");
        }
    }

    /// The stop is still under way: where the devices would go on to is not to be seen, and a way past the VPN
    /// would have no line. They are let go on when the hotspot is seen on again.
    #[test]
    fn devices_are_not_let_go_on_in_the_middle_of_a_stop() {
        let (fake, mut e, _shared) = paused(true);
        fake.queue_point(Step::nothing_happens(status(1)));
        fake.queue_stop(Step::becomes(ok(20), TsWord::Trans));
        switch(&mut e, false);
        assert_eq!(fake.hotspot(), TsWord::Trans);
        assert_eq!(fake.count("pass:on"), 0);
        fake.0.borrow_mut().live.ts = TsWord::On;
        run_for(&fake, &mut e, 60);
        assert_eq!(fake.hotspot(), TsWord::On);
        assert_eq!(fake.fwd().hotspot, Some(true));
        assert_eq!(fake.fwd().uplink, Some(true));
    }

    /// The change to the tunnel never came, and nothing else can be done: the hotspot that shares its own
    /// connection is left alone after one try.
    #[test]
    fn a_change_that_never_came_is_not_taken_back_for_ever() {
        let (fake, mut e, shared) = in_place(false);
        e.to_tunnel = true;
        e.not_followed = NOT_FOLLOWED;
        fake.0.borrow_mut().live.fwd = Fwd {
            tunnel: Some(false),
            uplink: Some(true),
            hotspot: Some(true),
        };
        for _ in 0..20 {
            fake.queue_stop(Step::nothing_happens(status(1)));
        }
        switch(&mut e, false);
        assert_eq!(view(&shared), (Phase::Stuck, None));
        run_for(&fake, &mut e, 60);
        assert_eq!(view(&shared), (Phase::Off, None));
        assert_eq!(fake.count("stop"), 1);
        assert_eq!(fake.stored_stage(), None);
        assert_eq!(fake.hotspot(), TsWord::On);
    }

    /// The core goes while Windows is still at the change. That is no reason for a restart, and a change
    /// that is only on its way is taken back too: it would leave the devices with a tunnel that is no more.
    #[test]
    fn a_change_that_the_core_does_not_live_to_see_is_taken_back() {
        for comes in [false, true] {
            let what = format!("the change comes: {comes}");
            let fake = Fake::new();
            fake.follows_in_place();
            fake.0.borrow_mut().on_call = Some(Box::new(move |world, call| match call {
                "point:tunnel" => {
                    world.points.push_front(if comes {
                        Step::at_once(ok(20)).flags_follow(secs(5))
                    } else {
                        Step::nothing_happens(ok(20))
                    });
                    world.core_ends();
                }
                // Windows does one thing after another.
                "point:ordinary" => world.due.clear(),
                _ => {}
            }));
            let (mut e, shared) = engine(&fake);
            share(&fake, &mut e);
            assert_eq!(view(&shared), (Phase::Waiting, None), "{what}");
            assert_eq!(fake.count("point:tunnel"), 1, "{what}");
            assert_eq!(fake.count("point:ordinary"), 1, "{what}");
            fake.advance(secs(10));
            fake.clone().live();
            given_back_in_place(&fake, &what);
            // However often that comes, it says nothing about this Windows: the hotspot stays on after it too.
            let mut next = |fake: &Fake| {
                fake.set_vpn(vpn(VpnStatus::Reconnecting));
                ticks(fake, &mut e, 1);
                fake.new_core(false);
                fake.set_vpn(connected());
                ticks(fake, &mut e, 10);
            };
            for _ in 0..3 {
                next(&fake);
            }
            assert_eq!(fake.count("point:tunnel"), 4, "{what}");
            fake.0.borrow_mut().on_call = None;
            next(&fake);
            assert_eq!(view(&shared), (Phase::On, None), "{what}");
            never_restarted(&fake, &what);
        }
    }

    mod days;
}
