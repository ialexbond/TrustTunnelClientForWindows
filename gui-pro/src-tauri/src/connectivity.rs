use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Emitter;
use tauri::Manager;
use tokio::sync::Notify;

use crate::commands::vpn::VpnStatus;
use crate::logging::log_app;

/// Who drives the recovery of a lost connection, one at a time (CR-02): the generation of the
/// session it belongs to plus one, or 0 for nobody.
///
/// The generation is part of it because an owner may still be asleep between two looks when the
/// user has disconnected and connected anew. A bare flag made that sleeper the owner of the new
/// session too: when its core ended, the report of that was left to somebody who only found out
/// on waking that the session was no longer his, and «Подключение» stood for ever.
#[derive(Default)]
pub struct RecoveryOwner(AtomicU64);

impl RecoveryOwner {
    /// Does somebody drive the recovery of this very session?
    pub(crate) fn is_live(&self, generation: u64) -> bool {
        self.0.load(Ordering::SeqCst) == generation + 1
    }
}

/// CR-02 single-supervisor guard. Takes `reconnect_in_progress` on `claim`
/// and frees it on Drop, so the slot is free again on EVERY supervisor exit path
/// (Recovered / Aborted / GaveUp, and the GaveUp-suppression early return) without
/// having to thread a manual clear through each branch. Mirrors the RAII pattern of
/// `OwnedJobHandle`: the Drop side-effect is the whole point.
struct ReconnectInProgressGuard {
    owner: Arc<RecoveryOwner>,
    mark: u64,
}

impl ReconnectInProgressGuard {
    /// ATOMICALLY claim the supervisor slot (CR-02). Uses `compare_exchange(false→true)`
    /// so two concurrent starters can NEVER both win: the trigger sites (the sidecar
    /// Terminated arm, the connectivity-loss path, the recovery flow) each check the flag
    /// then spawn, and the previous blind `store(true)` left a check-then-set TOCTOU
    /// where both could read `false`, both store `true`, and TWO supervisors raced (both
    /// respawning, each killing the other's child) — exactly the «застряло на Подключено»
    /// / phantom-reconnect class of bug. Only the actor that takes
    /// the slot gets the guard; the loser receives `None` and backs off. `Drop`
    /// releases the slot so a genuine NEW drop after this owner finishes starts fresh.
    ///
    /// An owner from an older session has nothing left to drive and is replaced.
    fn try_claim(owner: Arc<RecoveryOwner>, generation: u64) -> Option<Self> {
        let mark = generation + 1;
        owner
            .0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                (held < mark).then_some(mark)
            })
            .ok()?;
        Some(ReconnectInProgressGuard { owner, mark })
    }
}

impl Drop for ReconnectInProgressGuard {
    fn drop(&mut self) {
        // Release the slot so a genuine NEW drop (after this supervisor finished)
        // can start a fresh supervisor. Only the own mark: a newer session may have taken over.
        let _ = self
            .owner
            .0
            .compare_exchange(self.mark, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

// IN-03: recovery timing promoted from inline literals to named consts so the
// rationale in the comments and the actual value can never drift apart.
//
// 02-07 (UAT Gap #1, tests 6/7/8): the OLD cadence (POLL=20s × MAX_FAILURES=4)
// gave an ~80s sleep floor before a drop could even be declared, plus ~15-60s of
// per-check timeouts — a ~95-140s "phantom connected" window. The cadence is now
// tightened. NOTE (F21, 14-UAT round 2 — accuracy fix, no behavior change): the
// often-quoted "~10-15s" is only the SLEEP-CADENCE FLOOR (POLL 4s × MAX_FAILURES
// 3 ≈ 12s). The REAL end-to-end declaration window adds a ~3s `check_tunnel_alive`
// probe to EACH failing iteration plus the final reason-gate probe → ~20-25s worst
// case (matches the observed «поздно ловит обрыв»). Still collapses the old
// ~80-140s floor and is handed to the reconnect supervisor. The probe was ALSO
// retargeted from the local gateway to the
// TUNNEL/SERVER path (see `check_tunnel_alive`), so a server-silent drop (LAN up,
// server dead) is caught at the same speed as an Ethernet unplug — the old
// gateway probe stayed "online" when only the server died.
/// How often the monitor checks tunnel liveness while VPN is connected.
/// 4s × MAX_FAILURES gives an offline SLEEP floor of ~12s of cadence; the REAL
/// end-to-end declaration window is ~20-25s once the ~3s per-iteration
/// `check_tunnel_alive` probe + the reason-gate probe are counted (F21, round 2) —
/// still collapsing the old ~80-140s floor (UAT Gap #1).
const POLL_INTERVAL_SECS: u64 = 4;
/// Consecutive failed tunnel probes before declaring the tunnel down (~12-15s).
/// Requiring N>1 failures (not a single miss) tolerates one transient probe miss
/// under heavy load so a busy-but-healthy tunnel is never false-killed (T-07-01).
const MAX_FAILURES: u32 = 3;
/// Per-probe timeout for the active tunnel-path liveness check. Tight (a few
/// seconds) so a dead tunnel is noticed quickly, but generous enough that a
/// single slow round-trip under load is not mistaken for a death — the
/// MAX_FAILURES counter, not a single timeout, is what declares offline.
const TUNNEL_PROBE_TIMEOUT_SECS: u64 = 3;

// G-36-2: the fast traffic check of a fresh HTTP/3 session.
//
// An HTTP/3 session can pass the delay-green gate's first small exchange, show «Подключено», and
// then stop passing traffic. With the default cadence above the loss is declared only after the
// skipped first cycle plus three failed probes (about 28 s), and the card claims a working tunnel
// the whole time. For the first HTTP3_FRESH_WINDOW_SECS after the gate's own traffic confirmation
// the monitor therefore polls every second, gives each probe 2 s and declares the loss after two
// failed probes: the loss is declared about 6 s after the confirmation, and the D-07 HTTP/2 step
// follows at once. The window is armed by the confirmation, not by the connect, so the Kill Switch
// warm-up rule (FIX-D) still protects a session whose traffic was never confirmed.
//
// The fast check judges with the same lenient probe that proved the tunnel at the gate
// (`probe_traffic_once`: any completed HTTPS exchange, DNS-free). The strict liveness probe needs a
// 2xx/204 and three hostnames, so a healthy session whose DNS proxy is still restarting with the
// new system DNS servers (the reason the default cadence skips its first cycle) would fail it
// twice and be declared lost.
//
// Accepted risk: a healthy HTTP/3 session that misses two fast probes in its first seconds moves
// to HTTP/2 until the next manual connect (D-09); the log says why.
/// How long after the traffic confirmation an HTTP/3 session is checked with the fast cadence.
const HTTP3_FRESH_WINDOW_SECS: u64 = 12;
/// Poll interval of the fast check, and of the wait for the Connected edge of an HTTP/3 connect.
const FRESH_POLL_INTERVAL_MS: u64 = 1000;
/// Per-probe timeout of the fast check.
const FRESH_PROBE_TIMEOUT_SECS: u64 = 2;
/// Failed probes in a row that declare the loss during the fast check.
const FRESH_MAX_FAILURES: u32 = 2;

/// How the monitor loop paces and judges one iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorCadence {
    /// Sleep before the iteration.
    pub(crate) poll: Duration,
    /// Timeout of the liveness probe.
    pub(crate) probe_timeout: Duration,
    /// Consecutive failed probes that declare the loss.
    pub(crate) max_failures: u32,
    /// Skip the first check cycle after a connect (the DNS proxy is still restarting).
    pub(crate) skip_first_cycle: bool,
    /// The loss may be declared without the FIX-D warm-up rule: the gate itself confirmed traffic.
    pub(crate) armed_by_confirmation: bool,
}

impl MonitorCadence {
    const DEFAULT: MonitorCadence = MonitorCadence {
        poll: Duration::from_secs(POLL_INTERVAL_SECS),
        probe_timeout: Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS),
        max_failures: MAX_FAILURES,
        skip_first_cycle: true,
        armed_by_confirmation: false,
    };
}

/// Pure choice of the cadence of one iteration (G-36-2). `http3_spawn` is true when the live core
/// was spawned on HTTP/3; `connected` is the monitor's own view of the status; `since_confirmed`
/// is the time since the gate confirmed traffic (`None` when it never did for this core). Only an
/// HTTP/3 session that is connected and inside its fresh window gets the fast check; every other
/// session keeps the default cadence, threshold and first-cycle skip.
pub(crate) fn monitor_cadence(
    http3_spawn: bool,
    connected: bool,
    since_confirmed: Option<Duration>,
) -> MonitorCadence {
    if !http3_spawn {
        return MonitorCadence::DEFAULT;
    }
    let fast_poll = Duration::from_millis(FRESH_POLL_INTERVAL_MS);
    if !connected {
        // Notice the Connected edge of an HTTP/3 connect within a second.
        return MonitorCadence {
            poll: fast_poll,
            ..MonitorCadence::DEFAULT
        };
    }
    match since_confirmed {
        Some(age) if age < Duration::from_secs(HTTP3_FRESH_WINDOW_SECS) => MonitorCadence {
            poll: fast_poll,
            probe_timeout: Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS),
            max_failures: FRESH_MAX_FAILURES,
            skip_first_cycle: false,
            armed_by_confirmation: true,
        },
        _ => MonitorCadence::DEFAULT,
    }
}

/// Which liveness probe judges one monitor iteration, with its per-request budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LivenessProbe {
    /// The ongoing rule: a 2xx/204 answer from a live upstream (`check_tunnel_alive_within`).
    Strict(Duration),
    /// The same rule for a session that answered last time (`ask_healthy_tunnel`).
    Healthy(Duration),
    /// The gate's rule: any completed HTTPS exchange, DNS-free (`probe_traffic_once`).
    Lenient(Duration),
}

/// Pure choice of the probe of one iteration. A cadence armed by the gate's own traffic
/// confirmation skips the first-cycle wait, so it must not ask more of the path than the gate did.
pub(crate) fn liveness_probe_for(cadence: &MonitorCadence) -> LivenessProbe {
    if cadence.armed_by_confirmation {
        LivenessProbe::Lenient(cadence.probe_timeout)
    } else {
        LivenessProbe::Strict(cadence.probe_timeout)
    }
}

async fn run_liveness_probe(probe: LivenessProbe) -> ProbeReport {
    match probe {
        LivenessProbe::Strict(timeout) => check_tunnel_alive_within(timeout).await,
        LivenessProbe::Healthy(timeout) => ask_healthy_tunnel(timeout).await,
        LivenessProbe::Lenient(timeout) => ProbeReport::lenient(probe_traffic_once(timeout).await),
    }
}

/// Pure read of the session facts the cadence needs: whether the live core was spawned on HTTP/3,
/// and how long ago the gate confirmed its traffic.
fn http3_state_of(
    ctx: &crate::session_override::SessionContext,
    now: Instant,
) -> (bool, Option<Duration>) {
    let http3 = ctx
        .facts
        .as_ref()
        .is_some_and(|f| f.protocol == crate::session_override::ProfileProtocol::Http3);
    let since = ctx
        .traffic_confirmed_at
        .map(|t| now.saturating_duration_since(t));
    (http3, since)
}

/// How long the newest core has been reporting recovery, from its stamp.
fn recovering_for_of(
    ctx: &crate::session_override::SessionContext,
    now: Instant,
) -> Option<Duration> {
    ctx.core_recovering_since
        .map(|t| now.saturating_duration_since(t))
}

/// Owner check V1: how long the newest core has been recovering on any protocol, from the stamp
/// that only the core's CONNECTED line and a new core clear.
fn down_for_of(ctx: &crate::session_override::SessionContext, now: Instant) -> Option<Duration> {
    ctx.core_down_since
        .map(|t| now.saturating_duration_since(t))
}

/// The session facts one monitor iteration needs, read under one short lock of the context and
/// held across no await.
struct SessionView {
    /// The live core was spawned on HTTP/3.
    http3_spawn: bool,
    /// Age of the gate's traffic confirmation.
    since_confirmed: Option<Duration>,
    /// How long the core has been reporting recovery since the last kept session (G-36-2).
    recovering_for: Option<Duration>,
    /// How long the core has been recovering without connecting again (owner check V1).
    down_for: Option<Duration>,
}

/// All empty when the app state is not there.
fn read_session_view(app: &tauri::AppHandle) -> SessionView {
    match app.try_state::<crate::commands::AppState>() {
        Some(state) => {
            let ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let (http3_spawn, since_confirmed) = http3_state_of(&ctx, now);
            SessionView {
                http3_spawn,
                since_confirmed,
                recovering_for: recovering_for_of(&ctx, now),
                down_for: down_for_of(&ctx, now),
            }
        }
        None => SessionView {
            http3_spawn: false,
            since_confirmed: None,
            recovering_for: None,
            down_for: None,
        },
    }
}

// G-36-2: the core's own recovery is an immediate signal on an HTTP/3 session.
//
// The sidecar reader sees the core report that it lost its endpoint and is recovering. If the core
// is still recovering after CORE_RECOVERY_GRACE_SECS the monitor takes ONE fast traffic probe (the
// lenient one the delay-green gate uses) before it declares anything: the core also enters
// recovery on a plain network change (sleep resume, Wi-Fi roam, a virtual adapter appearing) while
// the session still carries traffic, and its re-handshake can take longer than the grace. A
// passing probe ends the episode and keeps the session; a failing one declares the tunnel loss at
// once and the D-07 HTTP/2 step starts. An honored adapter-event wake ends the episode too, so
// FIX-B keeps owning network changes. The card is deliberately not flipped at the first recovery
// line: a core that recovers by itself within about a second would otherwise show
// «Переподключение» and then a second «Подключено» plate every time, which is the second-
// notification symptom of G-36-2 itself. Budget: the grace, the probe (FRESH_PROBE_TIMEOUT_SECS),
// then the unchanged graceful stop of the old core (up to about 5 s), then the HTTP/2 connect.
/// How long a recovering HTTP/3 core is given to come back before the tunnel loss is declared.
const CORE_RECOVERY_GRACE_SECS: u64 = 2;

// Owner check V1 (2026-11-14): the VPN server was stopped on an HTTP/2 session and the core spent
// 92 s in recovery while the app showed nothing and «Авто-режим» never moved to another server. The
// liveness probes kept passing: one endpoint (Yandex DoH) is in the Russian direct list, so the core
// sent it outside the tunnel and it answered. The core's own report is the ground truth here: a core
// that keeps recovering for CORE_DOWN_LOSS_SECS without reaching CONNECTED has no tunnel, whatever a
// probe says, and the loss is declared without a probe. A plain network change ends in a few seconds.
/// How long a core may keep recovering, on any protocol, before the tunnel loss is declared.
const CORE_DOWN_LOSS_SECS: u64 = 15;

/// What the core's own recovery means for the monitor right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoreRecovery {
    /// Nothing to do: no recovery reported.
    Idle,
    /// Still inside a grace; check again after this long.
    Wait(Duration),
    /// The HTTP/3 core stayed in recovery past its short grace: one lenient probe decides.
    DeclareLoss,
    /// The core kept recovering for CORE_DOWN_LOSS_SECS without connecting: the tunnel is lost,
    /// no probe asked (owner check V1).
    Stuck,
}

/// Pure verdict on the core's recovery. `recovering_for` is the G-36-2 episode of an HTTP/3 spawn
/// (ended when a probe keeps the session); `down_for` runs on every protocol until the core
/// connects again.
pub(crate) fn core_recovery_verdict(
    http3_spawn: bool,
    recovering_for: Option<Duration>,
    down_for: Option<Duration>,
) -> CoreRecovery {
    let stuck = Duration::from_secs(CORE_DOWN_LOSS_SECS);
    if down_for.is_some_and(|down| down >= stuck) {
        return CoreRecovery::Stuck;
    }
    let grace = Duration::from_secs(CORE_RECOVERY_GRACE_SECS);
    match (http3_spawn, recovering_for) {
        (true, Some(age)) if age >= grace => CoreRecovery::DeclareLoss,
        (true, Some(age)) => CoreRecovery::Wait(grace - age),
        _ => match down_for {
            Some(down) => CoreRecovery::Wait(stuck - down),
            None => CoreRecovery::Idle,
        },
    }
}

/// True while the long-recovery stamp, read now, is still at least CORE_DOWN_LOSS_SECS old.
fn core_still_stuck(down_for: Option<Duration>) -> bool {
    down_for.is_some_and(|down| down >= Duration::from_secs(CORE_DOWN_LOSS_SECS))
}

/// How long until a core that has been recovering for `down_for` counts as lost; None once it does.
fn until_core_stuck(down_for: Duration) -> Option<Duration> {
    Duration::from_secs(CORE_DOWN_LOSS_SECS)
        .checked_sub(down_for)
        .filter(|left| !left.is_zero())
}

/// CORE-BYPASS-WINDOW-01: `work`, given up with None at the moment the core counts as lost. The core
/// holds back what belongs into the tunnel for `BREAK_WINDOW_MS` only, so no probe may keep the
/// declaration waiting; nor has it anything to say about a core that is stuck.
async fn unless_core_stuck<T>(
    down_for: impl Fn() -> Option<Duration>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let stuck = async {
        // A core that starts to recover meanwhile cannot get there in less than the whole time.
        while let Some(left) = until_core_stuck(down_for().unwrap_or_default()) {
            tokio::time::sleep(left).await;
        }
    };
    tokio::select! {
        biased;
        done = work => Some(done),
        () = stuck => None,
    }
}

/// Restart both recovery clocks at a resume from suspend: an `Instant` runs on through the sleep.
fn restart_core_recovery_clocks(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::session_override::restart_recovery_clocks(&mut ctx, Instant::now());
    }
}

/// Owner check V1: end the long-recovery episode once its loss is declared, so a handoff that does
/// not take over cannot declare it again on every iteration. A core that is still recovering
/// stamps a new episode with its next recovery line.
fn end_core_down_episode(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::session_override::note_core_up(&mut ctx);
    }
}

/// What the traffic probe taken at the end of the recovery grace decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoreMarkOutcome {
    /// Traffic still flows: the core's recovery is not a tunnel loss, the session is kept.
    KeepSession,
    /// The probe failed too: the tunnel is lost.
    DeclareLoss,
}

/// Pure decision at the end of the grace: only a failing probe turns the core's recovery report
/// into a tunnel loss.
pub(crate) fn core_mark_outcome(probe_passed: bool) -> CoreMarkOutcome {
    if probe_passed {
        CoreMarkOutcome::KeepSession
    } else {
        CoreMarkOutcome::DeclareLoss
    }
}

// D-16: a tunnel that is receiving data is not a lost tunnel.
//
// On 2026-10-27 the app declared tunnel-lost and moved to HTTP/2 while the tunnel was receiving
// 3.5 MB/s: a full line delayed the probe answers past their timeout, so every probe "failed" on a
// session that was working. The false loss also wrote a false "HTTP/3 is throttled" record. The
// bytes the core writes into the app's own tunnel adapter tell the two cases apart: a probe that
// fails in an interval that brought at least BUSY_IN_BYTES_FLOOR inbound is a slow answer on a busy
// line, not a dead path, and is not counted.
//
// Why a floor and not "any bytes": a failed probe still moves a few KiB (the handshake, a reset),
// and a throttled HTTP/3 that trickles a few KiB per interval must keep counting its failures so the
// D-01 case still falls back to HTTP/2 and writes its record.
//
// Why a time cap after all (37.2 D-01, D-03, D-20): the 37.1 clarification feared that a cap would
// bring the false loss back on a long download. A field outage showed the other side: a dead path
// that still trickles bytes (every interval brought 16 KiB for 55 minutes) was never declared, since
// every one of its 420 failed probes was ignored. A run of failed probes is now bounded by
// BUSY_RUN_CAP, counted from its first failed probe and ended only by a passed probe. The cap does
// not look at bytes. A rare needless switch during a very heavy download is the accepted price
// (D-03); what keeps a slow healthy line from reaching the cap is that every probe of an open busy
// run gets the full probe time (D-20). A relay chain whose exit is away passes almost nothing back,
// so it never looks busy (E-13).
/// Inbound bytes on the own tunnel adapter, per probe interval, that mark a failed probe as a
/// busy line instead of a lost tunnel.
pub(crate) const BUSY_IN_BYTES_FLOOR: u64 = 16 * 1024;

/// Pure rule: does a failed probe count toward a drop? `prev` and `now` are the adapter's inbound
/// byte counter at the previous and at this probe. It does not count only when both are known and
/// at least `floor` bytes arrived in between. An unknown counter, or one that went backwards (the
/// adapter was re-created), counts exactly as before the rule existed.
pub(crate) fn probe_failure_counts(prev: Option<u64>, now: Option<u64>, floor: u64) -> bool {
    match (prev, now) {
        (Some(prev), Some(now)) if now >= prev => now - prev < floor,
        _ => true,
    }
}

/// D-01: how long a run of failed probes may last before the loss is declared, whatever the bytes
/// say. The run starts at its first failed probe, counted or ignored, and only a passed probe ends it.
pub(crate) const BUSY_RUN_CAP: Duration = Duration::from_secs(60);

/// D-18: the anchor of the current run of failed probes. The first failed probe stamps the instant
/// its probe started; every later failure keeps the stamp, counted or ignored; a passed probe clears
/// it. Kept apart from the counted streak on purpose: the FIX-B adapter-wake reset zeroes the streak
/// and must never move this anchor, or churn on the adapters would restart the cap.
pub(crate) fn run_since_after(
    prev: Option<Instant>,
    passed: bool,
    probe_started: Instant,
) -> Option<Instant> {
    if passed {
        None
    } else {
        prev.or(Some(probe_started))
    }
}

/// D-01: has the run of failed probes lasted the cap? Looks at the clock only, never at bytes.
pub(crate) fn busy_cap_reached(run_since: Option<Instant>, now: Instant) -> bool {
    run_since.is_some_and(|since| now.saturating_duration_since(since) >= BUSY_RUN_CAP)
}

/// D-20: the probe time of an open busy run. Every probe of a run that already holds an ignored
/// failure waits this long, so a slow answer on a full line ends the run instead of feeding it.
pub(crate) const BUSY_RUN_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// D-20: the probe budget of one normal-cadence iteration. It takes no clock and no run age on
/// purpose: every probe of an open busy run gets the full budget, and the cap waits for the probe,
/// never the other way round. A probe is never shortened to fit the time left before the cap.
pub(crate) fn busy_probe_budget(base: Duration, run_has_ignored: bool) -> Duration {
    if run_has_ignored {
        BUSY_RUN_PROBE_TIMEOUT.max(base)
    } else {
        base
    }
}

/// D-20: may this failed probe trigger the cap? A busy failure judged with a shorter probe proves
/// nothing about a slow line; the next full-budget probe decides. A counted failure (a quiet line,
/// D-04) needs no longer probe.
pub(crate) fn cap_probe_qualifies(ignored: bool, budget: Duration) -> bool {
    !ignored || budget >= BUSY_RUN_PROBE_TIMEOUT
}

/// DD-13: the one declaration condition. The streak and the cap are equals behind the same two
/// gates (the tunnel was online; the Kill Switch warm-up is over or the session is armed by
/// confirmation); the core's own recovery mark declares on its own.
pub(crate) fn declare_now(
    streak_hit: bool,
    cap_hit: bool,
    was_online: bool,
    loss_armed: bool,
    armed_by_confirmation: bool,
    core_loss: bool,
) -> bool {
    ((streak_hit || cap_hit) && was_online && (loss_armed || armed_by_confirmation)) || core_loss
}

/// D-20: the WARN line of a cap declaration. It states its own facts and never the streak phrase,
/// because the streak did not decide this one. `dns` is the last class of the run's DNS checks
/// (D-02), or none when no check ran.
pub(crate) fn cap_declaration_line(
    run: Duration,
    counted: u32,
    ignored: u32,
    bytes: Option<u64>,
    dns: Option<crate::tunnel_dns::DnsCheck>,
) -> String {
    let bytes = bytes.map_or_else(|| "unknown".to_string(), |b| b.to_string());
    let dns = dns.map_or_else(
        || "dns not run".to_string(),
        |c| format!("dns {}", c.as_text()),
    );
    format!(
        "[connectivity] Declaring offline: probes failed for {} s while data still arrived (D-01): counted {counted}, ignored {ignored}, interval bytes {bytes}, {dns}",
        run.as_secs()
    )
}

/// DD-02: what a kept session (G-36-2 mark) means for the run of failed probes. A passed probe is
/// online. A failed one on a busy interval keeps the session but is an ignored failure, so the run
/// anchor and the cap keep running instead of being cleared by a false "online".
pub(crate) fn mark_keep_result(alive: bool) -> (bool, bool) {
    (alive, !alive)
}

/// DIAG-02: the interval bytes of a log line; "unknown" when a counter could not be read.
pub(crate) fn interval_bytes_text(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unknown".to_string(), |b| b.to_string())
}

/// DIAG-02 / D-04: the INFO line of one counted failed probe. Numbers only, no endpoint or address.
pub(crate) fn counted_failure_line(count: u32, max: u32, bytes: Option<u64>) -> String {
    format!(
        "[connectivity] probe failed ({count}/{max}), interval bytes {}",
        interval_bytes_text(bytes)
    )
}

/// What the busy-tunnel gate says about one failed probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusyVerdict {
    /// Count the failure as before.
    Count,
    /// The tunnel is receiving data: do not count it. `log` is true for the first ignored failure
    /// of an episode, so the log gets one line per busy episode and not one per probe.
    Ignore { log: bool },
}

/// D-16 (LC-10): what one failed tunnel probe does to the streak of counted failures. A failure on
/// a busy tunnel is not counted, and it does not erase the failures counted before it either: only
/// a passed probe (handled where the probe passes) ends a streak. Otherwise a throttled HTTP/3
/// that passes bursts alternates quiet and busy intervals, the streak reads 1, 0, 1, 0 and never
/// reaches the limit, though most probes fail.
pub(crate) fn next_failure_count(count: u32, busy_ignored: bool) -> u32 {
    if busy_ignored {
        count
    } else {
        count.saturating_add(1)
    }
}

/// D-02: what the DNS check says about a failed probe on a busy line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DnsDecision {
    /// The failure stays ignored (until the D-01 cap).
    KeepIgnored,
    /// The failure counts like any other.
    Count,
}

/// D-02: a failed check counts the probe; a passed one, a check that did not run and a probe where
/// the check is not trusted keep it ignored.
pub(crate) fn dns_decision(
    eligible: bool,
    check: Option<crate::tunnel_dns::DnsCheck>,
) -> DnsDecision {
    match check {
        Some(c) if eligible && !crate::tunnel_dns::passes(c) => DnsDecision::Count,
        _ => DnsDecision::KeepIgnored,
    }
}

/// D-19 / DD-05 / Pitfall 1: where the DNS check is trusted. Not in the fresh HTTP/3 cadence (DD-05:
/// that window judges with a DNS-free probe while the core's DNS proxy restarts), not before the
/// first passed probe of the session (warm-up), and not while the core reports recovery (Pitfall 1:
/// with Kill Switch off the handler then answers from the system DNS proxy, a false pass).
pub(crate) fn dns_check_eligible(
    armed_by_confirmation: bool,
    first_probe_success: bool,
    recovering: bool,
) -> bool {
    !armed_by_confirmation && first_probe_success && !recovering
}

/// D-19: the INFO line of one check. A fixed class word only, never the name or the address.
pub(crate) fn dns_line(check: crate::tunnel_dns::DnsCheck) -> String {
    format!(
        "[connectivity] busy-line DNS check: {} (D-02)",
        check.as_text()
    )
}

/// LC-04: when the current failure STREAK began. The first counted failure stamps the instant its
/// probe started; an ignored failure (D-16) keeps the stamp as it is, like the count; a passed probe
/// clears it. This is the streak's stamp only. 37.2 DET-03: the gone time of a drop starts earlier,
/// at the first failed probe of the whole run (`failed_run_since`, counted or ignored), and every
/// opener passes that anchor in through `first_symptom`; the stamp is one of the symptoms it
/// weighs.
pub(crate) fn first_failure_after(
    previous: Option<Instant>,
    passed: bool,
    counted: bool,
    probe_started: Instant,
) -> Option<Instant> {
    if passed {
        None
    } else if counted {
        previous.or(Some(probe_started))
    } else {
        previous
    }
}

/// LC-04: the earliest of the symptoms a declaration knows about; `None` when it knows none. 37.2
/// DET-03: the symptoms include the first failed probe of the run, counted or ignored.
pub(crate) fn first_symptom(symptoms: &[Option<Instant>]) -> Option<Instant> {
    symptoms.iter().flatten().min().copied()
}

/// Inbound bytes between two counter reads; `None` when either is unknown or the counter went
/// backwards (the adapter was re-created).
fn interval_delta(prev: Option<u64>, now: Option<u64>) -> Option<u64> {
    match (prev, now) {
        (Some(prev), Some(now)) if now >= prev => Some(now - prev),
        _ => None,
    }
}

/// The monitor's memory for D-16: the counter at the previous probe. Holds no clock on purpose; the
/// verdict depends only on the bytes of the interval before the failed probe.
#[derive(Default)]
pub(crate) struct BusyGate {
    /// The inbound counter taken after the previous probe; `None` when it could not be read.
    last_in: Option<u64>,
    /// An ignored failure of the current episode was already logged.
    logged: bool,
    /// Interface index of the own tunnel adapter, kept between reads.
    index: Option<u32>,
    /// Inbound bytes of the interval the last probe was judged on (bytes only, no clock).
    last_delta: Option<u64>,
}

impl BusyGate {
    /// Read the own tunnel's inbound counter now.
    pub(crate) fn sample(&mut self) -> Option<u64> {
        crate::net_egress::own_tunnel_in_octets(&mut self.index)
    }

    /// Take this sample as the start of the next interval without judging anything.
    pub(crate) fn set_baseline(&mut self, sample: Option<u64>) {
        self.last_in = sample;
    }

    /// A probe passed: the episode ends and the sample is the next baseline.
    pub(crate) fn on_passed_probe(&mut self, sample: Option<u64>) {
        self.last_delta = interval_delta(self.last_in, sample);
        self.last_in = sample;
        self.logged = false;
    }

    /// A probe failed: judge it against the bytes since the previous probe. The sample becomes
    /// the next baseline whatever the verdict.
    pub(crate) fn on_failed_probe(&mut self, sample: Option<u64>) -> BusyVerdict {
        let counts = probe_failure_counts(self.last_in, sample, BUSY_IN_BYTES_FLOOR);
        self.last_delta = interval_delta(self.last_in, sample);
        self.last_in = sample;
        if counts {
            self.logged = false;
            BusyVerdict::Count
        } else {
            let log = !self.logged;
            self.logged = true;
            BusyVerdict::Ignore { log }
        }
    }

    /// The DNS check counted a probe this gate had ignored (IN-01): the failure is a counted one
    /// like a `Count` verdict, so the episode's «not counted» line, which was never written for
    /// it, stays available.
    pub(crate) fn on_dns_counted(&mut self) {
        self.logged = false;
    }

    /// Inbound bytes of the interval the last probe was judged on; `None` when unknown.
    pub(crate) fn last_interval_bytes(&self) -> Option<u64> {
        self.last_delta
    }

    /// One call for either probe result: a pass is never ignored, a failure is judged.
    pub(crate) fn on_probe(&mut self, passed: bool, sample: Option<u64>) -> BusyVerdict {
        if passed {
            self.on_passed_probe(sample);
            BusyVerdict::Count
        } else {
            self.on_failed_probe(sample)
        }
    }
}

/// Pure decision of the mark probe with the busy-tunnel rule (D-16): a failed lenient probe taken
/// while the tunnel is receiving data keeps the session, like a passing probe does; only a failed
/// probe on a tunnel that is not receiving at least the floor turns the core's recovery report into
/// a tunnel loss.
pub(crate) fn core_mark_decision(probe_passed: bool, busy: BusyVerdict) -> CoreMarkOutcome {
    match busy {
        BusyVerdict::Ignore { .. } => CoreMarkOutcome::KeepSession,
        BusyVerdict::Count => core_mark_outcome(probe_passed),
    }
}

/// End the current core recovery episode: the stamp is cleared, so a later recovery line starts a
/// new grace. Used when the session is kept, when the loss is consumed and on an adapter event.
fn end_core_recovery_episode(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::session_override::note_core_connected(&mut ctx);
    }
}

/// The process-wide wake of the monitor for core-state changes. Separate from the interface-change
/// wake: it must not trigger that wake's debounce or the failure reset.
fn core_state_wake() -> &'static Notify {
    static WAKE: std::sync::LazyLock<Notify> = std::sync::LazyLock::new(Notify::new);
    &WAKE
}

/// Wake the monitor now: the sidecar reader stamped a recovery episode, so the grace must be
/// timed from this moment and not from the end of the current poll sleep.
pub(crate) fn wake_monitor_for_core_state() {
    core_state_wake().notify_one();
}
/// Sleep/hibernate/resume re-baseline threshold (02-10, Tier-3). A monitor loop
/// iteration normally takes ~POLL_INTERVAL_SECS (plus a probe). If the wall-clock
/// gap measured AROUND the per-iteration sleep greatly exceeds that — the machine
/// was suspended and just resumed — acting on the now-stale deadlines is wrong:
/// without a re-baseline the monitor would either (a) hold a stale "connected" for
/// too long, or (b) burst-fail because probe deadlines elapsed while asleep. We treat
/// a gap past this many SECONDS as a resume. Set well above the normal worst-case
/// iteration (cadence + two ~3s probe timeouts ≈ 10s) so a merely slow probe is never
/// mistaken for a resume, but low enough to catch a real suspend (≥30s of sleep).
const RESUME_GAP_THRESHOLD_SECS: u64 = 30;

/// Pure resume detector: did the wall-clock gap across one monitor iteration exceed
/// the resume threshold (i.e. the machine slept)? Free of any clock/IO so the
/// classification is unit-testable. 02-10 (Tier-3).
fn is_resume_gap(gap: Duration) -> bool {
    gap >= Duration::from_secs(RESUME_GAP_THRESHOLD_SECS)
}

/// Notices a sleep of the PC that falls into a look of the monitor and not into the wait before it.
/// The questions of a look are over after some 20 s at the latest, so a longer one has slept. What
/// it saw before that says nothing any more, and a recovering core has had no time since the wake.
struct SleepWatch {
    look_began: Instant,
    slept_in_look: bool,
}

impl SleepWatch {
    fn new(now: Instant) -> Self {
        Self {
            look_began: now,
            slept_in_look: false,
        }
    }

    /// A look begins, or goes on after a wait that has no bound of its own.
    fn begin(&mut self, now: Instant) {
        self.look_began = now;
    }

    /// Has the PC slept since the look began? Then the look declares nothing.
    fn slept(&self, now: Instant) -> bool {
        is_resume_gap(now.saturating_duration_since(self.look_began))
    }

    /// The look is over. True when the next one has to come at once.
    fn end(&mut self, now: Instant) -> bool {
        self.slept_in_look |= self.slept(now);
        self.slept_in_look
    }

    /// Is this the first look after a sleep, be it in the last look or while it `waited` for this one?
    fn resumed(&mut self, waited: Duration) -> bool {
        std::mem::take(&mut self.slept_in_look) || is_resume_gap(waited)
    }
}

/// What the monitor does with a held core on one step (D-11a, E-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldMonitorStep {
    /// Nothing: the core is working, silent for too short a time, or not alive (the crash path
    /// owns a dead core).
    Wait,
    /// The core is alive and silent long enough: one traffic probe decides.
    Probe,
    /// Alive, silent and the probe failed, and the limiter allows it: restart the hold core.
    Restart,
    /// Stuck, but a hold core started less than the minimum interval ago.
    RateLimited,
}

/// The one decision of the held monitor, built only from the hold rules (`kill_switch_hold`): a
/// core is restarted only when it is alive, no state line came for the silence window and a probe
/// then failed, and never more often than the shared limiter allows. A dead server alone never
/// qualifies: its core logs a recovery line every few seconds, so its silence stays short (E-04).
/// `last_start` is `SessionContext.hold_core_started_at`, the same stamp the crash restart reads
/// (A2). `probe_failed` is `None` until the probe ran.
pub(crate) fn held_monitor_step(
    core_alive: bool,
    silence: Option<Duration>,
    probe_failed: Option<bool>,
    last_start: Option<Instant>,
    now: Instant,
) -> HeldMonitorStep {
    use crate::kill_switch_hold::{stuck_restart_allowed, stuck_verdict, StuckVerdict};
    if stuck_verdict(core_alive, silence, true) == StuckVerdict::NotStuck {
        return HeldMonitorStep::Wait;
    }
    match probe_failed {
        None => HeldMonitorStep::Probe,
        Some(false) => HeldMonitorStep::Wait,
        Some(true) if stuck_restart_allowed(last_start, now) => HeldMonitorStep::Restart,
        Some(true) => HeldMonitorStep::RateLimited,
    }
}

/// E-07: does a save of the profile end the hold? Only a held session whose saved file now has
/// Kill Switch off: the user turned the protection off on purpose and the closed internet is no
/// longer what the profile asks for. A save that keeps it on, an unreadable file and a session
/// that is not held change nothing.
pub(crate) fn saved_killswitch_off_releases(held: bool, saved_killswitch: Option<bool>) -> bool {
    held && saved_killswitch == Some(false)
}

/// The path of the SAVED profile the live session came from: `AppState.config_path`, which is the
/// real profile path and never a spawn copy (CR-01; the copy path lives only in
/// `PreparedSpawn.spawn_path`, and the reconnect door that `start_hold_core` uses commits the
/// requested path). Reading it is how the monitor sees a save that happens while held.
fn saved_profile_path(state: &crate::commands::AppState) -> Option<String> {
    state.config_path.lock().ok().and_then(|g| g.clone())
}

/// Windows changes its mind for a moment while an adapter comes up.
const NETWORK_SETTLES: Duration = Duration::from_secs(3);

/// The core takes the adapter it finds at its start and never looks again. After a change from the
/// Wi-Fi to a cable a hold core knocks on the old one for ever, and its recovery lines keep the
/// stuck rule quiet. So a change of the adapter is a reason of its own to start it again, at most
/// as often as the shared limiter allows (A2).
async fn hold_core_left_behind(state: &crate::commands::AppState, generation: u64) -> bool {
    let left_behind = || {
        let now = crate::net_egress::WaysOut::now();
        let ctx = state.session_context.lock();
        let ctx = ctx.unwrap_or_else(|e| e.into_inner());
        ctx.hold_core_ways_out.left_behind(&now)
            && crate::kill_switch_hold::stuck_restart_allowed(
                ctx.hold_core_started_at,
                Instant::now(),
            )
    };
    if !left_behind() {
        return false;
    }
    tokio::time::sleep(NETWORK_SETTLES).await;
    left_behind()
        && state.held.load(Ordering::SeqCst)
        && state.connection_generation.load(Ordering::SeqCst) == generation
}

/// Says when another VPN has an adapter of its own (16-08). Only reads and emits, and runs
/// off-thread: the monitor must not wait for it. The MONITORED variant reads the live status after
/// the scan (MINOR-2, 16-10): the user can disconnect meanwhile, and a banner about a second VPN
/// has no place on a disconnected app.
fn look_for_another_vpn(app: &tauri::AppHandle) {
    let app = app.clone();
    tokio::task::spawn_blocking(move || {
        crate::commands::vpn::emit_adapter_conflict_if_any_monitored(&app);
    });
}

/// One monitor step while the hold is up (R-02): the monitor declares nothing and starts no
/// supervisor, it only checks whether the hold core is stuck. A resume from suspend starts the
/// silence count again, so the first verdict after a wake needs a full window (E-07). Log lines
/// are fixed phrases (D-29).
async fn held_monitor_tick(app: &tauri::AppHandle, resumed: bool) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    if resumed {
        log_app(
            "INFO",
            "[hold] resume from suspend while held - the silence count starts again (E-07)",
        );
        crate::sidecar::restart_core_state_line_clock(Instant::now());
    }
    let generation = state.connection_generation.load(Ordering::SeqCst);
    // E-07: a save with Kill Switch off ends the hold within one poll, through the race-safe user
    // disconnect (it ends the hold before its status writes). The hold and the session are checked
    // again right before it, so a user action that landed meanwhile is never overridden.
    if let Some(path) = saved_profile_path(&state) {
        let saved = crate::commands::config::saved_profile_killswitch(&path);
        let held_now = state.held.load(Ordering::SeqCst);
        if saved_killswitch_off_releases(held_now, saved)
            && state.held.load(Ordering::SeqCst)
            && state.connection_generation.load(Ordering::SeqCst) == generation
        {
            log_app(
                "INFO",
                "[hold] the profile was saved with Kill Switch off - releasing the hold (E-07)",
            );
            crate::tray::tray_vpn_disconnect(app.clone());
            return;
        }
    }
    // Without a network nothing is judged: the core that runs holds the block, and a new one would
    // end at once.
    if !core_finds_a_way_out() {
        return;
    }
    let core_alive = state
        .sidecar_child
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    let left_behind = core_alive && hold_core_left_behind(&state, generation).await;
    let read_last_start = || {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hold_core_started_at
    };
    let now = Instant::now();
    let mut step = if left_behind {
        HeldMonitorStep::Restart
    } else {
        held_monitor_step(
            core_alive,
            crate::sidecar::core_state_line_silence(now),
            None,
            read_last_start(),
            now,
        )
    };
    if step == HeldMonitorStep::Probe {
        if check_tunnel_alive().await {
            // The tunnel carries traffic again: the core is not stuck.
            crate::sidecar::restart_core_state_line_clock(Instant::now());
            return;
        }
        // The probe takes seconds: a user release or a newer session inside it ends the hold, and
        // a respawn after that would open a block nobody asked for.
        if !state.held.load(Ordering::SeqCst)
            || state.connection_generation.load(Ordering::SeqCst) != generation
        {
            return;
        }
        let now = Instant::now();
        step = held_monitor_step(
            core_alive,
            crate::sidecar::core_state_line_silence(now),
            Some(true),
            read_last_start(),
            now,
        );
    }
    match step {
        HeldMonitorStep::Restart => {
            log_app(
                "INFO",
                if left_behind {
                    "[hold] the PC goes out through another adapter than the one the hold core was started on - restarting it on the same server (D-11a)"
                } else {
                    "[hold] core judged stuck: no state line for 180 s and the probe failed - restarting it on the same server (D-11a)"
                },
            );
            // start_hold_core stamps `hold_core_started_at` itself: this loop keeps no clock (A2).
            if start_hold_core(app, generation).await.is_err() {
                log_app("WARN", "[hold] stuck restart failed");
                // start_hold_core kills the stuck core before it spawns, so a failure leaves no core
                // behind a "closed" label and the traffic running direct. End the hold like the
                // crash restart does, unless a user release or a newer session already moved it.
                if state.held.load(Ordering::SeqCst)
                    && state.connection_generation.load(Ordering::SeqCst) == generation
                {
                    end_hold_with_error(app).await;
                }
            }
        }
        HeldMonitorStep::RateLimited => {
            log_app(
                "DEBUG",
                "[hold] core looks stuck but a hold core started recently - waiting (E-04)",
            );
        }
        HeldMonitorStep::Wait | HeldMonitorStep::Probe => {}
    }
}

/// WR-01 (02-14 review): minimum spacing between two EVENT-DRIVEN immediate
/// re-checks. The OS fires `interface_change_callback` for EVERY interface event —
/// including benign parameter-only changes (MTU/metric tweaks) and the burst a
/// flapping NIC / Wi-Fi roam / DHCP renew produces. Without a floor, each woken
/// re-check (up to ~9s of probing) is immediately followed by the next stored
/// notify permit, so the select's cadence sleep is bypassed back-to-back and the
/// monitor degenerates into a continuous probe loop for as long as the link flaps.
///
/// We coalesce: the FIRST wake of a burst is honored immediately (a genuine
/// link-down is still detected fast), but a subsequent wake arriving sooner than
/// this interval is absorbed — the normal poll cadence (POLL_INTERVAL_SECS) still
/// covers it. Kept well under RESUME_GAP_THRESHOLD_SECS so resume detection is
/// unaffected.
const EVENT_WAKE_MIN_INTERVAL_MS: u64 = 750;

/// Pure debounce decision for WR-01: given the moment a notify-driven wake arrived
/// (`now`) and when the last event-driven re-check was honored (`last`), should we
/// run an IMMEDIATE re-check now, or coalesce this wake into the normal cadence?
/// The first wake of a burst (`last == None`) is always honored. Free of any
/// clock/IO so the decision is unit-testable.
fn should_honor_event_wake(now: Instant, last: Option<Instant>) -> bool {
    match last {
        None => true,
        Some(prev) => now.duration_since(prev) >= Duration::from_millis(EVENT_WAKE_MIN_INTERVAL_MS),
    }
}

// ── 02-18 (STATUS-05 gap): fast LOCAL-uplink-loss short-circuit ──────────────
//
// IN-03: the flap-confirm window is promoted to named consts so the rationale and
// the actual values can never drift. The 02-14 event wake already runs the woken
// iteration ~immediately on a link-state change, but that iteration still had to
// fail `check_tunnel_alive()` MAX_FAILURES times (each a multi-endpoint HTTP probe
// with a TUNNEL_PROBE_TIMEOUT_SECS budget) before declaring offline — so a real
// uplink loss took ~1 minute, not real-time (user-reported). The fix is to check
// `find_physical_adapter()` FIRST (ipconfig enumeration — NO network I/O), which
// returns None INSTANTLY when no Up Ethernet/Wi-Fi adapter with a gateway exists,
// and which already excludes the VPN's own wintun adapter — so it is the instant,
// not-fooled "uplink gone" signal even while the tunnel is up.
//
// FLAP-SAFE (T-18-01): a Wi-Fi roam / DHCP renew can blip the adapter None for ~1s.
// We do NOT kill on a single transient — the loss is CONFIRMED by re-checking
// `find_physical_adapter()` UPLINK_CONFIRM_CHECKS times spaced UPLINK_CONFIRM_INTERVAL_MS
// apart (~1.5s total); if ANY re-check finds the adapter back, it was a flap → skip
// the short-circuit and fall through to the normal flow. A genuine disable/unplug
// stays None the whole window → confirmed offline in ~1-2s.
/// How many times the short-circuit re-checks the physical adapter before declaring
/// the uplink genuinely gone. >1 so a single transient blip (Wi-Fi roam / DHCP renew)
/// cannot false-kill (T-18-01).
const UPLINK_CONFIRM_CHECKS: u32 = 3;
/// Spacing between the flap-confirm re-checks. UPLINK_CONFIRM_CHECKS × this ≈ 1.5s of
/// confirmation — long enough that a brief roam recovers within the window, short
/// enough that a real disable/unplug is declared offline in ~1-2s. Kept well under
/// RESUME_GAP_THRESHOLD_SECS so a confirm pass is never mistaken for a suspend.
const UPLINK_CONFIRM_INTERVAL_MS: u64 = 500;

/// Pure decision for the flap-safe uplink-loss confirm (T-18-01): given the sequence
/// of "physical adapter present?" samples taken across the confirm window, is the
/// uplink CONFIRMED gone? It is gone only if EVERY sample was `false` (absent) and we
/// actually took at least one sample — if ANY sample saw the adapter back, it was a
/// transient flap and we must NOT declare offline. Free of any clock/IO so the
/// decision is unit-testable; the real "disable adapter ⇒ ~1-2s offline" is manual UAT.
fn uplink_loss_confirmed(adapter_present_samples: &[bool]) -> bool {
    !adapter_present_samples.is_empty() && adapter_present_samples.iter().all(|present| !present)
}

/// Pure decision for the WR-04 corroboration: once the physical adapter is CONFIRMED
/// absent over the flap window, we run ONE tunnel probe before killing the session.
/// We declare offline ONLY if the tunnel probe ALSO failed. If the probe SUCCEEDED the
/// adapter merely LOOKED gone — almost certainly a real NIC that
/// `find_physical_adapter()`'s description blacklist (wintun|vpn|virtual|tap-)
/// misclassified — and the tunnel is demonstrably alive, so we must NOT declare offline.
/// Free of any clock/IO so the decision is unit-testable; the real adapter enumeration
/// and HTTP probe are exercised in manual UAT.
fn should_declare_offline_after_corroboration(
    uplink_confirmed_gone: bool,
    tunnel_alive: bool,
) -> bool {
    uplink_confirmed_gone && !tunnel_alive
}

/// How often, during recovery, the monitor polls for the physical adapter.
const ADAPTER_POLL_INTERVAL_SECS: u64 = 5;
/// Give up waiting for the adapter after this many recovery polls
/// (ADAPTER_RECOVERY_TIMEOUT_CHECKS × ADAPTER_POLL_INTERVAL_SECS ≈ 5 minutes).
const ADAPTER_RECOVERY_TIMEOUT_CHECKS: u32 = 60;

/// 02-20 status-UX split: how many adapter polls the «Восстановление» (Recovering)
/// wait runs before giving up with `Error("recovery-timeout")` on an `internet-lost`
/// drop. On a LOCAL-NETWORK loss the monitor shows Recovering and WAITS for the
/// physical adapter (it does NOT burn the bounded reconnect attempts — there is
/// nothing to connect to yet); if the adapter is still gone after
/// `RECOVERY_TIMEOUT_CHECKS × ADAPTER_POLL_INTERVAL_SECS`, the session moves to a
/// terminal Error.
///
/// PRODUCTION value: 60 × 5s = ~5 minutes (user decision, UAT fd63ec — a brief outage
/// or a router reboot should not give up too early; the user can «Отмена» any time). It
/// matches `ADAPTER_RECOVERY_TIMEOUT_CHECKS`. The const-sanity test
/// (`recovery_timeout_is_five_minutes`) locks the value so this comment and the value
/// can never drift.
const RECOVERY_TIMEOUT_CHECKS: u32 = 60;

/// Stable, secret-free ASCII reason code emitted when the TUNNEL/SERVER path is
/// dead but the local network is still reachable (server-silent drop / dead
/// tunnel over a live LAN). D-09/D-29: a FIXED token, never a config/server
/// string and never Cyrillic — Plan 02-09 maps it to a localized message on the
/// frontend. Distinct from `INTERNET_LOST_REASON` so the UI can tell "your VPN
/// server stopped responding" apart from "your whole internet is down".
pub const TUNNEL_LOST_REASON: &str = "tunnel-lost";
/// Stable, secret-free ASCII reason code emitted when even the LOCAL network is
/// unreachable (Ethernet unplug / Wi-Fi off) — the gateway gate below also
/// failed, so this is a whole-internet outage rather than a server-silent drop.
pub const INTERNET_LOST_REASON: &str = "internet-lost";

// ── 02-14 (STATUS-05): real-time local-network-loss detection ───────────────
//
// The monitor above polls on a fixed cadence (POLL_INTERVAL_SECS), so a physical
// uplink drop (Ethernet unplugged / Wi-Fi off) is only NOTICED on the next poll —
// the user stares at a "connected" tray for ~10-15s after pulling the cable and
// assumes "the internet is just slow". To collapse that LOCAL-loss latency to
// ~instant we subscribe to the Win32 IP-interface-change notification
// (`NotifyIpInterfaceChange`, iphlpapi). When ANY interface changes state the OS
// fires our callback within milliseconds; the callback merely WAKES the existing
// monitor loop (via `tokio::sync::Notify`) so it runs its NORMAL connectivity
// check NOW instead of sleeping to the next tick.
//
// DESIGN (Option A — pre-resolved): the event does NOT itself decide "offline".
// It only shortens the wait, so it reuses EVERY existing guard (post-connect
// grace-skip, MAX_FAILURES consecutive-failure threshold, generation guard,
// disconnecting / reconnect_in_progress handoff). That makes it robust against a
// transient Wintun adapter flap during connect (the adapter appearing/disappearing
// fires this same notification) — a flap cannot false-kill because the woken
// re-check still has to fail the normal way. For a genuine uplink loss the
// tunnel/gateway becomes unreachable immediately, so the woken re-check declares
// offline sub-second. The active tunnel probe + cadence (Plan 02-07) is UNCHANGED
// and stays as the fallback for a server-silent drop (link up, server dead) — the
// event path only fast-tracks the LOCAL-loss case (T-14-01).

/// RAII wrapper around a `NotifyIpInterfaceChange` registration plus the boxed
/// callback context it points at — mirrors `OwnedJobHandle` (job_object.rs): the
/// `Drop` side-effect (cancel + free) is the whole point, so a single value owns
/// the pairing and there is no manual cleanup threaded through the monitor's exit
/// paths (T-14-02: exactly one `CancelMibChangeNotify2` per registration, no leak).
///
/// `handle` is the opaque `HANDLE` returned by `NotifyIpInterfaceChange`; `ctx` is
/// the raw pointer to the `Box<Arc<Notify>>` we handed the OS as the caller
/// context. Order matters in `Drop`: we CANCEL first (so the OS can no longer fire
/// the callback and dereference `ctx`), THEN reclaim and free the box. Reclaiming
/// before the cancel returned would risk a use-after-free if a callback were
/// in-flight on a worker thread.
#[cfg(target_os = "windows")]
struct InterfaceChangeNotifier {
    handle: windows_sys::Win32::Foundation::HANDLE,
    ctx: *mut Arc<Notify>,
}

// SAFETY: `start_monitor` runs on `tauri::async_runtime::spawn`, whose future must
// be `Send`; holding the raw `HANDLE` + `*mut Arc<Notify>` across the loop's awaits
// would otherwise make it non-Send. Both fields are safe to move between threads:
// the `HANDLE` is an opaque OS handle, and the boxed `Arc<Notify>` (Arc is Send +
// Sync) is only ever dereferenced by the OS callback (which the OS may run on any
// worker thread anyway) and reclaimed exactly once in Drop AFTER the cancel. No
// field is mutated after construction except the one-shot free in Drop.
#[cfg(target_os = "windows")]
unsafe impl Send for InterfaceChangeNotifier {}

#[cfg(target_os = "windows")]
impl InterfaceChangeNotifier {
    /// Register `NotifyIpInterfaceChange` so OS interface-state changes wake `notify`.
    ///
    /// The OS callback runs on a Windows worker thread, so the context must outlive
    /// the registration and be freed only AFTER the cancel. We leak a
    /// `Box<Arc<Notify>>` into a raw pointer, hand that pointer to the OS as the
    /// caller context, and reclaim it in `Drop`. On a registration failure we free
    /// the box immediately (no leak) and return `None` — the monitor still works,
    /// just without the real-time wake (it falls back to the poll cadence).
    fn register(notify: Arc<Notify>) -> Option<Self> {
        use windows_sys::Win32::NetworkManagement::IpHelper::NotifyIpInterfaceChange;
        use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

        // Box the Arc<Notify> and leak it to a stable raw pointer the OS can hold.
        let ctx: *mut Arc<Notify> = Box::into_raw(Box::new(notify));
        let mut handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();

        // SAFETY: FFI into a documented Win32 API. `ctx` points at a live, leaked
        // Box that stays valid until our Drop reclaims it AFTER CancelMibChangeNotify2,
        // so the callback can dereference it for the whole registration lifetime.
        // `AF_UNSPEC` (an ADDRESS_FAMILY / u16) asks for both IPv4 and IPv6 interface
        // changes; the InitialNotification arg = 0 (FALSE) means "don't fire an
        // immediate synthetic callback" — we only want REAL state-change events, not a
        // startup ping that would wake the monitor for nothing.
        let status = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(interface_change_callback),
                ctx as *const core::ffi::c_void,
                0, // InitialNotification = FALSE (BOOLEAN / u8)
                &mut handle,
            )
        };

        // NO_ERROR (0) means the registration took. On any other status the OS will
        // never call back, so reclaim and drop the box now to avoid a leak.
        if status != 0 {
            // SAFETY: registration failed, so the OS never stored `ctx`; we are the
            // sole owner and reclaim the box exactly once.
            unsafe { drop(Box::from_raw(ctx)) };
            log_app(
                "WARN",
                "[connectivity] NotifyIpInterfaceChange registration failed — real-time link-loss wake disabled (falling back to poll cadence)",
            );
            return None;
        }

        log_app(
            "INFO",
            "[connectivity] real-time link-state notification armed (NotifyIpInterfaceChange)",
        );
        Some(InterfaceChangeNotifier { handle, ctx })
    }
}

#[cfg(target_os = "windows")]
impl Drop for InterfaceChangeNotifier {
    fn drop(&mut self) {
        use windows_sys::Win32::NetworkManagement::IpHelper::CancelMibChangeNotify2;
        // SAFETY: `handle` is the live registration from `register`. Cancel FIRST so
        // the OS guarantees no callback is running or will run after it returns; only
        // THEN is it safe to reclaim and free the boxed context the callback reads.
        //
        // SAFETY (additional preconditions, load-bearing — WR-02):
        //  1. The callback body must stay signal-safe and MUST NOT (directly or
        //     transitively) drop this notifier or call CancelMibChangeNotify2 — that
        //     API BLOCKS until in-flight callbacks finish, so cancelling from within
        //     the callback would deadlock (and racing it under a lock the callback also
        //     takes would too). Today this holds trivially: the callback only does
        //     `notify_one()`, and Drop runs on the monitor task, never on a callback
        //     thread.
        //  2. Registration happens exactly ONCE per process — `start_monitor` is
        //     spawned once at app setup (lib.rs) and its loop never breaks, so this is
        //     the sole register/cancel pair and there is no re-arm path. The
        //     "late callback touches freed memory" scenario therefore cannot occur in
        //     the current call graph: `_notifier` Drop only runs at process teardown.
        //     Adding any teardown/re-arm path requires re-auditing that no callback can
        //     be in flight across the new Drop.
        unsafe {
            CancelMibChangeNotify2(self.handle);
            // Reclaim the leaked Box<Arc<Notify>> and drop it — exactly one free per
            // one Box::into_raw in `register` (no leak, no double-free).
            drop(Box::from_raw(self.ctx));
        }
    }
}

/// OS callback for `NotifyIpInterfaceChange`. Runs on a Windows worker thread, so
/// it does the ABSOLUTE MINIMUM: count which interface it was (for the summary line; this
/// never waits), read the `Arc<Notify>` from the caller context and `notify_one()` to wake
/// the monitor. `Notify::notify_one` is just an atomic store + maybe a waker wake — it never
/// blocks and touches no tokio runtime internals, so it is safe to call from a foreign
/// thread. Nothing is decided here: deciding "offline" would bypass the monitor's guards
/// (Option A); the woken re-check makes the real decision. Note this also means we wake on
/// parameter-only changes (MTU/metric tweaks via `MibParameterNotification`), not just link
/// transitions: the WR-01 debounce in `start_monitor` coalesces them, and `link_watch` tells
/// a report without a change from a real one.
#[cfg(target_os = "windows")]
unsafe extern "system" fn interface_change_callback(
    caller_context: *const core::ffi::c_void,
    row: *const windows_sys::Win32::NetworkManagement::IpHelper::MIB_IPINTERFACE_ROW,
    _notification_type: windows_sys::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    if caller_context.is_null() {
        return;
    }
    // SAFETY: Windows passes a row that is valid for this call, or null.
    if let Some(row) = row.as_ref() {
        // The type of the interface is the upper 16 bits of its LUID.
        let if_type = (row.InterfaceLuid.Value >> 48) as u32;
        crate::link_watch::count_report(row.InterfaceIndex, if_type);
    }
    // SAFETY: `caller_context` is the `*mut Arc<Notify>` we passed to
    // NotifyIpInterfaceChange; the owning InterfaceChangeNotifier keeps the Box
    // alive until AFTER CancelMibChangeNotify2, so the pointer is valid for every
    // callback the OS delivers. We only borrow it (no ownership transfer here).
    let notify = &*(caller_context as *const Arc<Notify>);
    notify.notify_one();
}

/// Periodically check TUNNEL liveness while VPN is connected.
/// Emits "internet-status" events with { online: bool, action?, reason? } payload.
/// When the tunnel drops, hands off to the window-independent reconnect supervisor
/// (or, in the fallback path, waits for the primary adapter before signaling
/// reconnect).
///
/// 02-07 (UAT Gap #1): the liveness signal is now an ACTIVE probe of the
/// TUNNEL/SERVER path (`check_tunnel_alive`), NOT the local gateway. While VPN is
/// up that probe travels THROUGH the tunnel via default routing, so a
/// server-silent drop (gateway still reachable, server dead) is detected at the
/// same speed as an Ethernet unplug. The local gateway is still probed, but ONLY
/// as a cheap secondary GATE to classify the reason code (whole-internet-down vs
/// tunnel-down) — a reachable gateway can no longer mask a dead tunnel.
/// `vpn_status` is a clone of the single status owner (D-01). The monitor only
/// acts while status is `Connected`; it replaces the former bool-flag clone
/// (Pitfall 4 — this was an easy-to-miss reader). The reconnect/recovery
/// logic is unchanged here (Phase 2 owns reconnect); only the READ is repointed.
pub fn start_monitor(app: tauri::AppHandle, vpn_status: Arc<Mutex<VpnStatus>>) {
    tauri::async_runtime::spawn(async move {
        let mut consecutive_failures: u32 = 0;
        // LC-04: when the first counted failure of the current streak started its probe. The streak
        // stamp only; the drop's gone time runs from `failed_run_since` (37.2 DET-03).
        let mut first_failure_at: Option<Instant> = None;
        // D-18: when the first failed probe of the current run started its probe, counted or
        // ignored. The busy cap runs on this anchor. Cleared only by a passed probe, a
        // disconnect, a resume and a declaration; the FIX-B adapter-wake reset never touches it.
        let mut failed_run_since: Option<Instant> = None;
        // D-20: how many probes of the run were counted and how many ignored, for the cap line.
        let mut run_counted: u32 = 0;
        let mut run_ignored: u32 = 0;
        // D-17: the failed-probe runs that ended in a pass without the app acting on them, merged
        // into one episode and written once the passes outlast the merge gap.
        let mut near = NearDropEpisode::default();
        // D-17 / DD-06 / DD-07: the facts of the run that its end needs, taken when its first probe
        // starts: was the Kill Switch warm-up over, and how many drop drafts existed.
        let mut run_warm_up_done = false;
        let mut run_seq_start: u64 = 0;
        // D-02 / D-20: the class of the last busy-line DNS check of the run, for the cap line.
        // Forgotten whenever the run is empty (see the probe branch).
        let mut last_dns: Option<crate::tunnel_dns::DnsCheck> = None;
        let mut was_online = true;
        let mut was_connected = false;
        // FINDINGS «Misleading lines»: set at every declaration, so the skipped first cycle of the
        // next connected pass says the VPN reconnected instead of connected for the first time.
        let mut declared_since_connect = false;
        // FIX-D (killswitch-ON warm-up): timestamp of the current connect + whether the
        // tunnel probe has succeeded at least once this session. Until one of those arms
        // detection (see lifecycle::tunnel_loss_armed), a failed probe is treated as
        // warm-up, not a drop — the fail-closed killswitch blocks the probe while the
        // tunnel warms up (403-after-reconnect fix, FIX-D).
        let mut connected_at: Option<Instant> = None;
        let mut first_probe_success = false;

        // 02-14 (STATUS-05): the shared wake handle. The OS interface-change callback
        // signals this; the monitor `select!`s on it below so a real-time link-state
        // change interrupts the poll sleep for an IMMEDIATE re-check. The registration
        // is held in `_notifier` for the whole monitor lifetime — its Drop pairs the
        // CancelMibChangeNotify2 + frees the boxed context (T-14-02). On non-Windows
        // (and if registration fails) `_notifier` is None and the monitor simply runs
        // on the poll cadence with no real-time wake.
        let wake = Arc::new(Notify::new());
        #[cfg(target_os = "windows")]
        let _notifier = InterfaceChangeNotifier::register(Arc::clone(&wake));

        // WR-01 (02-14 review): when the LAST event-driven immediate re-check ran, so a
        // burst of interface-change callbacks (Wi-Fi roam / cable flap / parameter-only
        // change) cannot spin back-to-back re-checks. `None` until the first wake.
        let mut last_event_wake_at: Option<Instant> = None;

        // Tells a report of Windows about a real change from one about nothing.
        let mut links = crate::link_watch::LinkWatch::default();

        // AUDIT-2026-06-11 #13: when the FIX-B failure-counter reset last fired.
        // The reset is rate-limited to one per FIXB_RESET_MIN_INTERVAL_SECS (pure
        // decision in lifecycle::fixb_reset_allowed, same shape as the WR-01 debounce
        // above) so SUSTAINED interface churn cannot zero `consecutive_failures` on
        // every honored wake and starve tunnel-lost detection. `None` until the first
        // reset of the session.
        let mut last_fixb_reset_at: Option<Instant> = None;

        // G-36-2: how this iteration is paced and judged. Recomputed every iteration from the
        // session facts; the sleep at the top uses the value of the previous iteration.
        let mut cadence = MonitorCadence::DEFAULT;
        // G-36-2: the longest the next sleep may be, set while a recovering core is inside its
        // grace so the verdict is taken right when the grace ends, and while a session is left
        // alone so the look falls on the moment its pause ends. Spent by one sleep.
        let mut sleep_cap: Option<Duration> = None;

        // D-16: the inbound counter of the own tunnel at the previous probe, so a failed probe on
        // a tunnel that is receiving data is not counted.
        let mut busy = BusyGate::default();

        // A session that has just answered is not asked again at once.
        let mut pause = crate::probe_pause::ProbePause::default();

        // DIAG-02: the passed and failed probe cycles of the current window, written as one line
        // every PROBE_SUMMARY_INTERVAL instead of one line per probe.
        let mut probe_stats = ProbeStats::new(Instant::now());

        // How long the core has been recovering, read at the moment of the question.
        let core_down_for = || read_session_view(&app).down_for;

        let mut looks = SleepWatch::new(Instant::now());

        log_app("INFO", "[connectivity] Monitor started");

        loop {
            // 02-10 (Tier-3): measure the wall-clock gap ACROSS the per-iteration sleep.
            // On a normal iteration this is ~POLL_INTERVAL_SECS; a gap far larger means
            // the machine was suspended and just resumed (the sleep "overslept" while the
            // OS was frozen). `Instant` is monotonic but still advances across suspend on
            // Windows, so a large delta is the cheap, dependency-free resume signal.
            //
            // 02-14 (STATUS-05): instead of sleeping the WHOLE cadence unconditionally,
            // race the cadence sleep against the link-state wake. If the OS reports an
            // interface-state change first, we break out of the sleep early and run the
            // normal connectivity check NOW — collapsing local-loss latency from
            // ~10-15s to ~instant. Crucially this only SHORTENS the wait: the woken
            // iteration runs the exact same checked logic (grace-skip, MAX_FAILURES,
            // generation/disconnecting handoff), so no new false-kill path is added
            // (Option A / T-14-01). `slept_for` is still measured across the actual wait
            // so the resume-from-suspend detector keeps working; a notify-driven wake is
            // a SHORT gap, so it is correctly never mistaken for a resume.
            //
            // WR-01 (02-14 review): the wake is DEBOUNCED. `woke_via_event` records
            // whether the select resolved via the notify arm; below we coalesce a burst
            // so a flapping NIC cannot bypass the cadence sleep back-to-back.
            let before_sleep = Instant::now();
            let at_once = looks.end(before_sleep);
            let mut woke_via_event = false;
            let mut woke_via_core = false;
            // The moment a recovering core counts as lost is measured anew: the probes of the last
            // iteration have used up a part of the time that was left.
            let cap = [sleep_cap.take(), core_down_for().and_then(until_core_stuck)]
                .into_iter()
                .flatten()
                .min();
            let sleep_for = if at_once {
                Duration::ZERO
            } else {
                cap.map_or(cadence.poll, |cap| cap.min(cadence.poll))
            };
            tokio::select! {
                _ = tokio::time::sleep(sleep_for) => {}
                _ = wake.notified() => {
                    woke_via_event = true;
                }
                // G-36-2: a core-state wake is NOT an adapter event: it must not trigger the
                // WR-01 debounce or the FIX-B failure reset.
                _ = core_state_wake().notified() => {
                    woke_via_core = true;
                }
            }
            let slept_for = before_sleep.elapsed();
            looks.begin(Instant::now());

            // WR-01 debounce: only honor an EVENT-driven immediate re-check if at least
            // EVENT_WAKE_MIN_INTERVAL_MS has elapsed since the last one. The first wake
            // of a burst is honored (a genuine link-down is still detected fast); a wake
            // arriving sooner is coalesced — we sleep the short debounce remainder so the
            // OS can drain its callback burst and the next select races the cadence
            // afresh instead of returning instantly on a stale stored permit. The normal
            // poll cadence still covers a coalesced event, so no real link-down is missed.
            if woke_via_event {
                // DIAG-02: no line of its own, the summary counts it.
                probe_stats.note_link_event();
                let now = before_sleep + slept_for;
                if !should_honor_event_wake(now, last_event_wake_at) {
                    // Coalesce this wake: absorb the burst, defer to the poll cadence.
                    links.note();
                    tokio::time::sleep(Duration::from_millis(EVENT_WAKE_MIN_INTERVAL_MS)).await;
                    // The moment the look was meant for stays where it is.
                    sleep_cap = cap.map(|cap| cap.saturating_sub(before_sleep.elapsed()));
                    continue;
                }
                last_event_wake_at = Some(now);
            }
            // A wake that finds everything as it was goes on as an ordinary look: the pause between
            // two questions holds, and nothing below takes it for a change of the network. A look
            // the core has asked for turns back before it could act on a change, so that one is
            // left for the next.
            let links_changed =
                !woke_via_core && links.changed(woke_via_event, crate::link_watch::Links::now);
            if links_changed {
                probe_stats.note_link_change();
                log_app(
                    "DEBUG",
                    &format!(
                        "[connectivity] the adapters or the network changed ({}) — an immediate re-check (02-14)",
                        links.changed_parts()
                    ),
                );
                // A core that goes into recovery because the network changed is FIX-B's
                // business: the episode restarts its own grace if the core reports again.
                end_core_recovery_episode(&app);
            }

            let resumed = looks.resumed(slept_for);

            // R-02 / D-11a / E-07: while the hold is up the monitor declares no loss, runs no
            // recovery flow and starts no supervisor: a respawn would reopen the leak gap. It only
            // watches for a stuck hold core. The run state is reset like a VPN-down gap, so the
            // first connected pass after the hold starts clean.
            let held = app
                .try_state::<crate::commands::AppState>()
                .is_some_and(|s| s.held.load(Ordering::SeqCst));
            if crate::kill_switch_hold::loss_declaration_suppressed(held) {
                if let Some(line) = probe_stats.flush(Instant::now()) {
                    log_app("INFO", &line);
                }
                consecutive_failures = 0;
                first_failure_at = None;
                failed_run_since = None;
                run_counted = 0;
                run_ignored = 0;
                mirror_probe_run(&app, None);
                near.clear();
                was_online = true;
                was_connected = false;
                connected_at = None;
                first_probe_success = false;
                busy = BusyGate::default();
                held_monitor_tick(&app, resumed).await;
                // A new hold core waits for a network as long as it takes.
                looks.begin(Instant::now());
                continue;
            }

            // Only check when VPN is connected
            let vpn_up = vpn_status
                .lock()
                .map(|g| *g == VpnStatus::Connected)
                .unwrap_or(false);
            // G-36-2: pick this iteration's cadence from the live session (one short lock).
            let SessionView {
                http3_spawn,
                since_confirmed,
                recovering_for,
                down_for,
            } = read_session_view(&app);
            cadence = monitor_cadence(http3_spawn, vpn_up, since_confirmed);
            let recovery = if vpn_up {
                core_recovery_verdict(http3_spawn, recovering_for, down_for)
            } else {
                CoreRecovery::Idle
            };
            if let CoreRecovery::Wait(remaining) = recovery {
                sleep_cap = Some(remaining);
            }
            if !vpn_up {
                // DIAG-02: the window of a session that ended is written as it stands.
                if let Some(line) = probe_stats.flush(Instant::now()) {
                    log_app("INFO", &line);
                }
                consecutive_failures = 0;
                first_failure_at = None;
                failed_run_since = None;
                run_counted = 0;
                run_ignored = 0;
                mirror_probe_run(&app, None);
                // DD-06: a VPN-down gap is not a near-drop; the episode is forgotten, not written.
                near.clear();
                was_online = true;
                was_connected = false;
                connected_at = None; // FIX-D: re-arm warm-up on the next connect
                first_probe_success = false;
                busy = BusyGate::default();
                continue;
            }

            // G-36-2: a core-state wake only starts the grace clock; it never runs a probe cycle
            // of its own (a core that recovers by itself must change nothing).
            if woke_via_core
                && !resumed
                && !matches!(recovery, CoreRecovery::DeclareLoss | CoreRecovery::Stuck)
            {
                continue;
            }

            // 02-10 (Tier-3) — sleep/hibernate/resume re-baseline. If we just resumed
            // from suspend while VPN was connected, the in-flight failure count and the
            // post-connect grace are STALE (deadlines elapsed while frozen). Re-baseline:
            // (a) reset consecutive_failures + re-arm the grace skip so we do NOT instantly
            // declare offline from deadlines that elapsed during sleep, and (b) force ONE
            // immediate connectivity re-check so a stale "connected" after resume is
            // corrected within seconds — not held for a full cadence. A mid-retry supervisor
            // is unaffected: it is generation-guarded, and we never touch its attempt count.
            if resumed {
                log_app(
                    "INFO",
                    "[connectivity] resume from suspend detected — re-baselining monitor (02-10)",
                );
                consecutive_failures = 0;
                first_failure_at = None;
                failed_run_since = None;
                run_counted = 0;
                run_ignored = 0;
                mirror_probe_run(&app, None);
                // DD-06: `Instant` runs on across suspend, so a run open before the sleep would
                // count the sleep; the run and the episode are forgotten, not written.
                near.clear();
                busy = BusyGate::default();
                // Deep review 2026-11-14: the core's recovery clocks would count the sleep too,
                // and a core that wrote one recovery line before the lid closed would be declared
                // stuck on the first check after resume. They start again at the resume.
                restart_core_recovery_clocks(&app);
                was_connected = false; // re-arm the post-connect grace skip
                                       // Immediate out-of-band re-check: this does NOT count toward MAX_FAILURES
                                       // (it only refreshes `was_online` + emits a restore), so a tunnel that
                                       // survived the sleep is reported promptly and a dead one is caught by the
                                       // normal cadence next iterations rather than burst-failing on stale state.
                let online_now = check_tunnel_alive().await;
                // AUDIT-2026-06-11 #9: a FAILED immediate post-resume probe must NOT
                // set `was_online = false`. BOTH offline-declaration paths are gated on
                // `was_online == true` (the fast uplink short-circuit and the
                // MAX_FAILURES declaration), and the ONLY thing that re-arms the flag
                // is a SUCCESSFUL tunnel probe — which never comes when the tunnel
                // died during sleep. A failed probe here is routine (Wi-Fi takes 2-10s
                // to re-associate after resume), so the old `was_online = false` branch
                // permanently disarmed offline detection on essentially every
                // sleep/resume where the tunnel also died: stuck green «Connected»
                // forever, traffic black-holed, no reconnect. Leave `was_online`
                // untouched — the counter + grace were already re-baselined above, so
                // the normal MAX_FAILURES cadence makes the offline call a few cycles
                // later if the tunnel is really dead.
                if online_now {
                    if !was_online {
                        app.emit(
                            "internet-status",
                            crate::commands::vpn::InternetStatusPayload {
                                online: true,
                                action: None,
                                reason: None,
                            },
                        )
                        .ok();
                    }
                    was_online = true;
                }
                continue;
            }

            // Skip the first check cycle after VPN connects — DNS proxy needs
            // time to restart with new system DNS servers. Without this grace
            // period the monitor sees DNS failures and kills the VPN.
            if !was_connected {
                was_connected = true;
                // FIX-D: start the killswitch warm-up window for this connect.
                connected_at = Some(Instant::now());
                first_probe_success = false;
                // The scan at the start of the connect comes before the routes of a VPN that starts
                // together with ours, and the looks since then have used that change up.
                look_for_another_vpn(&app);
                // D-16: the first interval of the session starts here.
                let first_sample = busy.sample();
                busy.set_baseline(first_sample);
                let after_declaration = declared_since_connect;
                declared_since_connect = false;
                if cadence.skip_first_cycle {
                    log_app("INFO", skip_cycle_line(after_declaration));
                    continue;
                }
                // G-36-2: the gate just confirmed traffic on an HTTP/3 session, so there is
                // nothing to wait for: probe in this very iteration.
                log_app(
                    "INFO",
                    "[connectivity] VPN just connected over HTTP/3 — fast traffic check for the first seconds (G-36-2)",
                );
            }

            // FIX-B (RC-1): an interface-change wake (e.g. Docker/WSL bringing up a
            // vEthernet) must NOT let a transient tunnel-probe miss escalate to
            // tunnel-lost while the physical uplink is still present. Reset the failure
            // counter and settle so only a SUSTAINED probe failure via the poll cadence
            // (no intervening adapter churn) can declare the tunnel dead. This is the
            // 403-on-Docker-start fix (RC-1 / FIX-B).
            if links_changed
                && crate::lifecycle::reset_tunnel_failures_on_adapter_event(uplink_present())
            {
                // AUDIT-2026-06-11 #13: rate-limit the FIX-B reset. Unbounded, it fired
                // on EVERY honored adapter-event wake; accumulating MAX_FAILURES misses
                // needs ~12-15s of clean cadence while the WR-01 debounce only spaces
                // wakes 750ms apart — so sustained interface churn (flapping Wi-Fi,
                // Docker/WSL vEthernet churn) kept the counter at zero forever and a
                // genuinely dead tunnel stayed green with no reconnect (the inverse
                // over-correction of T-37). At most one reset per
                // FIXB_RESET_MIN_INTERVAL_SECS; a rate-limited wake keeps the failure
                // streak so a sustained miss run can still cross MAX_FAILURES. The
                // one-off Docker bring-up burst (RC-1) still gets the first reset.
                // 37.2 D-01: the reset clears the counted streak only. The busy cap runs on its own
                // anchor (`failed_run_since`) that this block must never touch, so churn cannot
                // restart the cap (pinned by a source guard).
                let now = Instant::now();
                if crate::lifecycle::fixb_reset_allowed(now, last_fixb_reset_at) {
                    last_fixb_reset_at = Some(now);
                    consecutive_failures = 0;
                    first_failure_at = None;
                    log_app(
                        "DEBUG",
                        "[connectivity] adapter-change wake with uplink present — reset tunnel-probe failures + settle (FIX-B)",
                    );
                    tokio::time::sleep(Duration::from_millis(
                        crate::lifecycle::ADAPTER_EVENT_SETTLE_MS,
                    ))
                    .await;
                } else {
                    log_app(
                        "DEBUG",
                        "[connectivity] adapter-change wake but the FIX-B reset is rate-limited — keeping the failure streak (AUDIT #13)",
                    );
                }
            }

            // 16-08 (gap 6): mid-session second-VPN banner. detect_conflicting_adapters
            // is a ONE-SHOT at connect (commands::vpn), so a second VPN that starts AFTER
            // our connect used to drop the tunnel into «Восстановление» with NO banner
            // (owner UAT). On a real adapter change (a new interface appeared)
            // while this session is Connected — we are past the vpn_up==Connected gate
            // (:500), the resume re-baseline (:549) and the just-connected grace skip
            // (:561) — re-run the conflict scan and emit the same named banner if a real
            // FOREIGN adapter is present (filter_out_own_adapter still drops our WinTUN,
            // T-21). Gated on the change, NOT the FIX-B reset outcome, so a foreign
            // adapter is scanned even when the physical uplink is present. The scan
            // runs OFF-THREAD (spawn_blocking) and MUST NOT delay the liveness check
            // below — this is READ-AND-EMIT ONLY: no status/killswitch/routing/reconnect
            // change (T-16-08-01 / T-16-08-04).
            if links_changed {
                look_for_another_vpn(&app);
            }

            // 02-18 (STATUS-05 gap): FAST LOCAL-uplink-loss short-circuit. Runs AFTER
            // the grace skip + resume re-baseline (so a just-connected session and a
            // resume are handled first) and BEFORE the slow tunnel probe below.
            //
            // WHY this exists: the 02-14 event wake makes this iteration run ~immediately
            // on a link-state change, but the slow path still needed MAX_FAILURES failed
            // multi-endpoint HTTP probes (~1 minute) before declaring offline — so a real
            // uplink loss was NOT real-time (user-reported). `find_physical_adapter()`
            // enumerates adapters via ipconfig with NO network I/O, returns None INSTANTLY
            // when no Up Ethernet/Wi-Fi adapter with a gateway exists, and EXCLUDES the
            // VPN's own wintun adapter — so it is the instant, not-fooled "uplink gone"
            // signal even while the tunnel is up. The slow tunnel probe stays as the path
            // for SERVER-SILENT drops (physical uplink UP, server dead): there the adapter
            // is present, so this short-circuit does nothing and we fall through.
            //
            // FLAP-SAFE (T-18-01): a Wi-Fi roam / DHCP renew can blip the adapter None for
            // ~1s. We CONFIRM the loss over a short window (UPLINK_CONFIRM_CHECKS samples
            // spaced UPLINK_CONFIRM_INTERVAL_MS ≈ 1.5s) and declare offline ONLY if it
            // stays None the whole window — a brief roam recovers within the window and is
            // NOT killed; a genuine disable/unplug is confirmed in ~1-2s. Only fires when
            // `was_online` (we currently believe we're up) so it never double-declares.
            if was_online && !uplink_present() {
                // LC-04: the first sample that saw the uplink gone is a symptom of this drop.
                let uplink_gone_at = Instant::now();
                // First sample already saw the adapter gone; collect the remaining
                // confirm samples spaced across the window. If ANY of them sees the
                // adapter back, it was a transient flap → skip (do NOT declare offline).
                let mut samples = vec![false];
                for _ in 1..UPLINK_CONFIRM_CHECKS {
                    tokio::time::sleep(Duration::from_millis(UPLINK_CONFIRM_INTERVAL_MS)).await;
                    samples.push(uplink_present());
                }

                if uplink_loss_confirmed(&samples) {
                    // WR-04: CORROBORATE before killing. `find_physical_adapter()` excludes
                    // adapters by a description-SUBSTRING blacklist (wintun|vpn|virtual|tap-),
                    // the inverse of the project's whitelist convention. A legitimate physical
                    // NIC whose vendor description happens to contain one of those substrings
                    // (a Hyper-V host vEthernet, an Intel NIC reporting "Virtual", a USB
                    // dongle with "tap" in its model) is wrongly excluded — so on real field
                    // hardware the adapter can read None over the whole confirm window even
                    // though the uplink (and tunnel) is perfectly UP. Rather than tweak the
                    // fragile, hardware-specific blacklist, run ONE tunnel probe to settle it:
                    //   - probe FAILS  ⇒ there is genuinely no route (it fails fast, ~1s, when
                    //                    there is truly no uplink) ⇒ declare offline as before.
                    //   - probe OK     ⇒ the physical adapter only LOOKED gone (misclassified
                    //                    by the blacklist) but the tunnel is alive ⇒ do NOT
                    //                    declare offline; WARN so a field misclassification is
                    //                    diagnosable, reset the confirm state, and fall through
                    //                    to the normal flow (the slow tunnel-probe path below).
                    // This keeps the common true-uplink-loss case fast AND eliminates the
                    // false-kill hardware-agnostically.
                    let tunnel_alive = unless_core_stuck(core_down_for, check_tunnel_alive())
                        .await
                        .unwrap_or(false);
                    // Windows takes the adapters away before the PC sleeps: no loss, see `SleepWatch`.
                    if looks.slept(Instant::now()) {
                        continue;
                    }
                    if !should_declare_offline_after_corroboration(true, tunnel_alive) {
                        log_app(
                            "WARN",
                            "[connectivity] physical adapter looked gone over the confirm window but the tunnel probe SUCCEEDED — likely a real NIC misclassified by find_physical_adapter()'s description blacklist; NOT declaring offline (WR-04)",
                        );
                        // Stay online; do not touch was_online/consecutive_failures. Fall
                        // through to the normal tunnel-probe flow which will re-affirm online.
                    } else {
                        // Confirmed: the physical uplink is genuinely gone. No physical
                        // adapter ⇒ a WHOLE-INTERNET loss, not a server-silent drop, so the
                        // reason is INTERNET_LOST_REASON. Declare offline immediately via the
                        // ONE canonical helper (Task 1), bypassing the slow tunnel-probe +
                        // MAX_FAILURES loop — this is the real-time path for LOCAL uplink loss.
                        log_app(
                        "WARN",
                        "[connectivity] physical uplink gone (confirmed) and tunnel probe also failed — declaring offline immediately (02-18/WR-04, reason=internet-lost)",
                    );
                        was_online = false;
                        // LC-04: timed from the first failed probe or the first sample without an
                        // uplink, whichever came first; taken before the streak is reset.
                        let symptom = first_symptom(&[
                            failed_run_since,
                            first_failure_at,
                            Some(uplink_gone_at),
                        ]);
                        consecutive_failures = 0;
                        first_failure_at = None;
                        failed_run_since = None;
                        run_counted = 0;
                        run_ignored = 0;
                        // D-07: the drop's summary opens here; the supervisor that the recovery flow
                        // composes closes it at its landing or give-up.
                        open_drop_draft_at(
                            &app,
                            crate::drop_journal::DropCause::InternetLost,
                            symptom,
                        );
                        // DET-03: the run is over; the draft above is already dated from it.
                        mirror_probe_run(&app, None);

                        // 02-20 status-UX split: a confirmed LOCAL-NETWORK loss (no physical
                        // adapter at all) is «Восстановление», NOT «Переподключение». We do
                        // NOT hand off to the bounded reconnect supervisor here — there is
                        // nothing to connect to yet, and burning the reconnect attempts on a
                        // dead network is exactly the regression this split fixes. `run_recovery_flow`
                        // sets Recovering (red), waits for the adapter (up to the recovery timeout),
                        // then composes the «Переподключение» phase via the supervisor once the
                        // net returns, or surfaces Error(recovery-timeout) if it never does.
                        run_recovery_flow(&app, &vpn_status).await;
                        looks.begin(Instant::now());
                        // WR-05: re-arm the post-connect grace skip (see the MAX_FAILURES
                        // branch) so a recovery-driven reconnect doesn't probe a freshly
                        // restarted DNS proxy and false-positive an offline drop.
                        was_connected = false;
                        declared_since_connect = true;
                        continue;
                    } // end else (tunnel probe also failed → genuine loss)
                }

                // A re-check saw the adapter back ⇒ transient flap (Wi-Fi roam / DHCP
                // renew). Do NOT declare offline — fall through to the normal flow.
                log_app(
                    "DEBUG",
                    "[connectivity] physical adapter blipped but recovered within the confirm window — flap, not a drop (02-18)",
                );
            }

            // 02-07: probe the TUNNEL/SERVER path, not the local gateway. While VPN
            // is up this HTTP 204 request routes THROUGH the tunnel (no socket bind to
            // the physical adapter), so a server-silent drop is caught here.
            // G-36-2: the core itself reported recovery and stayed in it past the grace. The core
            // also recovers on a plain network change while the session still carries traffic, so
            // one fast lenient probe (the one the delay-green gate uses) decides: a passing probe
            // keeps the session and ends the episode, a failing one declares the loss at once.
            let core_mark = matches!(recovery, CoreRecovery::DeclareLoss) && was_online;
            // Owner check V1: the core kept recovering past CORE_DOWN_LOSS_SECS; no probe is asked,
            // since one that the routing sends outside the tunnel would pass.
            // Deep review 2026-11-14: the verdict was taken before this iteration's awaits (the
            // FIX-B settle, the uplink window); a CONNECTED line that came meanwhile cleared the
            // stamp, so it is read again and a recovered core is never declared lost.
            let core_stuck = matches!(recovery, CoreRecovery::Stuck)
                && core_still_stuck(read_session_view(&app).down_for);
            let healthy = was_online && first_probe_success && failed_run_since.is_none();
            if healthy
                && !core_mark
                && !core_stuck
                && !links_changed
                && recovering_for.is_none()
                && !cadence.armed_by_confirmation
                && pause.holds()
            {
                // D-16: the interval of the next probe starts at this look, as after a probe.
                let sample = busy.sample();
                busy.set_baseline(sample);
                // The end of a recovering core's grace may come sooner.
                let look = pause.next_look(cadence.poll);
                sleep_cap = Some(sleep_cap.map_or(look, |cap| cap.min(look)));
                continue;
            }
            // LC-04 / DET-03: the probe below starts now; if it opens a run of failed probes, the
            // outage (and any drop declared during the run) is dated from here.
            let probe_started = Instant::now();
            if failed_run_since.is_none() {
                // Every reset of the run clears its anchor, so an empty run holds no DNS class.
                last_dns = None;
                // D-17: if this probe fails it starts a run; remember what its end will need.
                run_warm_up_done = first_probe_success;
                run_seq_start = drop_opened_seq_now(&app);
            }
            let mut core_loss = false;
            // D-16: the failed probe fell in an interval that brought data, so it is not counted.
            let mut busy_ignored = false;
            // D-20: the time this iteration's probe was allowed; a busy failure judged with less
            // than the full budget never triggers the cap.
            let probe_budget: Duration;
            let online = if core_mark {
                probe_budget = Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS);
                // D-16: the interval of this probe starts here, not at the previous cycle.
                let before = busy.sample();
                busy.set_baseline(before);
                let probe = probe_traffic_once(Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS));
                let Some(alive) = unless_core_stuck(core_down_for, probe).await else {
                    sleep_cap = Some(Duration::ZERO);
                    continue;
                };
                // DIAG-02: the mark's lenient probe is one "gate" cycle.
                probe_stats.record(&ProbeReport::lenient(alive));
                let after = busy.sample();
                let verdict = busy.on_probe(alive, after);
                match core_mark_decision(alive, verdict) {
                    CoreMarkOutcome::KeepSession => {
                        end_core_recovery_episode(&app);
                        log_app(
                            "INFO",
                            "[connectivity] the core reported HTTP/3 recovery but traffic still flows — keeping the session (G-36-2)",
                        );
                        if verdict == (BusyVerdict::Ignore { log: true }) {
                            log_app(
                                "INFO",
                                &format!(
                                    "[connectivity] probe failed but the tunnel is receiving data - not counted (D-16), interval bytes {}",
                                    interval_bytes_text(busy.last_interval_bytes())
                                ),
                            );
                        }
                        // DD-02: the session is kept, but a failed probe stays a failure of the
                        // run, so the mark cannot restart the cap on a busy line that is dead.
                        let (kept_online, ignored) = mark_keep_result(alive);
                        busy_ignored = ignored;
                        kept_online
                    }
                    CoreMarkOutcome::DeclareLoss => {
                        core_loss = true;
                        false
                    }
                }
            } else if core_stuck {
                probe_budget = Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS);
                core_loss = true;
                false
            } else {
                // D-20: every probe of an open busy run gets the full budget, whatever the age of
                // the run; the fresh HTTP/3 cadence keeps its own short lenient probe.
                let probe = if cadence.armed_by_confirmation {
                    probe_budget = cadence.probe_timeout;
                    liveness_probe_for(&cadence)
                } else {
                    probe_budget = busy_probe_budget(cadence.probe_timeout, run_ignored > 0);
                    if healthy {
                        LivenessProbe::Healthy(probe_budget)
                    } else {
                        LivenessProbe::Strict(probe_budget)
                    }
                };
                let probe = run_liveness_probe(probe);
                let Some(report) = unless_core_stuck(core_down_for, probe).await else {
                    sleep_cap = Some(Duration::ZERO);
                    continue;
                };
                probe_stats.record(&report);
                let alive = report.alive();
                let sample = busy.sample();
                match busy.on_probe(alive, sample) {
                    BusyVerdict::Ignore { log } => {
                        busy_ignored = true;
                        // D-02: inbound bytes alone are not proof of a working tunnel. One unique
                        // DNS question through the tunnel adapter tells a busy line from a dead one;
                        // a failed check counts the probe. It runs after the failed probe only, so a
                        // healthy session never sends it.
                        let eligible = dns_check_eligible(
                            cadence.armed_by_confirmation,
                            first_probe_success,
                            recovering_for.is_some() || down_for.is_some(),
                        );
                        if eligible {
                            let question = crate::tunnel_dns::check();
                            let Some(result) = unless_core_stuck(core_down_for, question).await
                            else {
                                sleep_cap = Some(Duration::ZERO);
                                continue;
                            };
                            log_app("INFO", &dns_line(result));
                            last_dns = Some(result);
                            if dns_decision(eligible, last_dns) == DnsDecision::Count {
                                busy_ignored = false;
                                busy.on_dns_counted();
                            }
                        }
                        // IN-01: the line says the failure is not counted, so it is written after
                        // the DNS check and only when the failure stayed ignored.
                        if busy_ignored && log {
                            log_app(
                                "INFO",
                                &format!(
                                    "[connectivity] probe failed but the tunnel is receiving data - not counted (D-16), interval bytes {}",
                                    interval_bytes_text(busy.last_interval_bytes())
                                ),
                            );
                        }
                    }
                    BusyVerdict::Count => {}
                }
                alive
            };
            // The answer to a question that the PC slept over is worth nothing, see `SleepWatch`.
            if looks.slept(Instant::now()) {
                continue;
            }

            // DIAG-02: the routine is one line per window; a due summary goes out here, after the
            // cycle was counted.
            let summary_now = Instant::now();
            if probe_stats.due_summary(summary_now) {
                log_app("INFO", &probe_stats.take_summary(summary_now));
            }

            if online {
                // DIAG-02: a failed run ends on the first pass; say how long it lasted and how its
                // probes were judged before the anchor is cleared.
                if let Some(run_start) = failed_run_since {
                    log_app(
                        "INFO",
                        &run_end_line(
                            summary_now.saturating_duration_since(run_start),
                            run_counted,
                            run_ignored,
                        ),
                    );
                    // D-05 / D-17: the run ends here, at the probe that passed; only a stall of a
                    // working session that no drop and no planned restart explains is kept.
                    let (planned_now, seq_now) = run_end_facts(&app, summary_now);
                    if near_drop_due(
                        run_warm_up_done,
                        planned_now,
                        seq_now.saturating_sub(run_seq_start),
                    ) {
                        near.on_run_end(run_start, probe_started);
                    }
                }
                // D-17: the passes since the last run may have outlasted the merge gap.
                if let Some((episode_start, episode_end)) = near.on_pass_tick(summary_now) {
                    record_near_drop(&app, episode_start, episode_end);
                }
                if !was_online {
                    eprintln!("[connectivity] Tunnel restored");
                    log_app("INFO", "[connectivity] Tunnel restored");
                    app.emit(
                        "internet-status",
                        crate::commands::vpn::InternetStatusPayload {
                            online: true,
                            action: None,
                            reason: None,
                        },
                    )
                    .ok();
                }
                consecutive_failures = 0;
                first_failure_at = None;
                failed_run_since = None;
                run_counted = 0;
                run_ignored = 0;
                mirror_probe_run(&app, None);
                was_online = true;
                first_probe_success = true; // FIX-D: arm normal detection now the tunnel proved alive
                pause.start();
            } else {
                // D-18: every failed probe belongs to the run, counted or ignored.
                let run_was_empty = failed_run_since.is_none();
                failed_run_since = run_since_after(failed_run_since, false, probe_started);
                if run_was_empty {
                    // DET-03: the run's first failed probe is the start of any drop opened while it
                    // lasts, on whichever task opens it: `probe_run_since` carries it there.
                    mirror_probe_run(&app, failed_run_since);
                }
                if busy_ignored {
                    run_ignored = run_ignored.saturating_add(1);
                } else {
                    run_counted = run_counted.saturating_add(1);
                }
                if !core_loss {
                    consecutive_failures = next_failure_count(consecutive_failures, busy_ignored);
                    first_failure_at =
                        first_failure_after(first_failure_at, false, !busy_ignored, probe_started);
                    if !busy_ignored {
                        // DIAG-02 / D-04: every counted failure is a fact line in app.log.
                        log_app(
                            "INFO",
                            &counted_failure_line(
                                consecutive_failures,
                                cadence.max_failures,
                                busy.last_interval_bytes(),
                            ),
                        );
                    }
                }
                // Declare offline after MAX_FAILURES consecutive failed probes (~12-15s)
                // — requiring N>1 failures tolerates one transient miss under heavy load
                // so a busy-but-healthy tunnel is never false-killed (T-07-01).
                // FIX-D (killswitch-ON warm-up): don't declare tunnel-lost until the first
                // successful probe OR the warm-up grace elapses. The fail-closed killswitch
                // blocks our probe while the tunnel warms up (~up to 60s); the old ~12s
                // detect declared a false loss → recovery that also couldn't probe → hang.
                // With killswitch OFF the first probe succeeds in ~1s so this is a no-op.
                // 403-after-reconnect fix (FIX-D).
                let connected_secs_ago = connected_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(u64::MAX);
                let loss_armed =
                    crate::lifecycle::tunnel_loss_armed(connected_secs_ago, first_probe_success);
                let streak_hit = consecutive_failures >= cadence.max_failures;
                // D-01 / D-18: a run that lasted the cap is declared like a streak, behind the same
                // was_online and warm-up gates (DD-13).
                let cap_now = Instant::now();
                // D-20: the cap is judged after the probe finished and failed, and only a failed
                // full-budget probe (or a counted failure) can trigger it, so a declaration may
                // come up to one probe cycle after the 60 s mark.
                let cap_hit = busy_cap_reached(failed_run_since, cap_now)
                    && cap_probe_qualifies(busy_ignored, probe_budget);
                if declare_now(
                    streak_hit,
                    cap_hit,
                    was_online,
                    loss_armed,
                    cadence.armed_by_confirmation,
                    core_loss,
                ) {
                    // D-20: the cap decided this one, not the streak and not the core's mark.
                    let cap_only = cap_hit && !streak_hit && !core_loss;
                    let run_age = failed_run_since.map_or(Duration::ZERO, |since| {
                        cap_now.saturating_duration_since(since)
                    });
                    let failed_phrase = if cap_only {
                        format!("probes failed for {} s (cap)", run_age.as_secs())
                    } else {
                        format!("tunnel probes failed {}x", cadence.max_failures)
                    };
                    if core_loss {
                        // The episode is consumed by this verdict, so a handoff that does not take
                        // over cannot re-declare it on every iteration.
                        end_core_recovery_episode(&app);
                        if core_stuck {
                            end_core_down_episode(&app);
                            log_app(
                                "WARN",
                                "[connectivity] the core kept recovering for 15 s without connecting — declaring tunnel loss without a probe (V1)",
                            );
                        } else {
                            log_app(
                                "WARN",
                                "[connectivity] the core stayed in HTTP/3 recovery for 2 s and the traffic probe failed — declaring tunnel loss (G-36-2)",
                            );
                        }
                    }
                    // Classify the drop: server-silent, or the user's own uplink gone? This does
                    // NOT gate the offline decision (the tunnel probe already failed N times) — it
                    // picks the reason code, and the reason code decides whether «Авто-режим» may
                    // move the user to another server at all (`lifecycle::should_failover` accepts
                    // TUNNEL_LOST_REASON and nothing else).
                    //
                    // The signal is the PRESENCE OF A PHYSICAL ADAPTER, deliberately not a gateway
                    // probe. `check_adapter_online()` opens a TCP connection to `gateway:80`; its
                    // own doc says it is for «adapter recovery — VPN is disconnected». Here the core
                    // process is still ALIVE, with its WinTUN adapter, its routes and its
                    // fail-closed killswitch all installed, so that connection goes into the dead
                    // tunnel and fails unconditionally. It reported «gateway unreachable» for EVERY
                    // server-side drop — so every such drop was filed as `internet-lost`, took the
                    // wait-for-the-uplink recovery, and got a ONE-entry supervisor queue: ten
                    // attempts against the server that had just died, and no failover walk at all.
                    // That is the UAT test 1 (2026-08-26), whose log carries the
                    // contradiction in a single line: `adapter=present, gateway=unreachable`.
                    // Rationale + the trade in `lifecycle::drop_is_tunnel_lost`.
                    let adapter_present = uplink_present();
                    let reason = if crate::lifecycle::drop_is_tunnel_lost(adapter_present) {
                        TUNNEL_LOST_REASON
                    } else {
                        INTERNET_LOST_REASON
                    };
                    eprintln!("[connectivity] Tunnel appears down (reason={reason}) — telling frontend to disconnect VPN");
                    if cap_only {
                        log_app(
                            "WARN",
                            &cap_declaration_line(
                                run_age,
                                run_counted,
                                run_ignored,
                                busy.last_interval_bytes(),
                                last_dns,
                            ),
                        );
                    } else if !core_loss {
                        log_app(
                            "WARN",
                            &format!(
                                "[connectivity] Declaring offline after {} failed tunnel probes (reason={reason})",
                                cadence.max_failures
                            ),
                        );
                    }
                    // 2026-06-11 (user-requested drop diagnostics): ONE verdict line answering
                    // "did MY side break, or the path/server?" — the question a post-mortem log
                    // read could not answer before. Emitted on the vpn-log channel too so it lands
                    // in the in-window panel next to the sidecar lines, not only in the (opt-in)
                    // log file.
                    //
                    // The gateway probe still runs, but ONLY to enrich this line and only once the
                    // decision above is already made — it is a useful post-mortem fact and a
                    // misleading classifier, and this comment exists so the next reader does not
                    // promote it back. It is skipped entirely when the adapter is missing: that
                    // already settles the question, and probing a gateway that has no adapter to
                    // leave through would just cost the connect timeout.
                    //
                    // G-36-2: a fresh HTTP/3 session skips that probe too. It only colours this
                    // line and costs up to its connect timeout, which the fast path cannot spare.
                    // Neither can a core that is recovering, see `unless_core_stuck`.
                    let core_is_down = core_loss || down_for.is_some();
                    let skip_gateway = cadence.armed_by_confirmation || core_is_down;
                    let gateway_reachable = if adapter_present && !skip_gateway {
                        check_adapter_online().await
                    } else {
                        false
                    };
                    let verdict = if !adapter_present {
                        "[diagnose] drop verdict: adapter=missing — cause is LOCAL (PC / Wi-Fi / router side)"
                            .to_string()
                    } else if core_stuck {
                        "[diagnose] drop verdict: adapter=present, gateway=not-checked (core recovery), the core kept recovering for 15 s without connecting — treated as a server-side drop"
                            .to_string()
                    } else if core_loss {
                        "[diagnose] drop verdict: adapter=present, gateway=not-checked (core recovery), the core reported HTTP/3 recovery for 2 s and the traffic probe failed — treated as a server-side drop"
                            .to_string()
                    } else if core_is_down {
                        format!(
                            "[diagnose] drop verdict: adapter=present, gateway=not-checked (core recovery), {failed_phrase} — treated as a server-side drop"
                        )
                    } else if skip_gateway {
                        format!(
                            "[diagnose] drop verdict: adapter=present, gateway=not-checked (fresh HTTP/3 session), {failed_phrase} — treated as a server-side drop"
                        )
                    } else if gateway_reachable {
                        format!(
                            "[diagnose] drop verdict: adapter=present, gateway=reachable, {failed_phrase} — cause is OUTSIDE this PC (ISP path or server)"
                        )
                    } else {
                        // Adapter up, gateway silent. Treated as a server-side drop on purpose:
                        // with the core still holding a fail-closed killswitch this is what a
                        // healthy machine looks like from inside a dead tunnel, so the gateway
                        // result says nothing about the uplink here.
                        format!(
                            "[diagnose] drop verdict: adapter=present, gateway=unreachable (expected while the core still holds the killswitch), {failed_phrase} — treated as a server-side drop"
                        )
                    };
                    log_app("WARN", &verdict);
                    app.emit(
                        "vpn-log",
                        serde_json::json!({ "message": verdict, "level": "warn" }),
                    )
                    .ok();

                    // D-07: open the summary of this drop before either branch below runs. A loss
                    // the core's own recovery mark declared (G-36-2) reads as core recovery; the
                    // others follow the reason code. LC-04 / DET-03: timed from the earliest symptom:
                    // the first failed probe of the run (counted or ignored), the first counted
                    // failure of the streak or the start of the core's recovery.
                    // Owner check V1: a long recovery is dated from its first line, which the HTTP/3
                    // grace stamp may have restarted since.
                    let core_age = if core_stuck { down_for } else { recovering_for };
                    let core_since = core_age
                        .filter(|_| core_loss)
                        .and_then(|age| probe_started.checked_sub(age));
                    open_drop_draft_at(
                        &app,
                        // Owner check V1 retest: a core that never came back did not «recover by
                        // itself»; its drop is a tunnel that stopped passing traffic.
                        if core_loss && !core_stuck {
                            crate::drop_journal::DropCause::CoreRecovery
                        } else if reason == INTERNET_LOST_REASON {
                            crate::drop_journal::DropCause::InternetLost
                        } else {
                            crate::drop_journal::DropCause::TunnelLost
                        },
                        first_symptom(&[failed_run_since, first_failure_at, core_since]),
                    );

                    // 02-20 status-UX split: branch on the drop TYPE.
                    //
                    // INTERNET-LOST (local net gone, gateway also unreachable) →
                    // «Восстановление»: do NOT hand off to the bounded supervisor; run
                    // the recovery wait (Recovering, wait for the adapter, short test
                    // timeout → Error(recovery-timeout); on the net returning compose the
                    // «Переподключение» phase via the supervisor). This is the SLOW-path
                    // mirror of the fast uplink-loss short-circuit above.
                    if reason == INTERNET_LOST_REASON {
                        run_recovery_flow(&app, &vpn_status).await;
                        looks.begin(Instant::now());
                        consecutive_failures = 0;
                        first_failure_at = None;
                        failed_run_since = None;
                        run_counted = 0;
                        run_ignored = 0;
                        mirror_probe_run(&app, None);
                        was_online = false;
                        was_connected = false;
                        declared_since_connect = true;
                        continue;
                    }

                    // TUNNEL-LOST (server-silent drop, local net UP) → «Переподключение»:
                    // the ONE canonical offline path (02-18) — emit the disconnect event +
                    // hand off to the reconnect supervisor (gated on intent / CR-02 /
                    // generation, exactly as before), which retries bounded as
                    // Reconnecting + «Попытка N/N». If the supervisor took over, reset
                    // monitor state and resume polling; do NOT also run the adapter-
                    // recovery wait below (that is the fallback the supervisor replaces).
                    // The INTERNET-LOST branch above already `continue`d, so `reason` here is
                    // always TUNNEL_LOST_REASON — pass the matching enum variant (F10).
                    if declare_offline_and_handoff(
                        &app,
                        crate::commands::vpn::InternetStatusReason::TunnelLost,
                    ) {
                        consecutive_failures = 0;
                        first_failure_at = None;
                        failed_run_since = None;
                        run_counted = 0;
                        run_ignored = 0;
                        mirror_probe_run(&app, None);
                        was_online = false;
                        was_connected = false;
                        declared_since_connect = true;
                        continue;
                    }

                    // Fallback path (no AppState / no saved config / user disconnecting):
                    // keep the legacy adapter-recovery wait so the UI still gets a
                    // recovery signal. Now wait for the physical network adapter to come back.
                    let recovered = await_adapter_recovery(&app, &vpn_status).await;
                    looks.begin(Instant::now());

                    // Reset state for next monitoring cycle
                    consecutive_failures = 0;
                    first_failure_at = None;
                    failed_run_since = None;
                    run_counted = 0;
                    run_ignored = 0;
                    mirror_probe_run(&app, None);
                    was_online = recovered;
                    // WR-05: re-arm the post-connect grace skip. If recovery exited
                    // because the user reconnected externally (vpn_up already true),
                    // leaving was_connected=true would bypass the "skip first check
                    // cycle after connect" grace period, letting the monitor probe a
                    // freshly-restarted DNS proxy and false-positive an offline drop
                    // right after a recovery-driven reconnect. Resetting it forces the
                    // next connected cycle to re-arm the grace skip.
                    was_connected = false;
                    declared_since_connect = true;
                }
            }
        }
    });
}

/// Stable, secret-free ASCII reason code for the terminal "couldn't reconnect"
/// failure (D-02). This is the value the supervisor passes to `set_vpn_status` on
/// give-up — NEVER a Russian display string (CLAUDE.md i18n rule + D-09/D-29). The
/// user-facing wording lives as the `errors.reconnect_gave_up` i18n key on the
/// frontend, which maps this code to the localized message.
pub const RECONNECT_GAVE_UP_REASON: &str = "reconnect-gave-up";

/// Stable, secret-free ASCII reason code emitted when ONE pass through the participating
/// failover servers finished and none of them answered (Phase 28 D-05).
///
/// A FIXED lowercase-kebab token — never Cyrillic, never a server name, never a config path, and
/// never derived from anything the sidecar or the manifest prints (D-09/D-29). The frontend maps
/// it to the localized «ни один сервер не отвечает» wording at its presentation boundary; the
/// user never sees this string.
///
/// Reusing `RECONNECT_GAVE_UP_REASON` here is FORBIDDEN. That code means «this one server would
/// not come back»; this one means «none of your servers answered». Collapsing the two into one
/// message is exactly the loss of distinction 27 D-15 is fixing on the other side of the app, and
/// it would leave a person unable to tell a broken server from a broken network. It follows
/// `RECOVERY_TIMEOUT_REASON`'s precedent: a distinct code per distinct honest failure.
///
/// TRANSIENT, like every other drop code — a later attempt may succeed once a server returns, so
/// it must never appear in `lifecycle::is_terminal_reason`.
pub const FAILOVER_EXHAUSTED_REASON: &str = "failover-exhausted";

/// Which give-up code does this walk deserve? (D-05)
///
/// Pure so the «a one-server queue still reports `reconnect-gave-up`» rule is an assertion rather
/// than an if-statement buried in the supervisor's terminal arm.
pub fn give_up_reason(queue_exhausted: bool) -> &'static str {
    if queue_exhausted {
        FAILOVER_EXHAUSTED_REASON
    } else {
        RECONNECT_GAVE_UP_REASON
    }
}

/// Which code does the terminal write carry — the RECORDED cause, or the generic give-up?
/// (D-02, 30.1 milestone review blocker 2)
///
/// `give_up_reason` above answers «how did this walk end». It cannot answer «why», because a
/// walk that ends the same way can end it for reasons that send the user to different screens.
/// A corrupt `routing_rules.json` fails every candidate identically; reporting «ни один сервер
/// не ответил» would send somebody to check their servers when their servers are fine and their
/// rule list is the thing that needs repairing.
///
/// **THE ALLOWLIST IS NARROW ON PURPOSE, AND IT MUST STAY THAT WAY.** Only values with a
/// presentation row are preferred. The recorded cause also carries the C++ core's own fixed English
/// phrases («Authorization failed», «Failed to start VPN tunnel»…) — see
/// `lifecycle::is_terminal_reason`, which matches on exactly those strings. Preferring "any
/// recorded cause" would put one of those English sentences into `set_vpn_status`, and the
/// presentation boundary passes unmapped values through UNCHANGED by design (`vpnEventHelpers.ts`,
/// the SAFETY-03 seam). The result would be raw English on a Russian screen — a localisation
/// regression introduced by a truthfulness fix, which is a bad trade in both directions. Widening
/// this list therefore means proving the new value has a row in `REASON_CODE_I18N` /
/// `CORE_MESSAGE_I18N` first.
///
/// The second preferred value is `ADAPTER_CREATION_FAILED_REASON` (WR-01, G-03.1-7): a fixed
/// English phrase that DOES have such a row (`errors.wintun_missing`), and the honest diagnosis
/// when the supervisor's bounded adapter retries ran out — «Windows did not create the adapter»
/// sends the person to the adapter, «сервер не вернулся» would send them to a server that is fine.
///
/// Pure, and its truth table is exhaustive, because the guard above is only worth what its test
/// is worth.
pub fn terminal_reason_for_give_up(recorded: Option<&str>, queue_exhausted: bool) -> &'static str {
    match recorded {
        Some(c) if c == crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON => {
            crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON
        }
        Some(c) if c == crate::lifecycle::CORE_VERSION_MISMATCH_REASON => {
            crate::lifecycle::CORE_VERSION_MISMATCH_REASON
        }
        // The PC itself had no network: no server is to blame.
        Some(c) if c == crate::lifecycle::RECOVERY_TIMEOUT_REASON => {
            crate::lifecycle::RECOVERY_TIMEOUT_REASON
        }
        Some(c) if c == crate::lifecycle::ROUTING_RULES_APPLY_FAILED_REASON => {
            crate::lifecycle::ROUTING_RULES_APPLY_FAILED_REASON
        }
        Some(c) if c == crate::lifecycle::ROUTING_DATA_UNAVAILABLE_REASON => {
            crate::lifecycle::ROUTING_DATA_UNAVAILABLE_REASON
        }
        Some(c) if c == crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON => {
            crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON
        }
        Some(c) if c == crate::lifecycle::ADAPTER_CREATION_FAILED_REASON => {
            crate::lifecycle::ADAPTER_CREATION_FAILED_REASON
        }
        // The one server answered and refused the login, or showed a certificate nobody trusts. The
        // phrase of the core's log leaves as its code, both have a row in the reason map. After a
        // walk the slot holds the last server's word alone, and the report names each one.
        Some(
            crate::lifecycle::AUTHORIZATION_FAILED_PHRASE
            | crate::lifecycle::CORE_AUTH_FAILED_REASON,
        ) if !queue_exhausted => crate::lifecycle::CORE_AUTH_FAILED_REASON,
        Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON) if !queue_exhausted => {
            crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON
        }
        // WR-03: a forced Kill Switch edit that could not be made; has a row in the reason map
        // (`session-override-failed`), and sends the person to the local folder, not a server.
        Some(c) if c == crate::session_override::SESSION_OVERRIDE_FAILED => {
            crate::session_override::SESSION_OVERRIDE_FAILED
        }
        // A one-server walk that ended on its own profile (gone, unreadable, or without its
        // password): each code has a row in the reason map and sends the person to the profile.
        // On an exhausted queue the slot holds only the last tried candidate's cause, so the walk
        // keeps its own answer and the per-step report names the profile.
        Some(crate::session_override::PROFILE_INVALID) if !queue_exhausted => {
            crate::session_override::PROFILE_INVALID
        }
        Some(crate::session_override::PROFILE_MISSING) if !queue_exhausted => {
            crate::session_override::PROFILE_MISSING
        }
        Some(crate::session_override::PROFILE_PASSWORD_MISSING) if !queue_exhausted => {
            crate::session_override::PROFILE_PASSWORD_MISSING
        }
        Some(crate::session_override::PROFILE_ENDPOINT_CHANGED) if !queue_exhausted => {
            crate::session_override::PROFILE_ENDPOINT_CHANGED
        }
        _ => give_up_reason(queue_exhausted),
    }
}

/// Outcome of one run of the bounded reconnect loop (D-02 / D-04).
///
/// Returned by the pure-ish `run_reconnect_loop` core so the tests can assert the
/// terminal state WITHOUT a real sidecar (RESEARCH Wave 0 — "inject a try-connect
/// closure"). The production `start_reconnect_supervisor` maps each outcome to a
/// `set_vpn_status` write (Recovered → already Connected; GaveUp → terminal Error
/// with the reason code; Aborted → leave the session alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorOutcome {
    /// A respawn reached `Connected` within the attempt window — recovery done.
    Recovered,
    /// All `RECONNECT_MAX_ATTEMPTS` failed — caller surfaces the terminal Error
    /// carrying `RECONNECT_GAVE_UP_REASON`.
    GaveUp,
    /// A local failure shared by every server, such as an incompatible engine.
    /// Stop the whole failover walk and preserve the recorded diagnosis.
    TerminalFailure,
    /// The user disconnected, or the captured generation was advanced by a manual
    /// reconnect / disconnect — the supervisor is stale and must NOT act (D-04 +
    /// stale-actor guard). No respawn, no status-write.
    Aborted,
}

/// The bounded, fast-fail, generation-guarded reconnect loop — factored as a
/// pure-ish async core so it runs in unit tests with injected closures instead of
/// a real sidecar (RESEARCH Wave 0 Gaps).
///
/// Behavior (D-02 / D-04 / fast-fail):
/// - Loops `attempt` over `1..=max_attempts` (no inline number, and no longer the bare const).
///   28-02: the budget is a PER-CALL parameter because one failover candidate gets
///   `lifecycle::FAILOVER_ATTEMPTS_PER_CANDIDATE` while the internet-lost recovery path and the
///   failover-disabled path keep `RECONNECT_MAX_ATTEMPTS` (D-01). The const itself was NOT
///   lowered: doing so would silently change the recovery path too, dropping the reboot-recovery
///   guarantee on a drop where no other server can help anyway.
/// - BEFORE each attempt re-checks intent + generation: if `user_disconnected()`
///   OR `!is_current_generation(captured_generation, live_generation())`, returns
///   `Aborted` immediately — a user disconnect or a manual reconnect that bumped
///   the generation neutralizes this (possibly stale) supervisor.
/// - Marks the session `Reconnecting` (via `on_reconnecting`) and runs
///   `try_connect(attempt)`, which yields `(succeeded, elapsed, failure_reason)`.
/// - On success → `Recovered` (no terminal Error).
/// - On a failure whose `failure_reason` is `is_terminal_reason` (invalid creds /
///   bad config / missing adapter) → `GaveUp` IMMEDIATELY, WITHOUT burning the
///   remaining attempts (02-10, T-10-03): a retry cannot fix it, so surface the
///   honest error now instead of after ~45s of pointless retries.
/// - On a transient failure: if `is_fast_fail(elapsed)` the respawn died instantly →
///   count it WITHOUT sleeping the full window; otherwise `sleep(RECONNECT_INTERVAL)`
///   before the next attempt. The last attempt never sleeps.
/// - After the loop exhausts the budget → `GaveUp`.
///
/// `try_connect` is `FnMut` returning a boxed future so the closure can hold
/// mutable test state (attempt counter) and so the real path can `.await` the
/// respawn + connected-wait inside it. It yields the failure REASON (the specific
/// Error the attempt landed, read from `last_error`) so the loop can tell a terminal
/// failure apart from a transient one. The `sleep` closure is injected too so the
/// fast-fail test can prove the full window is skipped without real time passing.
async fn run_reconnect_loop<TC, TCFut, UD, LG, RC, SL, SLFut>(
    captured_generation: u64,
    max_attempts: u32,
    mut try_connect: TC,
    user_disconnected: UD,
    live_generation: LG,
    mut on_reconnecting: RC,
    mut sleep_interval: SL,
) -> SupervisorOutcome
where
    TC: FnMut(u32) -> TCFut,
    TCFut: std::future::Future<Output = (bool, Duration, Option<String>)>,
    UD: Fn() -> bool,
    LG: Fn() -> u64,
    RC: FnMut(u32),
    SL: FnMut() -> SLFut,
    SLFut: std::future::Future<Output = ()>,
{
    // WR-01: attempts of THIS call that ended on the WinTUN adapter reason (per candidate — a walk
    // calls the loop once per server).
    let mut adapter_failures: u32 = 0;
    for attempt in 1..=max_attempts {
        // D-04 + a user-initiated disconnect, or a generation that was
        // advanced by a manual reconnect / disconnect, means we no longer own this
        // session — abort before any respawn / status-write.
        if user_disconnected()
            || !crate::lifecycle::is_current_generation(captured_generation, live_generation())
        {
            return SupervisorOutcome::Aborted;
        }

        // Mark the session as Reconnecting for THIS attempt (D-03 — routed through
        // the single mutator by the caller's `on_reconnecting`).
        on_reconnecting(attempt);

        let (succeeded, elapsed, failure_reason) = try_connect(attempt).await;
        if succeeded {
            // T-31: a user disconnect can land WHILE `try_connect` (the real
            // respawn_and_wait) is in flight — the respawn then connects and would
            // report Recovered, flipping the session back to Connected against the
            // user's wish (the double-press UAT bug). The pre-attempt guard at the top
            // of the loop cannot catch this because the disconnect arrives mid-attempt.
            // Re-check intent NOW, after the success: if the user requested a
            // disconnect, the respawned-and-connected sidecar must NOT win — return
            // Aborted so the supervisor tears it down to a clean Disconnected.
            //
            // FB-01 (Phase-28 review): the SAME re-check must also ask the generation,
            // and until now it did not — the pre-attempt guard above asked both facts, this one
            // asked only intent. That asymmetry is reachable and it is not a disconnect race, it
            // is a CONNECT race. The user watching «Переподключение…» clicks server B's card
            // mid-walk; `vpn_connect(B)` bumps the generation, FAB-R1 correctly makes this walk's
            // C-child refuse to store and die — but `respawn_and_wait` polls the SHARED status
            // arc with no notion of WHOSE `Connected` it is watching, so it sees B come up and
            // reports success. Without this clause the walk concluded «Recovered on candidate C»,
            // emitted the failover `vpn-flow`, and the window adopted C while the tunnel ran B:
            // Rust says B, the UI says C, the user is on B. The store was guarded by FAB-R1 and
            // the CLASSIFICATION was left open; this closes it on the same two facts.
            if user_disconnected()
                || !crate::lifecycle::is_current_generation(captured_generation, live_generation())
            {
                return SupervisorOutcome::Aborted;
            }
            return SupervisorOutcome::Recovered;
        }

        // 02-10 (T-10-03): a TERMINAL failure (bad creds / bad config / missing
        // adapter) will fail identically on every retry — short-circuit the bounded
        // loop and surface the honest Error now, instead of burning the remaining
        // attempts. Only the specific never-recoverable reasons match; transient
        // failures fall through to the normal retry path below.
        // A future certificate can belong to this server alone. Its terminal
        // classification below stops retries of this candidate, then permits
        // the bounded walk to try another saved server.
        // A PC without a network is no candidate's fault either way: the walk ends with it.
        if matches!(
            failure_reason.as_deref(),
            Some(
                crate::lifecycle::CORE_VERSION_MISMATCH_REASON
                    | crate::lifecycle::RECOVERY_TIMEOUT_REASON
            )
        ) {
            return SupervisorOutcome::TerminalFailure;
        }
        if failure_reason
            .as_deref()
            .is_some_and(crate::lifecycle::is_terminal_reason)
        {
            log_app(
                "INFO",
                "[reconnect] terminal failure reason — short-circuiting retries (02-10)",
            );
            return SupervisorOutcome::GaveUp;
        }

        // WR-01 (G-03.1-7): a respawn that died because Windows did not create the WinTUN adapter
        // is transient, so it is retried — but with the SAME small number of core starts a first
        // connect gets, not the whole reconnect budget. A persistent adapter fault (a driver
        // blocked by policy or an antivirus) would otherwise keep the card on «Переподключение»
        // for about three minutes per candidate and then end on a generic reason. Only attempts
        // that landed the adapter reason count here; the final Error keeps it
        // (`terminal_reason_for_give_up`).
        if failure_reason.as_deref() == Some(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON) {
            adapter_failures += 1;
            if crate::lifecycle::adapter_supervised_budget_spent(adapter_failures) {
                log_app(
                    "INFO",
                    &format!(
                        "[reconnect] WinTUN adapter not created in {adapter_failures} attempts — giving up with the adapter reason (G-03.1-7)"
                    ),
                );
                return SupervisorOutcome::GaveUp;
            }
        }

        // Failure. If the respawn died sooner than FAST_FAIL_GRACE it was an instant
        // death (missing/instantly-crashing binary) — count the failure NOW and skip
        // the inter-attempt sleep so 3 instant deaths don't waste ~1 minute
        // (fast-fail). Otherwise wait the snappy interval before the next try. The
        // last attempt never sleeps (we're about to give up).
        let is_last = crate::lifecycle::gave_up(attempt, max_attempts);
        if !is_last && !crate::lifecycle::is_fast_fail(elapsed) {
            sleep_interval().await;
        }
    }

    SupervisorOutcome::GaveUp
}

/// What one walk over the failover queue ended up doing (Phase 28 D-02 / D-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailoverWalkResult {
    /// The terminal outcome of the LAST candidate the walk ran.
    pub outcome: SupervisorOutcome,
    /// Zero-based index of the candidate the walk stopped on — index 0 is the origin, so a
    /// `Recovered` at index 0 means «the server the user chose came back», and any higher index
    /// means the user was moved and the frontend has a switch to announce (27 D-04).
    pub candidate_index: usize,
    /// True only when EVERY candidate of a MULTI-candidate queue gave up — the D-05 exhaustion
    /// that earns `FAILOVER_EXHAUSTED_REASON`. A one-entry queue giving up is an ordinary
    /// reconnect give-up and stays false, so the two failures never collapse into one message.
    pub queue_exhausted: bool,
}

impl FailoverWalkResult {
    /// Is the recorded cause the word of another server than the lost one? The slot holds that of
    /// the last server tried. A walk can also end on another server without an exhausted queue: when
    /// «Авто-режим» is switched off on the way.
    fn cause_is_of_another_server(&self) -> bool {
        self.queue_exhausted || self.candidate_index != 0
    }

    /// The code the walk ends with. What another server said is never told about the lost one.
    fn give_up_reason(&self, recorded: Option<&str>) -> &'static str {
        match terminal_reason_for_give_up(recorded, self.cause_is_of_another_server()) {
            FAILOVER_EXHAUSTED_REASON => give_up_reason(self.queue_exhausted),
            // The clock of the PC is wrong only where every server says so.
            crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON
                if self.cause_is_of_another_server() && !self.queue_exhausted =>
            {
                give_up_reason(false)
            }
            reason => reason,
        }
    }
}

/// The outer queue walk (Phase 28 D-02 / D-05 / D-06), factored as a pure-ish async core so it
/// runs in unit tests against a scripted `run_one_candidate` — no sidecar, no network, no clock —
/// exactly the way `run_reconnect_loop` is already tested.
///
/// Behaviour:
/// - Runs the candidates of `order`, places in the queue (`lifecycle::walk_order`). `Recovered` and
///   `Aborted` stop the walk immediately; `GaveUp` advances to the next server. When the list runs
///   out the walk stops: ONE pass, never a silent second lap (D-05) — a quiet infinite retry leaves a person unable to tell a broken app from
///   a broken network.
/// - **Re-checks ownership on every ADVANCE**, via `advance_allowed`, not only on every attempt
///   inside `run_reconnect_loop`. An advance connects to a DIFFERENT config, which is closer to a
///   `vpn_connect` than to a retry, so a stale walk that kept going would spawn a sidecar for a
///   session someone else already owns — the «застряло на Подключено» phantom class.
/// - Offers **no teardown seam**: nothing in this signature can release the sidecar, so traffic
///   cannot escape the tunnel between candidates (D-06 / T-28-05). The single teardown belongs to
///   the caller's terminal arm, after the walk has returned.
///
/// The generation question this loop deliberately does NOT ask: whether an advance should
/// RE-CAPTURE the session generation. It must not. `respawn_sidecar` never bumps
/// `connection_generation` (it says so in its own doc comment — the supervisor owns the generation
/// it captured at the drop), so the whole walk runs under ONE captured value. Re-capturing at each
/// advance would make `lifecycle::respawn_may_store(captured, live, …)` read `captured == live`
/// unconditionally and quietly neuter the FAB-R1 store guard — the walk would adopt a generation
/// bumped by someone else's `vpn_connect(B)` and store a second live sidecar beside it, two cores
/// fighting over the WinTUN adapter and the fail-closed killswitch. `respawn_may_store` is the
/// predicate that proves it: it is only meaningful while `captured` stays frozen at the drop.
/// `advance_allowed` therefore compares the live generation against that SAME frozen value.
async fn run_failover_walk<RC, RCFut, AG>(
    order: &[usize],
    mut run_one_candidate: RC,
    advance: AG,
) -> FailoverWalkResult
where
    RC: FnMut(usize) -> RCFut,
    RCFut: std::future::Future<Output = SupervisorOutcome>,
    AG: Fn() -> crate::lifecycle::FailoverAdvance,
{
    use crate::lifecycle::FailoverAdvance;
    let mut last = 0usize;
    let mut passed_over = false;
    for (turn, &index) in order.iter().enumerate() {
        // Every advance re-proves ownership before touching a different server.
        let refused = match (turn, index) {
            (0, 0) => None,
            _ => match advance() {
                FailoverAdvance::Allowed => None,
                FailoverAdvance::NotOurs => Some(SupervisorOutcome::Aborted),
                // The lost server is no switch: it keeps its turn when that is still to come.
                FailoverAdvance::SwitchedOff if index == 0 => None,
                FailoverAdvance::SwitchedOff if order[turn..].contains(&0) => {
                    passed_over = true;
                    continue;
                }
                FailoverAdvance::SwitchedOff => Some(SupervisorOutcome::GaveUp),
            },
        };
        if let Some(outcome) = refused {
            return FailoverWalkResult {
                outcome,
                candidate_index: last,
                queue_exhausted: false,
            };
        }

        let outcome = run_one_candidate(index).await;
        match outcome {
            SupervisorOutcome::Recovered
            | SupervisorOutcome::Aborted
            | SupervisorOutcome::TerminalFailure => {
                return FailoverWalkResult {
                    outcome,
                    candidate_index: index,
                    queue_exhausted: false,
                };
            }
            // A GaveUp is per-CANDIDATE, including the terminal-reason short-circuit inside
            // `run_reconnect_loop`: bad credentials in server A's config say nothing about
            // server B, so a terminal failure ends that candidate, not the walk.
            SupervisorOutcome::GaveUp => last = index,
        }
    }

    FailoverWalkResult {
        outcome: SupervisorOutcome::GaveUp,
        candidate_index: last,
        // Only a real WALK can exhaust a queue. A one-entry queue (failover off, internet-lost
        // recovery, a sidecar exit) gave up on one server and must keep saying so.
        queue_exhausted: order.len() > 1 && !passed_over,
    }
}

/// What the progress line shows for a walk step: `(shown, total, walking)` (E-13).
///
/// A step that moves off the origin (another server, or the single new try of the lost one) reports
/// its own place in the walk and `walking = true`, so the line names a server. The origin
/// step reports the retry counter of the SAME server («Попытка 3 из 10») and `walking = false`:
/// naming the server the user is already on would add a word and no information.
fn step_progress(
    label: &crate::lifecycle::StepLabel,
    attempt: u32,
    budget: u32,
) -> (u32, u32, bool) {
    use crate::lifecycle::StepLabel;
    match label {
        StepLabel::Candidate { position, total } => (*position, *total, true),
        StepLabel::Origin => (attempt, budget, false),
        StepLabel::Http2Origin | StepLabel::AnsweringOrigin => (1, 1, true),
    }
}

/// Is the lost session's profile an HTTP/3 one? Only a profile that literally says `http3` counts:
/// `auto` is left to the core's own pinger (it picks the protocol where the app cannot see it) and
/// unknown facts never earn the D-07 HTTP/2 step (E-13).
fn origin_is_http3(facts: Option<&crate::session_override::SessionFacts>) -> bool {
    facts.is_some_and(|f| f.protocol == crate::session_override::ProfileProtocol::Http3)
}

/// The protocol reconnect attempt `attempt` of this step connects with (D-07, D-08).
///
/// A step that alternates (the one-entry queue after a server drop on an HTTP/3 origin) flips
/// between the profile's own protocol and HTTP/2, starting with the profile's. Once the session is
/// pinned to HTTP/2 for this very server the alternation stops: the copy applies HTTP/2 through
/// `http2_for`, so the step's own protocol is returned and nothing flips back to HTTP/3 behind the
/// pin (E-13).
fn attempt_protocol(
    step: &crate::lifecycle::WalkStep,
    attempt: u32,
    pinned: bool,
) -> crate::lifecycle::StepProtocol {
    if step.alternate_protocols && !pinned {
        crate::lifecycle::alternating_protocol(attempt)
    } else {
        step.protocol
    }
}

/// Is the live session pinned to HTTP/2 for this candidate's server (D-09, E-13)? Read from the
/// session context at the moment of the attempt, so a pin set by an earlier recovery of this very
/// session is seen and a manual connect that cleared it is too.
fn http2_pinned(app: &tauri::AppHandle, candidate: &str) -> bool {
    let key = crate::lifecycle::canonical_path_key(candidate);
    app.try_state::<crate::commands::AppState>()
        .is_some_and(|state| {
            state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .overrides
                .http2_for
                .as_deref()
                == Some(key.as_str())
        })
}

/// The kind of walk a drop reason starts. Only a tunnel loss (the server went silent) is a
/// `ServerDrop`; an internet-lost drop is a local cause and must never alternate protocols (O-6).
fn kind_for_drop(reason_code: &str) -> crate::lifecycle::WalkKind {
    if reason_code == TUNNEL_LOST_REASON {
        crate::lifecycle::WalkKind::ServerDrop
    } else {
        crate::lifecycle::WalkKind::LocalProcessDeath
    }
}

/// What the lost server's own answer makes of a drop. Only an answer counts: a server that is silent,
/// or that could not be asked, is left at once.
fn kind_after_answer(
    kind: crate::lifecycle::WalkKind,
    answer: &crate::commands::ping::PingResult,
) -> crate::lifecycle::WalkKind {
    match answer {
        crate::commands::ping::PingResult::Ok { .. } => crate::lifecycle::WalkKind::SessionLoss,
        _ => kind,
    }
}

/// Which side broke the connection, for whoever reads the log later. No address in it (D-29).
fn lost_server_answer_line(answer: &crate::commands::ping::PingResult) -> String {
    use crate::commands::ping::PingResult;
    match answer {
        PingResult::Ok { ms } => format!(
            "[reconnect] the lost server accepts a connection when asked directly ({ms} ms) - it runs, whether it lets the VPN in is not known yet"
        ),
        PingResult::Unreachable => {
            "[reconnect] the lost server does not answer when asked directly".to_string()
        }
        PingResult::NoData => {
            "[reconnect] the lost server could not be asked directly".to_string()
        }
    }
}

async fn ask_lost_server_and_log(config_path: &str) -> crate::commands::ping::PingResult {
    let answer = crate::commands::ping::ask_lost_server(config_path).await;
    log_app("INFO", &lost_server_answer_line(&answer));
    answer
}

/// D-11: did the walk land on another server with a Kill Switch the profile itself has off? Only
/// then the user is told: a landing on the lost server itself, or on a profile that has it on, kept
/// nothing the profile did not already do.
fn landed_with_kept_killswitch(
    facts: Option<&crate::session_override::SessionFacts>,
    index: usize,
) -> bool {
    index > 0 && facts.is_some_and(|f| f.killswitch_forced)
}

/// T-31: does an aborted supervisor have to end the session the user has disconnected?
///
/// Not if the user has already pressed connect again. Only the connect doors write `Connecting`,
/// and they clear the intent of the previous disconnect a moment later, so for that moment both are
/// true, and the session belongs to the new connect.
fn abort_releases_session(user_disconnect_requested: bool, live_status: VpnStatus) -> bool {
    user_disconnect_requested && live_status != VpnStatus::Connecting
}

/// E-15 / D-14: raise or drop the walk's notification hold in the live session. The hold makes the
/// notification writer skip the plates of intermediate candidates; one plate per walk is the landing
/// one or the single «all failed» one.
fn set_notify_hold(app: &tauri::AppHandle, hold: bool) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify_hold = hold;
    }
}

/// The lost core came back before the first step of a walk, so nobody else is tried. For a queue of
/// one server there is nothing to end.
fn end_unstarted_walk(app: &tauri::AppHandle, generation: u64) {
    set_notify_hold(app, false);
    close_walk_report(app, generation, false);
}

/// D-14: the notes the walk's terminal plate carries. A pass over several candidates that found
/// nobody says so; a single-server give-up keeps today's plate with no note (E-15).
fn terminal_plate_notes(queue_exhausted: bool) -> Vec<crate::notify::PlateNote> {
    if queue_exhausted {
        vec![crate::notify::PlateNote::FailoverExhausted]
    } else {
        Vec::new()
    }
}

/// D-09 / E-13: remember, in the live session only, which protocol the walk landed on.
///
/// An HTTP/2 attempt pins `http2_for` to the server it landed on, so the app's own reconnects of
/// that server stay on HTTP/2 until the user disconnects or switches by hand (T-36-21: the pin lives
/// in `session_context` and is never written to the profile). Landing on another server on its own
/// protocol drops the pin. Skipped when the session is no longer ours (a manual connect or a
/// disconnect got in first): that session's overrides are not this walk's to edit.
///
/// The log says why in two places (D-09): a fixed English line for `app.log` and the localized
/// sentence for the activity log panel. Fixed sentences only: no server name, no path (T-36-22).
fn record_recovery_protocol(
    app: &tauri::AppHandle,
    generation: u64,
    landed_path: &str,
    index: usize,
    protocol: crate::lifecycle::StepProtocol,
) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let user_intent = *state
        .disconnecting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        || state.user_disconnect_requested.load(Ordering::SeqCst);
    let still_ours = crate::lifecycle::is_current_generation(
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    );
    if user_intent || !still_ours {
        return;
    }
    {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ctx.overrides = crate::session_override::overrides_after_recovery(
            &ctx.overrides,
            protocol,
            &crate::lifecycle::canonical_path_key(landed_path),
            index,
        );
    }
    if protocol == crate::lifecycle::StepProtocol::Http2 {
        log_app(
            "INFO",
            "[reconnect] reconnected over HTTP/2 after HTTP/3 failed",
        );
        let ru = crate::tray::get_locale(app) == "ru";
        app.emit(
            "vpn-log",
            serde_json::json!({
                "message": crate::session_override::session_note_text(
                    crate::session_override::SessionNote::Http2Fallback,
                    ru,
                ),
                "level": "info",
            }),
        )
        .ok();
    }
}

/// E-07: the skip code for one walk step whose profile is gone or broken, `None` when the step
/// runs. Only a step that would actually respawn past the origin is prechecked: the origin is the
/// live session's own profile, and a step with no attempts spawns nothing. `precheck` is lazy so
/// the file is read only when the question is asked.
fn skip_code_for_step(
    index: usize,
    step: &crate::lifecycle::WalkStep,
    precheck: impl FnOnce() -> Result<(), &'static str>,
) -> Option<&'static str> {
    if index == 0 || step.attempts == 0 {
        return None;
    }
    precheck().err()
}

/// D-15: the manifest id of the server whose profile lives at `path`, matched by the canonical path
/// key so `\\?\C:\..`, other slashes and other letter case all name the same server. `entries` are
/// `(id, path)` pairs. `None` when no entry matches (the server was removed meanwhile).
fn find_config_id<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    path: &str,
) -> Option<String> {
    let key = crate::lifecycle::canonical_path_key(path);
    entries
        .into_iter()
        .find(|(_, entry_path)| crate::lifecycle::canonical_path_key(entry_path) == key)
        .map(|(id, _)| id.to_string())
}

/// D-15: the manifest id of the server at `path`, `None` when the manifest is unreadable or no
/// longer lists it. The id is what the report carries; the screen resolves the name from it.
pub(crate) fn config_id_for_path(path: &str) -> Option<String> {
    let manifest = crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir()).ok()?;
    find_config_id(
        manifest
            .configs
            .iter()
            .map(|c| (c.id.as_str(), c.path.as_str())),
        path,
    )
}

/// D-07: the draft of a drop declared now: the live server's manifest id, the protocol the session
/// actually runs (`protocol_in_use` stores the `Option` as it is, no mapping) and how long the
/// connection had lasted. `None` without app state. A separate builder, so the core self-recovery
/// of 37.1-19 builds its draft the same way. The manifest is read before the session lock is
/// taken, and nothing awaits under it.
pub(crate) fn drop_draft_for(
    app: &tauri::AppHandle,
    cause: crate::drop_journal::DropCause,
) -> Option<crate::drop_journal::DropDraft> {
    drop_draft_at(app, cause, None)
}

/// The session facts a journal entry carries: the live server's manifest id, the protocol the
/// session actually runs and how long it had lasted at a given instant.
struct EntryFacts {
    server_id: Option<String>,
    protocol: Option<crate::drop_journal::ProtocolInUse>,
    session_secs: Option<u64>,
}

/// The facts of the live session at `at`; `None` without app state. The manifest is read before
/// the session lock is taken, and nothing awaits under it.
fn entry_facts_at(app: &tauri::AppHandle, at: Instant) -> Option<EntryFacts> {
    let state = app.try_state::<crate::commands::AppState>()?;
    let config_path = state
        .config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let server_id = config_path.as_deref().and_then(config_id_for_path);
    let ctx = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Some(EntryFacts {
        server_id,
        protocol: ctx.facts.as_ref().and_then(|facts| {
            crate::session_override::protocol_in_use(facts, ctx.core_runs_http2_after_recovery)
        }),
        session_secs: crate::session_override::session_secs_at(&ctx, at),
    })
}

/// LC-04: the draft of a drop declared now whose outage began at `first_symptom` (`None`: now).
/// The session length runs to the symptom, not to the declaration.
pub(crate) fn drop_draft_at(
    app: &tauri::AppHandle,
    cause: crate::drop_journal::DropCause,
    first_symptom: Option<Instant>,
) -> Option<crate::drop_journal::DropDraft> {
    let now = Instant::now();
    let symptom = first_symptom.unwrap_or(now).min(now);
    let facts = entry_facts_at(app, symptom)?;
    Some(crate::drop_journal::DropDraft::open_at(
        facts.server_id,
        facts.protocol,
        facts.session_secs,
        cause,
        symptom,
        now,
    ))
}

/// D-05 / D-17: write one closed near-drop episode: the entry goes through the journal (kind
/// near-drop: no `drop-recorded` event, no notice, no plate, no card change, D-06), one INFO line
/// says so, and a short kept core excerpt is requested from 15 s before the first failed probe
/// (DIAG-01 / L-10; not for a near-drop the journal skipped, WR-04). The excerpt request is a non-blocking push whose answer is ignored, and
/// nothing is kept while full logs are off.
fn record_near_drop(app: &tauri::AppHandle, run_start: Instant, run_end: Instant) {
    let now = Instant::now();
    let Some(facts) = entry_facts_at(app, run_start) else {
        return;
    };
    let entry = crate::drop_journal::near_drop_entry(
        facts.server_id,
        facts.protocol,
        facts.session_secs,
        run_start,
        run_end,
        now,
    );
    let journaled = crate::drop_journal::record(&entry, Some(app));
    log_app(
        "INFO",
        &near_drop_line(run_end.saturating_duration_since(run_start)),
    );
    // WR-04: a near-drop the journal skipped (over its hourly rate) keeps no excerpt, which nothing
    // would refer to.
    if journaled {
        let since =
            near_drop_excerpt_since(local_time_of(Some(run_start), now, chrono::Local::now()));
        let _ = crate::logging::request_core_snapshot(crate::logging::ExcerptKind::NearDrop, since);
    }
}

/// DIAG-01: the local time of a first symptom, from the monotonic clock (`None`: now). The same
/// reckoning as `DropDraft::open_at`, so the excerpt starts where the draft's own time does.
fn local_time_of(
    symptom: Option<Instant>,
    now: Instant,
    now_local: chrono::DateTime<chrono::Local>,
) -> chrono::DateTime<chrono::Local> {
    let before = symptom.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
    now_local - chrono::Duration::from_std(before).unwrap_or_else(|_| chrono::Duration::zero())
}

/// DIAG-01: where a drop's kept core excerpt starts. The excerpt reaches back as far as the
/// writer's ring still holds, up to about 3 minutes before the first symptom's declaration;
/// `logging` trims it from its oldest lines to `excerpt_cap_bytes` and its header states the range
/// really kept. The report's 60 s `CORE_LEAD` is a separate, shorter view inside its line budget
/// (DIAG-03); the longer stretch stays in the kept file.
fn excerpt_since(
    first_symptom: chrono::DateTime<chrono::Local>,
) -> chrono::DateTime<chrono::Local> {
    first_symptom
        - chrono::Duration::from_std(crate::logging::CORE_RING_MAX_AGE)
            .unwrap_or_else(|_| chrono::Duration::zero())
}

/// D-07: a drop was declared (or the current core exited into a supervised respawn): open its
/// summary. A second declaration while a draft is open opens nothing, so one drop is one line.
pub(crate) fn open_drop_draft(app: &tauri::AppHandle, cause: crate::drop_journal::DropCause) {
    open_drop_draft_at(app, cause, None);
}

/// LC-04: `open_drop_draft` for a declaration that knows when the outage began. DET-03: a run of
/// failed probes that is open when the draft opens moves the start back to the run's first probe.
pub(crate) fn open_drop_draft_at(
    app: &tauri::AppHandle,
    cause: crate::drop_journal::DropCause,
    first_symptom: Option<Instant>,
) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let (already_open, planned, symptom) = {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // DET-03: a drop opened while a run of failed probes lasts is dated from the run's first
        // failed probe (`probe_run_since`), whoever opens it.
        let symptom = crate::session_override::draft_symptom(&ctx, first_symptom);
        // D-07: a draft a core's own recovery opened is the same interruption, so this declaration
        // adopts it (its cause replaces core recovery) instead of opening a second summary. DD-08:
        // the adopted draft's opening moves back to the earlier symptom.
        (
            crate::session_override::adopt_drop(&mut ctx, cause, symptom),
            crate::session_override::in_planned_restart(&ctx, Instant::now()),
            symptom,
        )
    };
    if planned {
        // E-01: the planned entry is the summary of this restart; no draft, no failure line.
        log_app("INFO", PLANNED_SUPPRESSED);
        return;
    }
    if already_open {
        return;
    }
    let Some(draft) = drop_draft_at(app, cause, symptom) else {
        return;
    };
    // LC-08: a draft opened while this one was built is adopted in the same lock.
    if crate::session_override::open_or_adopt_drop(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        draft,
    ) {
        // DIAG-01 / L-10: every cause gets a kept core excerpt, asked for before the core gets
        // Ctrl+C so the teardown cannot rotate the lines away; the ring still holds the lines of a
        // core that already exited. Fire and forget: a non-blocking push whose answer is ignored,
        // so the declaration is never delayed, and nothing happens while full logs are off. An
        // adopted draft asks for none: its excerpt was requested when it opened.
        let since = excerpt_since(local_time_of(symptom, Instant::now(), chrono::Local::now()));
        let _ = crate::logging::request_core_snapshot(crate::logging::ExcerptKind::Drop, since);
    }
}

/// D-07 (clarified 2026-10-28): the core of the current session said it is recovering, so the
/// drop is open from this first symptom. `pid` is the core that said it. Called once per recovery
/// line, for every spawned protocol; the cheap conditions are read first, so the repeated lines of
/// one episode read no manifest. The manifest is read before the session lock is taken again and
/// nothing awaits under it.
pub(crate) fn open_self_recovery_draft(app: &tauri::AppHandle, pid: u32) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let symptom = {
        let ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ctx.session_connected_at.is_none()
            || ctx.drop_draft.is_some()
            || crate::session_override::in_planned_restart(&ctx, Instant::now())
        {
            return;
        }
        // DET-03: the core said it recovers 29 s into a run of failed probes: the drop began with
        // the run's first failed probe, not with this line.
        crate::session_override::draft_symptom(&ctx, None)
    };
    let cause = if crate::ssh::restart::is_cutting() {
        crate::drop_journal::DropCause::ServerRestarted
    } else {
        crate::drop_journal::DropCause::CoreRecovery
    };
    let Some(draft) = drop_draft_at(app, cause, symptom) else {
        return;
    };
    let opened = crate::session_override::open_self_recovery(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        draft,
        pid,
        Instant::now(),
    );
    if opened {
        // DIAG-01 / L-10: the first recovery line of the core opens the drop, so its excerpt is
        // requested here, from now back as far as the ring holds. Fire and forget (see
        // `open_drop_draft_at`); a later declaration adopts this draft and asks for none.
        let since = excerpt_since(local_time_of(symptom, Instant::now(), chrono::Local::now()));
        let _ = crate::logging::request_core_snapshot(crate::logging::ExcerptKind::Drop, since);
    }
}

/// The one line written when the planned-restart window holds back an automatic reaction (E-01).
/// Fixed text: no server name, no path.
const PLANNED_SUPPRESSED: &str =
    "[connectivity] planned restart in progress - no failover and no drop summary (E-01)";

/// E-01: the failover queue of an automatic reaction; inside the planned-restart window it is cut to
/// the origin, so a restart the app caused is never a reason to move the user to another server.
/// The manual «Повторить» walk does not use this: it is the user's own request.
pub(crate) fn failover_queue_for_drop(
    app: &tauri::AppHandle,
    reason_code: &str,
    origin_path: &str,
) -> Vec<String> {
    let queue = build_failover_queue(reason_code, origin_path);
    let planned = app
        .try_state::<crate::commands::AppState>()
        .is_some_and(|state| {
            crate::session_override::in_planned_restart(
                &state
                    .session_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                Instant::now(),
            )
        });
    if planned && queue.len() > 1 {
        log_app("INFO", PLANNED_SUPPRESSED);
    }
    planned_queue(queue, origin_path, planned)
}

/// E-01: during a planned restart the walk tries only the server it started on. The origin is found
/// in the queue by its canonical path key (the queue may spell it differently), and tried as the
/// caller spelled it when the queue does not hold it.
pub(crate) fn planned_queue(queue: Vec<String>, origin_key: &str, planned: bool) -> Vec<String> {
    if !planned {
        return queue;
    }
    let key = crate::lifecycle::canonical_path_key(origin_key);
    let origin = queue
        .into_iter()
        .find(|entry| crate::lifecycle::canonical_path_key(entry) == key)
        .unwrap_or_else(|| origin_key.to_string());
    vec![origin]
}

/// D-07: settle the open drop. The draft is taken (so a second closing site finds nothing), closed
/// with what the app did and where it landed, and recorded: one journal entry and one app.log line.
/// The journal and the manifest are read after the session lock is released.
pub(crate) fn close_drop_draft(
    app: &tauri::AppHandle,
    action: crate::drop_journal::DropAction,
    landed_server_id: Option<String>,
) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let (draft, planned) = {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if action == crate::drop_journal::DropAction::GaveUp {
            // D-07: a session a give-up closed has ended; a later user disconnect writes no line.
            crate::session_override::note_session_ended(&mut ctx);
        }
        // LC-03: the walk of a planned restart lands or fails that restart too.
        let planned =
            crate::session_override::planned_end_on_walk(&mut ctx, action, Instant::now());
        (crate::session_override::take_drop(&mut ctx), planned)
    };
    if let Some((planned, end)) = planned {
        record_planned_end(Some(app), planned, end);
    }
    let Some(draft) = draft else {
        return;
    };
    record_drop_draft(app, draft, action, landed_server_id, false);
}

/// LC-03: record the end of a restart the app caused: one journal entry and one app.log line. The
/// journal and the manifest are read outside every lock.
pub(crate) fn record_planned_end(
    app: Option<&tauri::AppHandle>,
    draft: crate::drop_journal::DropDraft,
    end: crate::drop_journal::PlannedEnd,
) {
    let entry = crate::drop_journal::planned_entry(draft, end, Instant::now());
    crate::drop_journal::record(&entry, app);
}

/// LC-01 / LC-03: the single status writer saw `prev` -> `next`. The Connected edge of a planned
/// reconnect lands the restart, its Error edge fails it; the entry is written here. Reads the live
/// config before the session lock, never both at once.
pub(crate) fn settle_planned_restart_on_status(
    app: &tauri::AppHandle,
    prev: crate::commands::vpn::VpnStatus,
    next: crate::commands::vpn::VpnStatus,
) {
    use crate::commands::vpn::VpnStatus;
    if prev == next || !matches!(next, VpnStatus::Connected | VpnStatus::Error) {
        return;
    }
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let live_key = state
        .config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_deref()
        .map(crate::lifecycle::canonical_path_key);
    let ended = crate::session_override::planned_end_on_status(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        prev,
        next,
        live_key.as_deref(),
        Instant::now(),
    );
    if let Some((draft, end)) = ended {
        record_planned_end(Some(app), draft, end);
    }
}

/// D-07: record a draft some site already took: one journal entry and one app.log line. Split from
/// `close_drop_draft` so a closer that must act on the taken draft first (the core's own CONNECTED
/// line) records it the same way. `core_moved_to_http2` adds the core's own move to HTTP/2 to that
/// one line (D-21), for the CONNECTED line that both closes a self-recovery and marks the move.
pub(crate) fn record_drop_draft(
    app: &tauri::AppHandle,
    draft: crate::drop_journal::DropDraft,
    action: crate::drop_journal::DropAction,
    landed_server_id: Option<String>,
    core_moved_to_http2: bool,
) {
    let entry = draft.close(action, landed_server_id, Instant::now());
    crate::drop_journal::record_noting_http2(&entry, Some(app), core_moved_to_http2);
}

/// D-15: why the newest reconnect attempt ended, for the walk step that records it.
fn record_attempt_failure(app: &tauri::AppHandle, failure: Option<&'static str>) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_attempt_failure = failure;
    }
}

/// Does the walk have another server to go to when the one it is connecting passes no traffic?
fn set_another_server_left(app: &tauri::AppHandle, left: bool) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .another_server_left = left;
    }
}

/// The time of the gate is over and nothing came back through the VPN. True when the running walk
/// has another server to go to: then this attempt ends here (`respawn_and_wait` reads the code) and
/// not in a green that is not true.
pub(crate) fn pass_over_silent_server(app: &tauri::AppHandle) -> bool {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return false;
    };
    let mut ctx = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !ctx.another_server_left {
        return false;
    }
    ctx.last_attempt_failure = Some(crate::session_override::ATTEMPT_NO_TRAFFIC);
    true
}

/// D-15: add one tried step to the live report, while the session is still this walk's. A manual
/// connect or disconnect that got in first has cleared the report and moved the generation: its
/// session is not this walk's to write into.
fn record_walk_step(
    app: &tauri::AppHandle,
    generation: u64,
    candidate: &str,
    http2: bool,
    reason: &'static str,
) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    if !crate::lifecycle::is_current_generation(
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    ) {
        return;
    }
    let step = crate::session_override::WalkReportStep {
        config_id: config_id_for_path(candidate),
        http2,
        reason,
    };
    crate::session_override::push_walk_step(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        step,
    );
}

/// D-15: why the newest reconnect attempt ended, as the attempt itself recorded it.
fn last_attempt_failure_of(app: &tauri::AppHandle) -> Option<&'static str> {
    app.try_state::<crate::commands::AppState>()
        .and_then(|state| {
            state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_attempt_failure
        })
}

/// E-16 / D-29: the walk report's log line says how many steps it holds and whether the list was
/// exhausted, nothing else.
fn log_walk_report(steps: usize, exhausted: bool) {
    log_app(
        "INFO",
        &format!("[failover] walk report: {steps} step(s), exhausted={exhausted}"),
    );
}

/// D-15: close the live report once the walk returns, while the session is still this walk's.
fn close_walk_report(app: &tauri::AppHandle, generation: u64, exhausted: bool) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    if !crate::lifecycle::is_current_generation(
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    ) {
        return;
    }
    let closed = crate::session_override::finish_walk_report(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        exhausted,
    );
    if let Some((steps, exhausted)) = closed {
        log_walk_report(steps, exhausted);
    }
}

/// E-10: «Повторить» was pressed while a session is live (connecting, connected, reconnecting,
/// recovering, disconnecting) or a supervisor owns recovery. Wire code the screen maps.
pub const RETRY_SESSION_LIVE: &str = "RETRY_SESSION_LIVE";
/// E-10: «Повторить» was pressed with no exhausted walk report to repeat.
pub const RETRY_NOT_AVAILABLE: &str = "RETRY_NOT_AVAILABLE";

/// E-10: may «Повторить» start a walk now? Only from a settled session (Error or Disconnected),
/// with no supervisor owning recovery, and only for an exhausted walk: a retry is a new session and
/// must never run beside a live one.
fn retry_decision(
    status: VpnStatus,
    supervisor_live: bool,
    report: Option<&crate::session_override::WalkReport>,
) -> Result<(), &'static str> {
    let settled = matches!(status, VpnStatus::Error | VpnStatus::Disconnected);
    if !settled || supervisor_live {
        return Err(RETRY_SESSION_LIVE);
    }
    match report {
        Some(report) if report.exhausted => Ok(()),
        _ => Err(RETRY_NOT_AVAILABLE),
    }
}

/// D-15: the last walk's report, or `None` when there was no real walk or a new session started
/// since. Ids and fixed codes only; the origin path never leaves Rust (E-16).
#[tauri::command]
pub fn get_failover_walk_report(
    app: tauri::AppHandle,
) -> Option<crate::session_override::WalkReportPayload> {
    let state = app.try_state::<crate::commands::AppState>()?;
    let ctx = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ctx.walk_report
        .as_ref()
        .map(crate::session_override::WalkReportPayload::from)
}

/// D-15 / E-10: «Повторить» after «Не удалось подключиться ни к одному из N серверов». A NEW
/// session: it takes the lifecycle lock the connect and disconnect commands take, so the check and
/// the start cannot interleave with them, bumps the generation like `vpn_connect` and then walks the
/// lost server first and the others in failover order, once each with the 5 s limit
/// (`WalkKind::Retry`). The walk keeps that one generation frozen, so a manual connect, a switch or a
/// disconnect during it ends it exactly as for any other walk.
///
/// Refused with `RETRY_SESSION_LIVE` while anything is live or a supervisor owns recovery, and with
/// `RETRY_NOT_AVAILABLE` without an exhausted report. The lost session's Kill Switch comes from the
/// report (D-10). With failover switched off meanwhile the queue holds the lost server only: an
/// honest plain retry of it.
#[tauri::command]
pub async fn retry_failover_walk(app: tauri::AppHandle) -> Result<(), String> {
    let state = app
        .try_state::<crate::commands::AppState>()
        .ok_or_else(|| "AppState unavailable".to_string())?;
    let flow = Arc::clone(&state.lifecycle_flow);
    let _flow_guard = flow.lock().await;

    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    let supervisor_live = state
        .reconnect_in_progress
        .is_live(state.connection_generation.load(Ordering::SeqCst));
    let report = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .walk_report
        .clone();
    retry_decision(status, supervisor_live, report.as_ref()).map_err(str::to_string)?;
    let report = report.ok_or_else(|| RETRY_NOT_AVAILABLE.to_string())?;

    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    let queue = build_failover_queue(TUNNEL_LOST_REASON, &report.origin_path);
    {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ctx.overrides = crate::session_override::retry_overrides(&report);
        ctx.walk_report = None;
        ctx.pending_notes.clear();
        ctx.notify_hold = false;
    }
    // A new session starts clean, as in `vpn_connect`: no leftover user intent may cut its walk.
    if let Ok(mut disconnecting) = state.disconnecting.lock() {
        *disconnecting = false;
    }
    state
        .user_disconnect_requested
        .store(false, Ordering::SeqCst);
    state.commit_live_config_path(&report.origin_path);
    let generation = state.connection_generation.fetch_add(1, Ordering::SeqCst) + 1;
    log_app(
        "INFO",
        &format!(
            "[failover] retry requested — walking {} candidate(s) (D-15)",
            queue.len()
        ),
    );
    start_reconnect_supervisor(
        app.clone(),
        queue,
        log_level,
        generation,
        crate::lifecycle::WalkKind::Retry,
    );
    Ok(())
}

/// The stable `origin` token the failover switch announcement carries on the EXISTING `vpn-flow`
/// channel (28-03, `28-CONTEXT.md` OQ-1).
///
/// Mirrored by the `VpnFlowOrigin` union in `gui-pro/src/shared/ipc/events.ts`, whose receiver
/// early-returns on anything it does not recognise — so this token IS the wire contract, and a
/// drift on either end is a compile error there rather than a pointer that silently stops
/// following the server the user is actually on. D-29: an origin token, never a server name.
pub const FAILOVER_FLOW_ORIGIN: &str = "failover";

/// Pure: which config path — if any — does THIS walk result oblige us to announce as a switch?
///
/// The FRONTEND-facing active-config pointer (`config.configPath` / `tt_config_path`) is
/// frontend-owned — only `performSwitch` and the `vpn-flow` listener write it, and Rust never
/// touches window storage (OQ-1). This function only states the fact: «you are now on this
/// config».
///
/// CR-01 correction: that ownership rule was mistakenly read as «Rust must not update
/// `state.config_path` either». It must. `state.config_path` is the BACKEND's own private record
/// of the config the live sidecar was launched from, and five Rust consumers depend on it being
/// true — it is now committed by `AppState::commit_live_config_path` inside `respawn_sidecar`,
/// which is a different fact travelling a different path and no breach of OQ-1.
///
/// Three ways to get `None`, each for its own reason:
/// - **Not `Recovered`.** An exhausted queue or an abort leaves the user on NO server, so there is
///   no pointer to move; the exhaustion has its own terminal `Error` + `FAILOVER_EXHAUSTED_REASON`.
/// - **`candidate_index == 0`.** Index 0 is the ORIGIN. A successful retry of the same server moved
///   nobody — announcing it would re-point the app at the config it is already on and fire a
///   «переключено автоматически» plate for a switch that never happened.
/// - **An index past the end of the queue.** The index and the queue reach the terminal arm from
///   two places; a mismatch degrades to «say nothing» rather than panicking a background task and
///   leaving the user with no outcome at all.
pub fn failover_switch_target<'a>(
    walk: &FailoverWalkResult,
    queue: &'a [String],
) -> Option<&'a str> {
    if walk.outcome != SupervisorOutcome::Recovered || walk.candidate_index == 0 {
        return None;
    }
    let target = queue.get(walk.candidate_index)?;
    // CR-02 belt: «index > 0» is a proxy for «a different server», and a proxy is only as good as
    // the queue's own de-duplication. `failover_queue` now de-dupes on `canonical_path_key`, so the
    // origin can no longer appear twice — but this function is the LAST gate before the app tells
    // the user it moved them, and the cost of the proxy being wrong is a «Переключено
    // автоматически» plate for a switch that never happened plus a pointer adoption that
    // re-spells the very config the app is already on. Compare the winner against the origin
    // (`queue[0]`) on the same identity key, so «did the user actually move?» is answered by the
    // fact rather than by an index.
    let origin = queue.first()?;
    if crate::lifecycle::canonical_path_key(target) == crate::lifecycle::canonical_path_key(origin)
    {
        return None;
    }
    Some(target.as_str())
}

/// Canonical "declare offline + hand off to the reconnect supervisor" path,
/// extracted from `start_monitor`'s MAX_FAILURES branch so BOTH the slow
/// tunnel-probe path AND the fast uplink-loss short-circuit (02-18) go through
/// ONE offline path — no duplicated emit/handoff logic that could drift.
///
/// Behavior (identical to the former inline code):
///  1. Emit `internet-status { online:false, action:"disconnect", reason }` so the
///     UI shows the disconnecting/recovering state. `reason` is a STABLE ASCII code
///     (TUNNEL_LOST_REASON / INTERNET_LOST_REASON) — never a Russian string (D-09/D-29).
///  2. Hand off recovery to the window-independent Rust reconnect supervisor, gated
///     EXACTLY as before on:
///     - `disconnecting == false` (don't fight a user-initiated disconnect),
///     - `reconnect_in_progress == false` (CR-02: don't start a second supervisor
///       when one already owns this drop), and
///     - a saved `config_path` being present.
///
/// The captured `connection_generation` is passed so a manual reconnect that bumped
/// the generation neutralizes this (possibly stale) supervisor.
///
/// Returns `true` if the supervisor was started (it now owns recovery — the caller
/// should reset monitor state and resume polling), or `false` if no supervisor was
/// started (no AppState / no saved config / user disconnecting / one already live) —
/// in which case the caller runs the legacy adapter-recovery wait so the UI still
/// gets a recovery signal. This mirrors the former control flow precisely.
fn declare_offline_and_handoff(
    app: &tauri::AppHandle,
    reason: crate::commands::vpn::InternetStatusReason,
) -> bool {
    // The same drop classification, as the STABLE ASCII code the failover decision branches on
    // (28 D-01). The enum and the code are two faces of one fact; deriving one from the other
    // here keeps `should_failover` free of any Tauri type.
    let reason_code = match reason {
        crate::commands::vpn::InternetStatusReason::TunnelLost => TUNNEL_LOST_REASON,
        crate::commands::vpn::InternetStatusReason::InternetLost => INTERNET_LOST_REASON,
    };

    // Tell frontend: disconnect VPN, then we'll monitor adapter recovery. The
    // `disconnect` action drives the UI (e.g. the recovering label); the `reconnect`
    // recovery is DRIVEN IN RUST by the supervisor below. `reason` is a STABLE ASCII
    // code (Plan 02-09 maps it to a localized message) — never a Russian string. F10:
    // both fields are now closed enums so a value typo is a compile error.
    app.emit(
        "internet-status",
        crate::commands::vpn::InternetStatusPayload {
            online: false,
            action: Some(crate::commands::vpn::InternetStatusAction::Disconnect),
            reason: Some(reason),
        },
    )
    .ok();

    // STATUS-05 / criterion 3 (Plan 04, trigger B — LIVE-SIDECAR DROP): the tunnel is
    // dead but the sidecar PROCESS is still alive (no Terminated event fires), so
    // trigger A (sidecar.rs) never runs for this class of drop. Hand off to the SAME
    // window-independent Rust supervisor here — gated on intent (`disconnecting ==
    // false`) and the current generation. The supervisor's own respawn
    // kills the stale-but-alive sidecar before restarting it, so the dead tunnel is
    // actually recovered (Pitfall 3).
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        let user_disconnecting = state.disconnecting.lock().map(|g| *g).unwrap_or(false);
        let config_path = state.config_path.lock().ok().and_then(|g| g.clone());
        // CR-02: don't start a second supervisor if one is already live (e.g. the
        // sidecar Terminated arm already handed this drop off). The live supervisor
        // owns recovery; a parallel one would race it.
        let generation = state.connection_generation.load(Ordering::SeqCst);
        let supervisor_live = state.reconnect_in_progress.is_live(generation);
        if !user_disconnecting && !supervisor_live {
            if let Some(config_path) = config_path {
                let log_level = state
                    .log_level
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| "info".to_string());
                // The walk kind follows the drop reason: a tunnel loss is a server drop (the lost
                // HTTP/3 server gets its HTTP/2 try, D-07, D-08); an internet-lost drop is a local
                // cause and never alternates protocols (O-6). Its queue holds one server whichever
                // kind it carries, so the full reconnect budget is kept either way.
                let queue = failover_queue_for_drop(app, reason_code, &config_path);
                log_app(
                    "INFO",
                    &format!(
                        "[connectivity] live-sidecar drop — starting reconnect supervisor over {} candidate(s)",
                        queue.len()
                    ),
                );
                start_reconnect_supervisor(
                    app.clone(),
                    queue,
                    log_level,
                    generation,
                    kind_for_drop(reason_code),
                );
                // The supervisor now owns recovery for this drop.
                return true;
            }
        }
    }

    false
}

/// The saved servers as the failover queue takes them: one profile summary read per entry.
pub(crate) fn failover_candidates(
    entries: &[crate::commands::manifest::ConfigEntry],
) -> Vec<crate::lifecycle::FailoverCandidate> {
    entries
        .iter()
        .map(|entry| crate::lifecycle::FailoverCandidate {
            id: entry.id.clone(),
            path: entry.path.clone(),
            order: entry.order,
            identity: crate::commands::manifest::failover_identity_of(entry),
        })
        .collect()
}

/// The IO half of the failover queue build (Phase 28 D-01 / D-02 / 27 D-08): read the persisted
/// failover settings and the manifest, project them onto `lifecycle::FailoverCandidate`, and let
/// the two pure decisions in `lifecycle.rs` do the deciding.
///
/// Returns `[origin]` — byte-for-byte today's single-server behaviour — whenever this is not a
/// failover: the master switch is off (27 D-06), the drop is an `internet-lost` where no other
/// server can help (D-01), or every other participating server is excluded or absent. Only a
/// genuine tunnel-lost drop with somewhere to go returns a longer list.
///
/// The stored failover order, the per-server switches and the master switch are read ONCE here, at
/// the drop (36 E-06). An edit made while a walk is running applies to the NEXT walk; only the
/// master switch is re-read before each advance (`failover_advance`).
///
/// Both reads FAIL CLOSED, matching 28-01's deliberate asymmetry: `get_failover_settings` already
/// reads OFF with nothing excluded when `app_settings.json` is missing or corrupt, and a manifest
/// that will not parse yields no candidates rather than an error — an unreadable server list must
/// never be a reason to move a person to an unknown exit country.
pub(crate) fn build_failover_queue(reason_code: &str, origin_path: &str) -> Vec<String> {
    let origin_only = || vec![origin_path.to_string()];

    let failover = crate::app_settings::get_failover_settings();
    if !failover.enabled {
        return origin_only();
    }

    let entries: Vec<crate::lifecycle::FailoverCandidate> =
        match crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir()) {
            // At the drop only (the walk runs rarely).
            Ok(manifest) => failover_candidates(&manifest.configs),
            Err(err) => {
                // D-29: the manifest parse error carries no secret, but it can carry a path, so
                // log the FACT and not the message — and fall back to the single-server queue.
                log_app(
                    "WARN",
                    &format!(
                        "[failover] manifest unreadable ({} chars of parse error) — failing closed to the current server only",
                        err.len()
                    ),
                );
                return origin_only();
            }
        };

    let queue = crate::lifecycle::failover_queue(
        &entries,
        &failover.order,
        &failover.excluded_ids,
        origin_path,
    );
    // `candidates_remaining` counts the servers AFTER the origin, so a queue of one is not something
    // to fail over with: there is nowhere to walk to, and that single entry then keeps the FULL
    // reconnect budget (`per_candidate_attempt_budget`, `queue_len <= 1`).
    //
    // On a real walk the origin is not promised a retry: a server that stays silent is left at once
    // (`FAILOVER_ORIGIN_ATTEMPTS`), one that answers when asked directly is tried once more
    // (`WalkKind::SessionLoss`).
    let remaining = queue.len().saturating_sub(1);
    if crate::lifecycle::should_failover(reason_code, failover.enabled, remaining) {
        queue
    } else {
        origin_only()
    }
}

/// Legacy adapter-recovery wait — the fallback recovery path used when no Rust
/// reconnect supervisor took over (no AppState / no saved config / user
/// disconnecting). Extracted from `start_monitor` so the slow tunnel-probe path AND
/// the fast uplink-loss short-circuit (02-18) share ONE recovery loop instead of two
/// parallel copies. Polls `check_adapter_online()` every ADAPTER_POLL_INTERVAL_SECS
/// until either the physical adapter returns (emit `reconnect`), the user reconnects
/// VPN manually, or it gives up after ~5 minutes (emit `give_up`). Returns whether
/// the session is considered recovered, which the caller uses to set `was_online`.
async fn await_adapter_recovery(
    app: &tauri::AppHandle,
    vpn_status: &Arc<Mutex<VpnStatus>>,
) -> bool {
    eprintln!("[connectivity] Waiting for network adapter to recover...");
    // AUDIT-2026-06-11 #6/#11: capture the session generation + the DURABLE
    // disconnect-intent handle at ENTRY, mirroring run_recovery_flow. The R2 guard
    // below reads only the TRANSIENT `disconnecting` flag (true ~1.6-2s) on a 5s
    // poll cadence, so a disconnect that COMPLETED between two polls was invisible
    // and this wait later fired a spurious `reconnect`/`give_up` against the newer
    // session. `None` only if AppState is somehow absent (never in-app) — then the
    // legacy transient-only behavior remains.
    let session_handles = app.try_state::<crate::commands::AppState>().map(|s| {
        (
            s.connection_generation.load(Ordering::SeqCst),
            Arc::clone(&s.connection_generation),
            Arc::clone(&s.user_disconnect_requested),
        )
    });
    let mut adapter_wait = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(ADAPTER_POLL_INTERVAL_SECS)).await;
        adapter_wait += 1;

        // R2: a user disconnect during the wait OWNS the status — abort the
        // recovery loop instead of later emitting a `reconnect` against the user's wish.
        // This fallback path previously had NO disconnect-intent check at all, so a
        // disconnect racing with offline detection could still drive a recovery and fire
        // a spurious reconnect/give_up.
        let user_disconnecting = app
            .try_state::<crate::commands::AppState>()
            .map(|s| *s.disconnecting.lock().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or(false);
        if user_disconnecting {
            log_app(
                "INFO",
                "[connectivity] user disconnect during adapter recovery — aborting the wait (R2)",
            );
            return false;
        }

        // If user reconnected VPN manually, exit recovery without emitting reconnect.
        let already_reconnected = vpn_status
            .lock()
            .map(|g| *g == VpnStatus::Connected)
            .unwrap_or(false);
        if already_reconnected {
            log_app(
                "INFO",
                "[connectivity] VPN reconnected externally, exiting recovery loop",
            );
            return true;
        }

        // AUDIT-2026-06-11 #6/#11: the R2 transient-flag check above misses a
        // disconnect that COMPLETED between two 5s polls. Re-check the DURABLE
        // intent + the captured generation (bumped by vpn_connect / vpn_disconnect /
        // begin_shutdown): either means the session this wait was started for is
        // gone, so abort instead of later emitting a spurious reconnect/give_up
        // against the newer session. Runs AFTER the Connected check so an external
        // reconnect that already landed still reports `recovered = true`.
        if let Some((captured_generation, gen_arc, durable_disconnect)) = &session_handles {
            if !crate::lifecycle::is_current_generation(
                *captured_generation,
                gen_arc.load(Ordering::SeqCst),
            ) || durable_disconnect.load(Ordering::SeqCst)
            {
                log_app(
                    "INFO",
                    "[connectivity] generation advanced or user disconnect requested during adapter recovery — aborting the wait (AUDIT #6/#11)",
                );
                return false;
            }
        }

        if check_adapter_online().await {
            eprintln!("[connectivity] Network adapter back online after {adapter_wait} checks");
            log_app(
                "INFO",
                &format!(
                    "[connectivity] Adapter recovered after {} checks",
                    adapter_wait
                ),
            );
            // Give adapter a moment to fully stabilize.
            tokio::time::sleep(Duration::from_secs(3)).await;
            // PA-4 tail (17-07): the sibling `internet-status { online:true, action:"reconnect" }`
            // emit that used to fire here is REMOVED — a producer with no consumer. The FE listener
            // deliberately IGNORES the `reconnect` action (useInternetStatusListener.ts: «Rust owns
            // reconnect»); recovery progress rides the `vpn-status` event (Reconnecting + «Попытка
            // N/N») the reconnect supervisor writes through the single status owner (D-01). This is
            // the twin of the primary-site removal 17-04 did in the newer recovery flow (above);
            // 17-04 left this legacy-fallback sibling in scope for 17-07 (its follow-up flag).
            // Nothing else keys on this emit — the return value below drives `was_online`.
            return true;
        }

        // Give up after ~5 minutes of waiting (ADAPTER_RECOVERY_TIMEOUT_CHECKS × ADAPTER_POLL_INTERVAL_SECS).
        if adapter_wait >= ADAPTER_RECOVERY_TIMEOUT_CHECKS {
            eprintln!("[connectivity] Gave up waiting for adapter after 5 minutes");
            log_app(
                "WARN",
                "[connectivity] Gave up waiting for adapter after 5 minutes",
            );
            app.emit(
                "internet-status",
                crate::commands::vpn::InternetStatusPayload {
                    online: false,
                    action: Some(crate::commands::vpn::InternetStatusAction::GiveUp),
                    reason: None,
                },
            )
            .ok();
            return false;
        }
    }
}

/// 02-20 status-UX split: the «Восстановление» (Recovering) recovery flow for a
/// LOCAL-NETWORK loss (`internet-lost`).
///
/// On a whole-internet outage (no physical adapter at all) there is nothing to
/// (re)connect to yet, so we must NOT hand off to the bounded reconnect supervisor
/// and burn its attempts on a dead network. Instead this:
///   1. Sets `VpnStatus::Recovering` (red «Восстановление», waiting for the net) and
///      emits the `internet-status { online:false, action:"disconnect", reason }`
///      signal so the FE shows the recovering banner.
///   2. WAITS for the physical adapter to return, polling every
///      `ADAPTER_POLL_INTERVAL_SECS` up to `RECOVERY_TIMEOUT_CHECKS` (~5 minutes —
///      user decision, UAT fd63ec; the user can «Отмена» any time). A session whose Kill
///      Switch holds waits on without an end: the core that runs has the block, and a new
///      one would end at once.
///   3. ADAPTER BACK → emits `internet-status { online:true, action:"reconnect" }`
///      and hands off to the SAME window-independent reconnect supervisor, which runs
///      the actual re-establish as «Переподключение» (Reconnecting) + «Попытка N/N» +
///      bounded + give-up Error. So the SPEC §3 flow «🔴 Восстановление → 🟡
///      Переподключение → 🟢/🔴» is composed: this fn owns the red wait, the
///      supervisor owns the yellow re-establish.
///   4. TIMEOUT (adapter never returned, nothing to hold) → terminal `VpnStatus::Error` carrying the
///      STABLE reason code `RECOVERY_TIMEOUT_REASON` (Stage 2 localizes it to «Не
///      удалось восстановить связь. Проверьте подключение к интернету.»).
///
/// Guards preserved exactly like `declare_offline_and_handoff` / the supervisor:
///   - USER DISCONNECT: if `disconnecting` is set at any poll, abort silently (do not
///     fight a user-initiated disconnect — D-04) and leave the status to the
///     disconnect path.
///   - USER RECONNECT: if `vpn_status` is already `Connected` (the user manually
///     reconnected during the wait), exit without forcing anything.
///   - GENERATION: the supervisor handoff passes the CURRENT generation so a manual
///     reconnect/disconnect that bumped it neutralizes the (now-stale) supervisor.
///     The recovery wait itself re-reads the live status/intent each
///     poll, so a generation bump that flips status away from Recovering ends the wait.
///   - SINGLE SUPERVISOR (CR-02): the handoff only starts a supervisor when none is
///     already live, mirroring `declare_offline_and_handoff`.
async fn run_recovery_flow(app: &tauri::AppHandle, vpn_status: &Arc<Mutex<VpnStatus>>) {
    // R1 (CAS ownership — the «застряло на Подключено» fix): claim the single-supervisor
    // slot for the DURATION of the «Восстановление» wait. The still-alive sidecar loses
    // its uplink and EXITS while we wait; its `Terminated` arm checks
    // `reconnect_in_progress` and, seeing us hold it, DEFERS instead of starting a
    // competing supervisor that would respawn and race the status back to Connected. If
    // the slot is already owned (a supervisor is live), defer to it — don't run a second
    // recovery. The guard is released (RAII) on every exit, and explicitly dropped right
    // before the adapter-back handoff so the re-establish supervisor can claim it.
    // WR-05: resolve AppState ONCE for the claim + the initial status write (the whole
    // recovery flow is meaningless without it, so bail if absent). The previous two-lookup
    // structure left an ambiguous "guard is None but we keep going" path on the
    // None-AppState branch; this removes it. `try_state` never returns None in-app.
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let captured_generation = state.connection_generation.load(Ordering::SeqCst);
    let recovery_guard = match ReconnectInProgressGuard::try_claim(
        Arc::clone(&state.reconnect_in_progress),
        captured_generation,
    ) {
        Some(g) => g,
        None => {
            log_app(
                "INFO",
                "[connectivity] recovery: a supervisor already owns recovery — deferring (R1)",
            );
            return;
        }
    };
    // Owner leak test (2026-11-15, S-netchange): a CONNECTED line of the core after this instant
    // means it reconnected by itself after the uplink loss this flow handles.
    let loss_at = Instant::now();

    // AUDIT-2026-06-11 #6/#11: capture the session generation + the DURABLE
    // disconnect-intent handle at ENTRY. The wait loop below used to read only the
    // TRANSIENT `disconnecting` flag (true for just ~1.6-2s while vpn_disconnect
    // runs) on a 5s poll cadence, so a manual disconnect that COMPLETED between two
    // polls was routinely missed: this actor lived on as a zombie holding the CR-02
    // slot for up to 5 minutes, and its timeout then wrote Error(recovery-timeout) +
    // teardown over the user's clean Disconnected — or over (and killing) a
    // brand-new Connecting session started after the cancel («Отмена» +
    // «Подключиться» is the documented T-36 user remedy, so this raced in the
    // field). vpn_connect / vpn_disconnect / begin_shutdown ALL bump the generation,
    // so the per-poll re-check below aborts on: a generation advance, the durable
    // `user_disconnect_requested` flag, or the live status leaving Recovering
    // (another actor owns the status) — making the doc-comment's claimed guard real.
    // Cloned Arcs only — no `state` borrow is held across an await.
    let gen_arc = Arc::clone(&state.connection_generation);
    let durable_disconnect_arc = Arc::clone(&state.user_disconnect_requested);

    // 1. Announce «Восстановление». Status write through the single owner (D-01); the
    //    FE banner is driven by the internet-status event (action=disconnect) the same
    //    way the legacy path drove it — the reason classifies it as internet-loss.
    show_recovering(app, &state);
    // NB: `state`'s borrow ENDS here — this is its last use, so NLL releases it before the
    // wait loop's `.await`s; we never hold a `State` borrow across an await. The loop
    // re-resolves AppState internally each poll, and `recovery_guard` owns an independent
    // Arc. Do NOT add a `state` use after this point, or the future would capture the
    // borrow across an await.

    log_app(
        "INFO",
        "[connectivity] local network gone — Recovering (waiting for the adapter, NOT burning reconnect attempts) (02-20)",
    );

    // 2. Wait for the physical adapter, bounded by the SHORT test recovery timeout.
    let mut adapter_wait = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(ADAPTER_POLL_INTERVAL_SECS)).await;
        adapter_wait += 1;

        // USER DISCONNECT — never fight it; the disconnect path owns the status now.
        let user_disconnecting = app
            .try_state::<crate::commands::AppState>()
            .map(|s| *s.disconnecting.lock().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or(false);
        if user_disconnecting {
            log_app(
                "INFO",
                "[connectivity] user disconnect during recovery — aborting recovery wait (02-20)",
            );
            return;
        }

        // AUDIT-2026-06-11 #6/#11: abort when we provably no longer own this wait —
        // the generation advanced (a manual disconnect / connect / shutdown completed
        // between two polls, which the ~2s transient flag above routinely misses) or
        // the durable disconnect intent is set. Without this, the zombie wait held
        // the CR-02 slot for up to 5 minutes and its timeout clobbered the newer
        // session (see the entry comment).
        if !crate::lifecycle::is_current_generation(
            captured_generation,
            gen_arc.load(Ordering::SeqCst),
        ) || durable_disconnect_arc.load(Ordering::SeqCst)
        {
            log_app(
                "INFO",
                "[connectivity] generation advanced or user disconnect requested during recovery — aborting recovery wait (AUDIT #6/#11)",
            );
            return;
        }

        // AUDIT-2026-06-11 #6/#11: ownership-of-status check, WIDENED from the old
        // `== Connected` (USER RECONNECT) test. This flow set Recovering itself at
        // entry, so ANY other live status means another actor took ownership — a
        // manual reconnect (Connecting/Connected), a completed disconnect
        // (Disconnected), or a quit. The old check matched only Connected, so a
        // completed disconnect was invisible and the zombie wait ran on.
        let still_recovering = vpn_status
            .lock()
            .map(|g| *g == VpnStatus::Recovering)
            .unwrap_or(false);
        if !still_recovering {
            log_app(
                "INFO",
                "[connectivity] status moved off Recovering during recovery wait — another actor owns the session, exiting (AUDIT #6/#11)",
            );
            return;
        }

        // ADAPTER BACK → hand off to the supervisor for the «Переподключение» phase.
        //
        // AUDIT-2026-06-11 #16 (T-36): the adapter-back signal is
        // `find_physical_adapter().is_some()` — the EXACT no-I/O signal whose absence
        // declared the loss — NOT `check_adapter_online()`. During the Recovering
        // wait the dead-tunnel sidecar is deliberately kept ALIVE (it is only killed
        // later by the supervisor's respawn or the teardown), so its WinTUN routes +
        // fail-closed killswitch still hijack default routing: check_adapter_online's
        // unbound HTTP fallback rode the DEAD tunnel and always failed, and its
        // gateway:80 TCP leg gets RST on gateways with no HTTP listener (phone
        // hotspots, enterprise routers). The adapter would be physically back yet
        // recovery never completed → terminal Error(recovery-timeout) after 5 minutes
        // with the killswitch blocking all traffic — the T-36 «recovery hangs»
        // mechanism. No corroborating I/O probe is added here: any probe would have
        // to be socket-bound to the new adapter's IP to avoid the same hijack, and
        // the supervisor's respawn + bounded connect attempts right after this
        // handoff already prove (or honestly fail) actual connectivity.
        //
        // With the Kill Switch holding the wait has no end of its own, so the question is as wide as
        // it can be: an adapter the app takes for a way out, one the core itself would take, or the
        // word of the core that it is connected again. Nothing is stopped for this answer yet: who
        // starts another core asks the narrow question first (`wait_for_way_out`).
        if uplink_present() || core_finds_a_way_out() || core_connected_since(app, loss_at) {
            log_app(
                "INFO",
                &format!("[connectivity] adapter back after {adapter_wait} checks — moving to Reconnecting (02-20)"),
            );
            // Give the adapter a moment to fully stabilize (mirrors await_adapter_recovery).
            tokio::time::sleep(Duration::from_secs(3)).await;
            // Owner leak test (2026-11-15, S-netchange): the core kept alive through the wait
            // still holds its Kill Switch block and usually reconnects by itself once the
            // network is back. Restarting it here ended a core that was already passing traffic
            // and opened the gap between two cores: 3.8 s of direct traffic. So the core gets the
            // stuck rule's grace first; only a core that exits or stays down is restarted.
            match await_core_self_recovery(
                app,
                vpn_status,
                captured_generation,
                &gen_arc,
                &durable_disconnect_arc,
                loss_at,
            )
            .await
            {
                SelfRecovery::Reconnected { answered } => {
                    keep_self_recovered_core(app);
                    if !answered {
                        crate::name_check::raise_no_answer_notice(app, captured_generation);
                    }
                    drop(recovery_guard);
                    recover_unseen_core_end(app, captured_generation);
                    return;
                }
                SelfRecovery::NotOurs => return,
                SelfRecovery::Restart => {}
            }
            // PA-4 (Phase 17): the `internet-status { action:"reconnect" }` emit that used to
            // fire here is REMOVED — it was a producer with no consumer. The FE listener
            // deliberately ignores the `reconnect` action (useVpnEvents.ts: «Rust owns
            // reconnect»); recovery progress rides the `vpn-status` event (Reconnecting +
            // «Попытка N/N») the supervisor below writes through the single status owner
            // (D-01). Dropping the dead emit removes a silent-drift surface.
            // R1: release our recovery ownership so the re-establish supervisor can claim
            // it. A Terminated arm sneaking into the tiny gap would just start the same
            // supervisor we are about to start (and the handoff's own try_claim then
            // aborts the duplicate) — at most ONE supervisor runs either way.
            drop(recovery_guard);
            // Compose the re-establish: start the SAME supervisor (Reconnecting +
            // «Попытка N/N» + bounded + give-up Error), gated exactly like the
            // live-sidecar handoff.
            //
            // WR-03: the handoff can decline for THREE reasons — and they are NOT
            // equivalent. `disconnecting` and "a supervisor is already live" are
            // legitimately handled elsewhere (the disconnect path / the other
            // supervisor's own status writes move the status off Recovering). But a
            // MISSING saved config is the genuinely-stuck case: the network is back yet
            // there is nothing to reconnect to, so without a terminal write the status
            // sticks on the red «Восстановление» forever (the FE deliberately ignores
            // the `reconnect` internet-status action — useVpnEvents). So when the
            // handoff returns NoConfig, resolve to a terminal Disconnected: the adapter
            // is back, let the user reconnect from a clean state. The other two outcomes
            // intentionally leave the status as-is (handled elsewhere).
            match handoff_reconnect_supervisor(app) {
                HandoffOutcome::Started | HandoffOutcome::DeferredToOwner => {}
                HandoffOutcome::NoConfig => {
                    let do_teardown = if let Some(state) =
                        app.try_state::<crate::commands::AppState>()
                    {
                        let user_disconnecting = *state
                            .disconnecting
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        // Re-check intent: a user disconnect that landed in this window
                        // owns the status — don't clobber it.
                        //
                        // E-01: with no saved config there is nothing to hold with, so the rule
                        // always releases here; it is asked anyway so that every give-up site
                        // answers through the one tested table.
                        if !user_disconnecting
                            && crate::kill_switch_hold::hold_decision(&live_hold_facts(
                                app,
                                crate::kill_switch_hold::GiveUpPath::RecoveryNoConfig,
                                false,
                                user_disconnecting,
                            )) == crate::kill_switch_hold::HoldDecision::Release
                        {
                            log_app(
                                "WARN",
                                "[connectivity] adapter recovered but no saved config to reconnect to — resolving to Disconnected instead of sticking on Recovering (WR-03)",
                            );
                            // D-07: nothing to reconnect to, so the drop ends without a server.
                            close_drop_draft(app, crate::drop_journal::DropAction::GaveUp, None);
                            crate::commands::vpn::set_vpn_status(
                                app,
                                &state,
                                VpnStatus::Disconnected,
                                None,
                            );
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    // R3: release any old sidecar so a clean reconnect is possible (it
                    // was holding the adapter/killswitch). Status Disconnected is set above.
                    if do_teardown {
                        crate::commands::vpn::teardown_session_sidecar(app).await;
                    }
                }
            }
            return;
        }

        // 3. TIMEOUT — the adapter never returned within the SHORT recovery window.
        if adapter_wait >= RECOVERY_TIMEOUT_CHECKS {
            // AUDIT-2026-06-11 #6: re-run the SAME ownership checks as the poll body
            // immediately before the terminal write — the per-poll checks above can
            // be a full poll interval stale, and a stale recovery actor must NEVER
            // clobber a newer session with Error(recovery-timeout) + teardown (the
            // teardown would kill the user's brand-new in-flight sidecar). Checked
            // BEFORE the give_up emit too, so a stale actor doesn't even flash the
            // banner over the newer session.
            let still_owns_session = crate::lifecycle::is_current_generation(
                captured_generation,
                gen_arc.load(Ordering::SeqCst),
            ) && !durable_disconnect_arc.load(Ordering::SeqCst)
                && vpn_status
                    .lock()
                    .map(|g| *g == VpnStatus::Recovering)
                    .unwrap_or(false);
            if !still_owns_session {
                log_app(
                    "INFO",
                    "[connectivity] recovery timeout reached but the session is no longer ours — suppressing Error(recovery-timeout) + teardown (AUDIT #6)",
                );
                return;
            }
            // E-01 / D-13: the local network is still away. With Kill Switch on and a session that
            // had connected, this is the pure Kill Switch promise (and the Wi-Fi sign-in case): the
            // block stays. The core that runs has it and never ends for want of a network, while a
            // new one ends at once and leaves the PC open behind it. So nothing is started, stopped
            // or written here, the wait goes on until the network is back or the user ends it.
            if crate::kill_switch_hold::hold_decision(&live_hold_facts(
                app,
                crate::kill_switch_hold::GiveUpPath::AdapterNeverReturned,
                false,
                user_disconnecting,
            )) == crate::kill_switch_hold::HoldDecision::Hold
            {
                if adapter_wait == RECOVERY_TIMEOUT_CHECKS {
                    log_app(
                        "INFO",
                        "[hold] the adapter has not returned on a connected Kill Switch session: its core keeps the block and the wait goes on (D-09)",
                    );
                }
                continue;
            }
            log_app(
                "WARN",
                "[connectivity] adapter did not return within the recovery timeout — Error(recovery-timeout) (02-20)",
            );
            app.emit(
                "internet-status",
                crate::commands::vpn::InternetStatusPayload {
                    online: false,
                    action: Some(crate::commands::vpn::InternetStatusAction::GiveUp),
                    reason: None,
                },
            )
            .ok();
            // Terminal Error through the single mutator carrying the STABLE reason
            // code — Stage 2 localizes it. Re-check intent first so we don't clobber a
            // user disconnect that landed in the final poll window.
            // Compute the terminal write + whether to tear down WITHOUT holding the
            // `state` borrow across the teardown `.await` (Send-safety + no lock held
            // across await).
            let do_teardown = if let Some(state) = app.try_state::<crate::commands::AppState>() {
                let user_disconnecting = *state
                    .disconnecting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !user_disconnecting {
                    // D-07: the internet never came back, so the drop ends without a server.
                    close_drop_draft(app, crate::drop_journal::DropAction::GaveUp, None);
                    crate::commands::vpn::set_vpn_status(
                        app,
                        &state,
                        VpnStatus::Error,
                        Some(crate::lifecycle::RECOVERY_TIMEOUT_REASON.to_string()),
                    );
                    true
                } else {
                    false
                }
            } else {
                false
            };
            // R3: release the old sidecar still holding the WinTUN adapter + killswitch —
            // the network never returned, so it is dead weight that would strand traffic
            // and block the next connect. The terminal Error is already written above.
            if do_teardown {
                crate::commands::vpn::teardown_session_sidecar(app).await;
            }
            return;
        }
    }
}

/// Owner leak test (2026-11-15, S-netchange): what the network-return wait does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdapterBackStep {
    /// The core wrote its own CONNECTED line after the loss: keep it.
    CoreReconnected,
    /// The core is alive and still recovering inside its grace.
    KeepWaiting,
    /// The core exited, or stayed down for the whole grace: restart it as before.
    Restart,
}

/// The grace a core gets to reconnect by itself after the network returns: its own longest pause
/// between two attempts, up to a fifth longer than 20 s, and a connect after it. A shorter one would
/// replace a healthy core in the middle of a pause, and the new one opens a gap past the Kill Switch.
const SELF_RECOVERY_GRACE: Duration = Duration::from_secs(30);

/// And so long «Подключено» waits, once the core says that it is connected again, for an answer.
/// Without one the core stays as well: starting a new one opens a gap past the Kill Switch, and
/// whether the session is lost is the monitor's decision. The notice says that nothing answers.
const SELF_RECOVERY_PROOF: Duration = Duration::from_secs(10);

/// Owner leak test (2026-11-15, S-netchange): pure step of the network-return wait. A dead core is
/// restarted at once, so the grace never delays the old path when there is nothing to wait for.
fn adapter_back_step(
    core_alive: bool,
    core_reconnected: bool,
    waited: Duration,
) -> AdapterBackStep {
    if !core_alive {
        AdapterBackStep::Restart
    } else if core_reconnected {
        AdapterBackStep::CoreReconnected
    } else if waited >= SELF_RECOVERY_GRACE {
        AdapterBackStep::Restart
    } else {
        AdapterBackStep::KeepWaiting
    }
}

/// The outcome of `await_core_self_recovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelfRecovery {
    /// The core stays. `answered`: something has come back through the VPN.
    Reconnected {
        answered: bool,
    },
    /// A user disconnect, a newer session or another status owner took over: touch nothing.
    NotOurs,
    Restart,
}

/// The same ownership checks the adapter wait makes every poll (AUDIT-2026-06-11 #6/#11): no user
/// disconnect in progress or requested, the same session generation, and the status this flow set.
fn recovery_wait_still_ours(
    app: &tauri::AppHandle,
    vpn_status: &Arc<Mutex<VpnStatus>>,
    captured_generation: u64,
    gen_arc: &Arc<AtomicU64>,
    durable_disconnect_arc: &Arc<AtomicBool>,
) -> bool {
    let user_disconnecting = app
        .try_state::<crate::commands::AppState>()
        .map(|s| *s.disconnecting.lock().unwrap_or_else(|e| e.into_inner()))
        .unwrap_or(false);
    !user_disconnecting
        && crate::lifecycle::is_current_generation(
            captured_generation,
            gen_arc.load(Ordering::SeqCst),
        )
        && !durable_disconnect_arc.load(Ordering::SeqCst)
        && vpn_status
            .lock()
            .map(|g| *g == VpnStatus::Recovering)
            .unwrap_or(false)
}

/// Owner leak test (2026-11-15, S-netchange): after the network returned, give the core that was
/// kept alive through the wait up to `SELF_RECOVERY_GRACE` to write its own CONNECTED line. Polls
/// once a second. The caller still holds the single-supervisor slot, so a core that exits meanwhile
/// defers to this flow and is restarted right away.
async fn await_core_self_recovery(
    app: &tauri::AppHandle,
    vpn_status: &Arc<Mutex<VpnStatus>>,
    captured_generation: u64,
    gen_arc: &Arc<AtomicU64>,
    durable_disconnect_arc: &Arc<AtomicBool>,
    loss_at: Instant,
) -> SelfRecovery {
    let started = Instant::now();
    let mut announced = false;
    let mut back_since: Option<Instant> = None;
    let still_ours = || {
        recovery_wait_still_ours(
            app,
            vpn_status,
            captured_generation,
            gen_arc,
            durable_disconnect_arc,
        )
    };
    loop {
        if !still_ours() {
            log_app(
                "INFO",
                "[connectivity] the session left the network-return wait — another actor owns it (S-netchange)",
            );
            return SelfRecovery::NotOurs;
        }
        let Some(state) = app.try_state::<crate::commands::AppState>() else {
            return SelfRecovery::Restart;
        };
        let core_alive = holds_core(app);
        let core_reconnected = {
            let ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::session_override::core_connected_after(&ctx, loss_at)
        };
        match adapter_back_step(core_alive, core_reconnected, started.elapsed()) {
            AdapterBackStep::CoreReconnected => {
                // Green waits for an answer through the VPN here as well.
                let since = *back_since.get_or_insert_with(Instant::now);
                let passes = probe_gate_once(Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS)).await;
                // The question takes a while, and the core may have ended meanwhile.
                if (passes || since.elapsed() >= SELF_RECOVERY_PROOF)
                    && still_ours()
                    && holds_core(app)
                {
                    let line = if passes {
                        "[connectivity] the core reconnected by itself after the network returned — keeping it, no restart (S-netchange)"
                    } else {
                        "[connectivity] the core reconnected by itself, but nothing has come back through it yet — keeping it with a notice"
                    };
                    log_app("INFO", line);
                    return SelfRecovery::Reconnected { answered: passes };
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            AdapterBackStep::Restart => {
                let line = if core_alive {
                    "[connectivity] the core did not reconnect within the grace after the network returned — restarting it (S-netchange)"
                } else {
                    "[connectivity] no live core after the network returned — restarting it (S-netchange)"
                };
                log_app("INFO", line);
                return SelfRecovery::Restart;
            }
            AdapterBackStep::KeepWaiting => {
                if !announced {
                    announced = true;
                    log_app(
                        "INFO",
                        &format!(
                            "[connectivity] network back — giving the live core up to {} s to reconnect by itself (S-netchange)",
                            SELF_RECOVERY_GRACE.as_secs()
                        ),
                    );
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Owner leak test (2026-11-15, S-netchange): the core reconnected by itself, so the session goes
/// back to «Подключено» on the same core: the drop closes as recovered on the same server, the
/// status returns through the single owner (D-01) and the banner gets its «online» signal.
fn keep_self_recovered_core(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let session = || {
        let ctx = state.session_context.lock();
        ctx.unwrap_or_else(|e| e.into_inner())
    };
    crate::session_override::note_session_connected(&mut session(), Instant::now());
    // Before the slow steps: what the user does in this moment has the last word.
    crate::commands::vpn::set_vpn_status(app, &state, VpnStatus::Connected, None);
    let received = crate::net_egress::own_tunnel_in_octets(&mut None);
    session().kept_core_octets = received.unwrap_or(0);
    close_drop_draft(app, crate::drop_journal::DropAction::Recovered, None);
    app.emit(
        "internet-status",
        crate::commands::vpn::InternetStatusPayload {
            online: true,
            action: None,
            reason: None,
        },
    )
    .ok();
}

/// WR-03: the distinct outcomes of a reconnect-supervisor handoff. The recovery flow
/// must react differently to each — see `run_recovery_flow`:
/// - `Started`: a supervisor was spawned; it now owns the status (Reconnecting → …).
/// - `DeferredToOwner`: a handoff was declined because the disconnect path owns intent
///   (`disconnecting`) OR another supervisor is already live — either way SOMETHING
///   ELSE will move the status off Recovering, so the recovery flow leaves it alone.
/// - `NoConfig`: there is no saved `config_path` to reconnect to — the genuinely-stuck
///   case. Nothing else will touch the status, so the caller must resolve it terminally
///   (Disconnected) rather than leave the red «Восстановление» up forever.
#[derive(Debug, PartialEq, Eq)]
enum HandoffOutcome {
    Started,
    DeferredToOwner,
    NoConfig,
}

/// 02-20: start the window-independent reconnect supervisor for the «Переподключение»
/// phase after the adapter has returned, reusing the EXACT gating
/// `declare_offline_and_handoff` applies (intent / CR-02 single-supervisor / saved
/// config / current generation). Factored out so the recovery flow and the live-drop
/// path can't drift on the gating.
///
/// WR-03: returns a `HandoffOutcome` so the caller can tell the genuinely-stuck
/// `NoConfig` case (nothing to reconnect to → caller must resolve the status) apart
/// from the `DeferredToOwner` cases (disconnecting / supervisor already live → handled
/// elsewhere). Previously this returned `()` and the caller always left the status as
/// `Recovering`, so the no-config edge stuck on red «Восстановление» indefinitely.
fn handoff_reconnect_supervisor(app: &tauri::AppHandle) -> HandoffOutcome {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        // No AppState (should never happen in-app). Treat as deferred — there is no
        // state to write a terminal status through anyway.
        return HandoffOutcome::DeferredToOwner;
    };
    let user_disconnecting = state.disconnecting.lock().map(|g| *g).unwrap_or(false);
    let generation = state.connection_generation.load(Ordering::SeqCst);
    let supervisor_live = state.reconnect_in_progress.is_live(generation);
    if user_disconnecting || supervisor_live {
        // The disconnect path or the already-live supervisor owns the status — it will
        // move it off Recovering, so we deliberately do not touch it here.
        log_app(
            "INFO",
            "[connectivity] adapter recovered but no supervisor started (disconnecting / already live) — owner will resolve the status (02-20)",
        );
        return HandoffOutcome::DeferredToOwner;
    }
    let config_path = state.config_path.lock().ok().and_then(|g| g.clone());
    let Some(config_path) = config_path else {
        // Network is back but there is NOTHING to reconnect to. The caller must resolve
        // the status (WR-03) — leaving it Recovering would stick on red forever.
        log_app(
            "WARN",
            "[connectivity] adapter recovered but no saved config — caller must resolve the stuck Recovering status (WR-03)",
        );
        return HandoffOutcome::NoConfig;
    };
    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    log_app(
        "INFO",
        "[connectivity] adapter recovered — starting reconnect supervisor for the re-establish (02-20)",
    );
    // 28-02: a single-candidate queue. This is the `internet-lost` recovery path — the uplink
    // just came back and the SAME server must be brought up, with the full reboot-surviving
    // budget (D-01). Failover deliberately does not apply here: no other server could have
    // helped while the local uplink was gone.
    // A ONE-entry queue, so `kind` cannot change a single budget here (`per_candidate_attempt_budget`
    // short-circuits on `queue_len <= 1`). Passed honestly rather than defaulted: this path exists
    // because the local uplink went away, which is a local cause, and a future reader must not have
    // to reverse-engineer that from the queue length.
    start_reconnect_supervisor(
        app.clone(),
        vec![config_path],
        log_level,
        generation,
        crate::lifecycle::WalkKind::LocalProcessDeath,
    );
    HandoffOutcome::Started
}

/// CONN-DNS-03 (owner, 2026-12-20): the session is up but no name is answered, and telling Windows
/// about the tunnel DNS again did not help. Bring the SAME server up once more, as the user did by
/// hand. Returns whether a supervisor was started; `name_check` asks at most once per session.
///
/// Refused when the session is no longer the caller's, when a disconnect, another recovery or a
/// planned restart owns it, and when the profile leaves the system DNS alone: then the silent names
/// are not the tunnel's and a restart cannot help. A one-entry queue: no other server is tried.
pub(crate) fn reconnect_for_dead_names(app: &tauri::AppHandle, captured_generation: u64) -> bool {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return false;
    };
    let disconnecting = state.disconnecting.lock().map(|g| *g).unwrap_or(false);
    let user_disconnect = state.user_disconnect_requested.load(Ordering::SeqCst);
    let live_generation = state.connection_generation.load(Ordering::SeqCst);
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    let supervisor_live = state.reconnect_in_progress.is_live(live_generation);
    let planned = crate::session_override::in_planned_restart(
        &state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        Instant::now(),
    );
    let changes_dns = session_sets_system_dns(app);
    let ours = crate::name_check::notice_watch_continues(
        disconnecting,
        user_disconnect,
        captured_generation,
        live_generation,
        status,
    );
    if !dead_names_may_reconnect(ours, supervisor_live, planned, changes_dns) {
        log_app(
            "INFO",
            "[vpn] dns-repair: no automatic reconnect, the session is not free for it (CONN-DNS-03)",
        );
        return false;
    }
    let Some(config_path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return false;
    };
    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    log_app(
        "WARN",
        "[vpn] dns-repair step=3: names are still silent, reconnecting the same server once (CONN-DNS-03)",
    );
    open_drop_draft(app, crate::drop_journal::DropCause::NamesLost);
    // No status write here: the supervisor says «Переподключение» itself once it owns recovery and
    // before it replaces the core. Written here, the status could outlive a claim lost to another
    // recovery or to a new session, with nobody left to change it.
    start_reconnect_supervisor(
        app.clone(),
        vec![config_path],
        log_level,
        captured_generation,
        crate::lifecycle::WalkKind::LocalProcessDeath,
    );
    true
}

/// Does the running session give Windows the tunnel's DNS? Unknown facts count as yes, the core's
/// own default.
pub(crate) fn session_sets_system_dns(app: &tauri::AppHandle) -> bool {
    app.try_state::<crate::commands::AppState>()
        .is_none_or(|state| {
            state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .facts
                .as_ref()
                .is_none_or(|f| f.change_system_dns)
        })
}

/// PURE: is the session free for the automatic reconnect of `reconnect_for_dead_names`?
fn dead_names_may_reconnect(
    session_is_ours: bool,
    supervisor_live: bool,
    planned_restart: bool,
    changes_system_dns: bool,
) -> bool {
    session_is_ours && !supervisor_live && !planned_restart && changes_system_dns
}

/// The facts one give-up site hands to `kill_switch_hold::hold_decision` (D-10, E-01, E-02).
///
/// `profile` is the profile VALUES of the lost session (`SessionFacts.profile`), never the spawn
/// facts: a Kill Switch forced only for a failover walk on a profile that has it off must not cause
/// a hold afterwards. An unknown profile (`None`) counts as Kill Switch off, so a missing fact
/// releases and never strands the user behind a closed internet (T-40-31).
pub(crate) fn hold_facts_for(
    path: crate::kill_switch_hold::GiveUpPath,
    session_connected_once: bool,
    profile: Option<&crate::session_override::ProfileValues>,
    terminal_reason: bool,
    user_release: bool,
) -> crate::kill_switch_hold::HoldFacts {
    crate::kill_switch_hold::HoldFacts {
        path,
        session_connected_once,
        profile_killswitch: profile.is_some_and(|p| p.killswitch),
        terminal_reason,
        user_release,
    }
}

/// The hold facts of the LIVE session, for a give-up site that has no facts captured earlier: the
/// connected-once flag and the profile values are read from the session context (the recorded
/// facts of the live core; `None` when none were recorded, which releases). The caller still asks
/// `hold_decision` itself.
pub(crate) fn live_hold_facts(
    app: &tauri::AppHandle,
    path: crate::kill_switch_hold::GiveUpPath,
    terminal_reason: bool,
    user_release: bool,
) -> crate::kill_switch_hold::HoldFacts {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return hold_facts_for(path, false, None, terminal_reason, user_release);
    };
    let ctx = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    hold_facts_for(
        path,
        ctx.session_connected_once,
        ctx.facts.as_ref().map(|f| &f.profile),
        terminal_reason,
        user_release,
    )
}

/// The hold facts of a reconnect supervisor. Whether the session was ever connected is read now; the
/// profile values are the LOST session's, captured at the start of the walk, never the spawn facts
/// of a candidate (E-02).
fn supervisor_hold_facts(
    app: &tauri::AppHandle,
    lost: Option<&crate::session_override::SessionFacts>,
    terminal_reason: bool,
    user_release: bool,
) -> crate::kill_switch_hold::HoldFacts {
    let session_connected_once = app
        .try_state::<crate::commands::AppState>()
        .map(|s| {
            s.session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_connected_once
        })
        .unwrap_or(false);
    hold_facts_for(
        crate::kill_switch_hold::GiveUpPath::SupervisorGaveUp,
        session_connected_once,
        lost.map(|facts| &facts.profile),
        terminal_reason,
        user_release,
    )
}

/// `start_hold_core` error code: the session is no longer the caller's. The user has ended it, or
/// its generation is not the live one.
const HOLD_STALE: &str = "hold-stale";

/// Start the one hold core on the session's server (D-09, D-11): a fresh core from the session copy
/// with `connect_retry = "recovery"`, so it waits in recovery with its block up and never exits on a
/// non-fatal failure (R-02, K2). Used by every Hold give-up, by the crash restart of a dying hold
/// core and by 40-16's stuck restart; they all share the one limiter (A2).
///
/// The hold continues the SAME session: the caller's generation is checked against the live one
/// (a mismatch is `hold-stale`), never bumped. The stamp is written
/// first, on every call that reaches the spawn, whatever the caller. The start itself is never
/// refused (D-09: the block stays when the app gives up); only the callers that restart a hold core
/// ask `stuck_restart_allowed` first.
///
/// While the PC has no network it waits, however long that takes: the start kills the old core
/// first, and that one has the block, while a new core ends at once.
///
/// Errors are short codes without a path (D-29). On `Err` the hold-core mark is cleared again, so
/// the caller's fall-through to today's Error and teardown starts from a normal session.
pub(crate) async fn start_hold_core(app: &tauri::AppHandle, generation: u64) -> Result<(), String> {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return Err("hold-no-state".to_string());
    };
    if wait_for_way_out(app, generation, None).await == WayOut::NotOurs {
        return Err(HOLD_STALE.to_string());
    }
    let Some(path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return Err("hold-no-config".to_string());
    };
    let level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    // The caller's generation, not a fresh read: a user connect that landed after the caller decided
    // to hold must not be taken over by this start (FAB-R1; respawn_sidecar re-checks it too).
    if !crate::lifecycle::is_current_generation(
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    ) {
        return Err(HOLD_STALE.to_string());
    }
    let ways_out = crate::net_egress::WaysOut::now();
    {
        let mut ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::session_override::mark_hold_core_start(&mut ctx, Instant::now(), ways_out);
    }
    log_app(
        "INFO",
        "[hold] starting the hold core on the same server (D-09, D-11)",
    );
    crate::commands::vpn::respawn_sidecar(
        app,
        &path,
        &level,
        generation,
        Some(VpnStatus::Reconnecting),
        crate::lifecycle::StepProtocol::Profile,
        crate::commands::vpn::BeforeStart::Nothing,
    )
    .await;
    let stored = state
        .sidecar_child
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    if stored {
        // The 180 s silence count of the stuck verdict starts at the spawn (D-11a).
        crate::sidecar::restart_core_state_line_clock(Instant::now());
        Ok(())
    } else {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .overrides
            .hold_core = false;
        Err("hold-spawn-failed".to_string())
    }
}

/// HOLD-CRASH: restart the hold core after it died, off the sidecar reader task.
///
/// A sync function that spawns, like `start_adapter_retry` and `start_reconnect_supervisor`: calling
/// the async `start_hold_core` from the reader task directly would make the reader future's type
/// recursive (the start spawns a core, whose reader is this task). The caller has already asked
/// `hold_core_restart_due`; the stamp is written by `start_hold_core` itself (A2). When the restart
/// cannot start, the hold ends with today's give-up error instead of leaving a label with no core.
pub(crate) fn restart_hold_core(app: tauri::AppHandle, generation: u64) {
    tauri::async_runtime::spawn(async move {
        if let Err(code) = start_hold_core(&app, generation).await {
            if code == HOLD_STALE {
                // A newer session owns the state now: ending "the hold" would end its hold.
                log_app(
                    "INFO",
                    "[hold] the session moved on, dropping the hold restart",
                );
                return;
            }
            log_app(
                "WARN",
                &format!("[hold] the hold core could not be restarted ({code}), ending the hold"),
            );
            end_hold_with_error(&app).await;
        }
    });
}

/// End a hold whose core is gone: the hold-core mark and the held flag go first (K4), then the
/// give-up error is written unless a user action or another Error already owns the status, and the
/// session is released like any give-up (R3). The hold never outlives its core with a label.
pub(crate) async fn end_hold_with_error(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .overrides
            .hold_core = false;
        crate::commands::vpn::set_held(app, false);
        let user_owns = state.user_disconnect_requested.load(Ordering::SeqCst)
            || *state
                .disconnecting
                .lock()
                .unwrap_or_else(|e| e.into_inner());
        let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        if !user_owns && status != VpnStatus::Error && status != VpnStatus::Disconnected {
            crate::commands::vpn::set_vpn_status(
                app,
                &state,
                VpnStatus::Error,
                Some(RECONNECT_GAVE_UP_REASON.to_string()),
            );
        }
    }
    crate::commands::vpn::teardown_session_sidecar(app).await;
}

/// Release the session after a hold ended, off the sidecar reader task (same reason as
/// `restart_hold_core`: the async teardown is awaited on its own task, never inside the reader).
/// The caller has already written the terminal status.
pub(crate) fn teardown_in_background(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        crate::commands::vpn::teardown_session_sidecar(&app).await;
    });
}

/// Window-independent auto-reconnect supervisor (STATUS-05 / D-01).
///
/// Spawned (via `tauri::async_runtime::spawn`, mirroring `start_monitor`) on an
/// UNEXPECTED drop from BOTH triggers:
/// - `sidecar.rs`'s `Terminated` arm (the sidecar process EXITED), and
/// - this module's `start_monitor` connectivity-loss path (the sidecar stayed
///   ALIVE but the tunnel is dead) — criterion 3.
///
/// It retries at a fixed snappy interval (no exponential backoff — D-02), emitting
/// `VpnStatus::Reconnecting` per attempt through the SINGLE mutator `set_vpn_status` (D-03),
/// fast-fails on instant deaths, and is generation-guarded so a manual reconnect /
/// disconnect that bumped `connection_generation` neutralizes a stale supervisor.
/// When the budget runs out it sets a terminal `VpnStatus::Error` carrying a STABLE secret-free
/// reason code — never a Russian string.
///
/// **28-02 — `queue` replaces the single `config_path`.** The supervisor now walks a list of
/// candidate config paths, origin first (`lifecycle::failover_queue`). A ONE-entry queue is the
/// unchanged path: the same server, the full `RECONNECT_MAX_ATTEMPTS`, `RECONNECT_GAVE_UP_REASON`
/// on give-up — byte-for-byte what shipped before, which is what every caller except the
/// tunnel-lost handoff passes. A longer queue is a failover walk: one attempt per candidate
/// (D-02), advancing on give-up, and `FAILOVER_EXHAUSTED_REASON` if the pass finds nobody (D-05).
///
/// Three properties the walk's SHAPE buys, each of which a different structure would lose:
/// - **One guard for the whole walk.** `ReconnectInProgressGuard::try_claim` is claimed ONCE,
///   before the outer loop, exactly where it was claimed before. Chaining a second
///   `start_reconnect_supervisor` per candidate cannot work — its own CAS refuses while the first
///   still holds the guard — and releasing the guard first opens a window for the sidecar
///   `Terminated` arm to start a competing supervisor. One guard is the CR-02 single-owner
///   property for free (T-28-06).
/// - **No FULL teardown between candidates.** `teardown_session_sidecar` mid-walk would release the
///   WinTUN adapter and the session state with it, and show the user a Disconnected edge in the
///   middle of a walk, so it happens exactly once, after the terminal write (T-28-05) — the
///   property `the_walk_offers_no_teardown_seam_between_candidates` guards.
///
///   This is NOT the same as «nothing happens between candidates», which is what this note used to
///   say. `respawn_sidecar` performs a NARROW, deliberate teardown of its own before each spawn:
///   restore the system DNS, drop the hosts block, and kill the previous core GRACEFULLY so it can
///   run its own killswitch/route cleanup. That is not optional politeness — without the DNS
///   restore the system still points at the dead core's proxy, the next candidate cannot resolve
///   its own server address, and every candidate fails (28-UAT G-28-1d: a walk that visited every
///   server and connected to none). The two are different things: the narrow one hands the OS back
///   what the dying core held, the full one hands back the tunnel itself.
///
///   The narrow teardown has a price, a short protection gap. The old core's dynamic WFP session,
///   and so its Kill Switch filters, dies with it; the next core installs its own only after the
///   adapter, DNS and routes are up. So between two cores no filter blocks traffic, on every
///   restart. The gap is measured by the `protection gap between cores` log line, stated in the
///   Kill Switch help, and owned by the D-12 decision (Phase 40 NET-02 shares it).
/// - **Ownership re-checked on every advance**, not only every attempt — an advance connects to a
///   DIFFERENT config, which is closer to a `vpn_connect` than to a retry (T-28-07). See
///   `run_failover_walk`'s doc comment for why an advance must NOT re-capture the generation.
///
/// `generation` is the `connection_generation` value captured by the trigger at the
/// moment of the drop; the supervisor re-checks it before every respawn / status
/// write via the loop's `live_generation` closure, and holds it frozen across the whole walk.
pub fn start_reconnect_supervisor(
    app: tauri::AppHandle,
    mut queue: Vec<String>,
    log_level: String,
    generation: u64,
    kind: crate::lifecycle::WalkKind,
) {
    tauri::async_runtime::spawn(async move {
        log_app(
            "INFO",
            &format!("[reconnect] supervisor started (generation {generation})"),
        );

        // Resolve the shared status/generation/intent handles from AppState ONCE.
        // The supervisor only owns cloned Arcs (it cannot hold a `tauri::State`
        // borrow across the loop), and routes EVERY status write through
        // `set_vpn_status` so the single-mutator invariant holds — it never writes
        // `vpn_status` or emits `"vpn-status"` directly (D-01/D-03).
        let state = match app.try_state::<crate::commands::AppState>() {
            Some(s) => s,
            None => {
                log_app(
                    "WARN",
                    "[reconnect] AppState unavailable — supervisor aborting",
                );
                return;
            }
        };
        let gen_arc = Arc::clone(&state.connection_generation);
        let disc_arc = Arc::clone(&state.disconnecting);
        let status_arc = Arc::clone(&state.vpn_status);
        let last_error_arc = Arc::clone(&state.last_error);

        // CR-02: ATOMICALLY claim the single-supervisor slot. While we hold `guard`,
        // THIS supervisor owns recovery for the current drop and the sidecar `Terminated`
        // arm must not spawn a second supervisor when our own respawned child dies again.
        // `guard` clears the flag on EVERY exit path (Recovered / Aborted / GaveUp, and
        // the GaveUp-suppression early return) via its Drop, so a genuine NEW drop AFTER
        // we give up still starts a fresh supervisor.
        //
        // The claim is a CAS (try_claim), NOT the old blind store: if another actor
        // already owns recovery — the recovery flow holding it across the «Восстановление»
        // wait, or a sibling supervisor that won a concurrent start — we are the loser of
        // the race and ABORT here instead of running a second, racing supervisor.
        let guard = match ReconnectInProgressGuard::try_claim(
            Arc::clone(&state.reconnect_in_progress),
            generation,
        ) {
            Some(g) => g,
            None => {
                log_app(
                    "INFO",
                    "[reconnect] another actor already owns recovery — not starting a second supervisor (CR-02)",
                );
                return;
            }
        };

        let user_disconnect_requested_arc = Arc::clone(&state.user_disconnect_requested);

        // How much came through the lost tunnel. Read before anything stops its core: the adapter
        // goes with it.
        let received = crate::net_egress::own_tunnel_in_octets(&mut None);
        // 36-09: the lost session's facts are read ONCE here (E-06) and decide whether the lost
        // server gets the D-07 HTTP/2 step.
        let (lost_facts, useless_runs) = {
            let mut ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let useless_runs = crate::session_override::note_run_lost(
                &mut ctx,
                &crate::lifecycle::canonical_path_key(&queue[0]),
                kind == crate::lifecycle::WalkKind::ServerDrop,
                received,
                Instant::now(),
            );
            (ctx.facts.clone(), useless_runs)
        };
        let lost_http3 = origin_is_http3(lost_facts.as_ref());
        let mut kind = crate::lifecycle::kind_after_useless_runs(
            kind,
            queue.len(),
            lost_http3,
            useless_runs.same,
        );

        // 36-11 (D-10, E-14): a real walk keeps the lost session's protection. If that session ran
        // with Kill Switch on, every candidate is spawned with it on (and with the lost local-network
        // value), whatever its own profile says; if it ran with it off, nothing is forced. Read once
        // here (E-06), from the facts the session recorded or, failing that, from the origin profile.
        // Written only while the session is still this walk's: a user connect or disconnect that got
        // in first owns the overrides and wins (36-08). The profile files are never written.
        //
        // WR-04: «still this walk's» is proved again WHILE HOLDING `session_context`, right before
        // the write. A manual connect bumps the generation first and resets the overrides later,
        // under that same lock, so a check made under the lock either sees the bump (no write) or
        // is followed by the reset (which wipes the write): the new session never inherits the
        // walk's forced values. The disk read and the id lookup happen BEFORE the lock.
        if queue.len() > 1 {
            let still_ours = || {
                crate::lifecycle::is_current_generation(generation, gen_arc.load(Ordering::SeqCst))
                    && !user_disconnect_requested_arc.load(Ordering::SeqCst)
                    // try_lock, not lock: this runs under `session_context`, and a blocking wait on
                    // the intent flag would add a lock order nobody else follows. Contention means a
                    // disconnect is being written right now, which is «not ours» anyway.
                    && match disc_arc.try_lock() {
                        Ok(flag) => !*flag,
                        Err(std::sync::TryLockError::Poisoned(e)) => !*e.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => false,
                    }
            };
            // Cheap early exit that also spares the disk read; the decision is the re-check below.
            if still_ours() {
                // A user retry set its overrides from the report of the walk it repeats (D-10); the
                // facts of the last candidate that ran are not the lost session's, so they are not
                // read again here.
                let lost = if kind != crate::lifecycle::WalkKind::Retry {
                    let origin_text = if lost_facts.is_some() {
                        None
                    } else {
                        crate::profile_store::read_text(std::path::Path::new(&queue[0])).ok()
                    };
                    crate::session_override::lost_session_facts(
                        lost_facts.clone(),
                        origin_text.as_deref(),
                    )
                } else {
                    None
                };
                // D-15: the report opens with what the walk starts with, so a retry can start the
                // same way. Ids and the origin path only; the path never leaves Rust (E-16).
                let origin_id = config_id_for_path(&queue[0]);
                let mut ctx = state
                    .session_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let opened = still_ours();
                if opened {
                    if kind != crate::lifecycle::WalkKind::Retry {
                        ctx.overrides = crate::session_override::walk_start_overrides(
                            &ctx.overrides,
                            lost.as_ref(),
                        );
                    }
                    ctx.pending_notes.clear();
                    crate::session_override::begin_walk_report(&mut ctx, &queue[0], origin_id);
                }
                drop(ctx);
                // E-15 / D-14: from here until the walk ends the plates of intermediate candidates
                // stay silent; the landing plate or the single «all failed» plate is the only news.
                if opened {
                    set_notify_hold(&app, true);
                    if crate::lifecycle::asks_lost_server(kind, queue.len(), lost_http3) {
                        // The first attempt comes after the answer: do not look connected until then.
                        crate::commands::vpn::set_vpn_status(
                            &app,
                            &state,
                            VpnStatus::Reconnecting,
                            None,
                        );
                    }
                }
            }
        }

        // A dead tunnel does not tell a dead server from a broken session, the server itself does. A
        // walk waits for its answer (up to 3 s), which decides whether that server comes first. In
        // the other cases it is tried anyway and nobody asks: a connection that says nothing and
        // closes, right after a drop, is worth a look to a filter on the way.
        // A walk stays one for its report, whatever happens to the queue below.
        let is_walk = queue.len() > 1;
        if crate::lifecycle::asks_lost_server(kind, queue.len(), lost_http3) {
            kind = kind_after_answer(kind, &ask_lost_server_and_log(&queue[0]).await);
        }
        let kind = kind;

        if let Some(pause) =
            crate::lifecycle::pause_before_reconnect(useless_runs, queue.len(), rand::random())
        {
            log_app(
                "INFO",
                &format!(
                    "[reconnect] the tunnel broke {} times in a row soon after it connected ({} with this server), {} bytes came through it - the next try is in {} s",
                    useless_runs.all,
                    useless_runs.same,
                    interval_bytes_text(received),
                    pause.as_secs()
                ),
            );
            crate::commands::vpn::set_vpn_status_reconnect_pause(&app, &state, pause.as_secs());
            let network = physical_network();
            let paused_at = Instant::now();
            let over = || {
                if gen_arc.load(Ordering::SeqCst) != generation
                    || user_disconnect_requested_arc.load(Ordering::SeqCst)
                    || *disc_arc.lock().unwrap_or_else(|e| e.into_inner())
                {
                    // The loop below sees the same and stops.
                    return Some("the session is no longer ours");
                }
                let core = state.sidecar_child.lock();
                if core.unwrap_or_else(|e| e.into_inner()).is_none() {
                    // Its Kill Switch is gone with it.
                    return Some("the lost core has exited");
                }
                let now = physical_network();
                (now.is_some() && now != network).then_some("the PC is on another network")
            };
            let core_back = || {
                let ctx = state.session_context.lock();
                let ctx = ctx.unwrap_or_else(|e| e.into_inner());
                crate::session_override::core_back_since(&ctx, paused_at)
            };
            let passes = || probe_gate_once(Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS));
            match wait_before_reconnect(pause, over, core_back, passes).await {
                PauseEnd::Over => {}
                PauseEnd::Cut(why) => {
                    log_app("INFO", &format!("[reconnect] the pause ends early: {why}"));
                }
                PauseEnd::CoreIsBack => {
                    log_app(
                        "INFO",
                        &format!(
                            "[reconnect] the lost core carries traffic again after {} s - it stays, no new one is started",
                            paused_at.elapsed().as_secs()
                        ),
                    );
                    {
                        let ctx = state.session_context.lock();
                        let mut ctx = ctx.unwrap_or_else(|e| e.into_inner());
                        crate::session_override::confirm_traffic(&mut ctx, Instant::now());
                    }
                    keep_self_recovered_core(&app);
                    // A core that ends in this very moment leaves the rest to this supervisor.
                    if holds_core(&app) {
                        end_unstarted_walk(&app, generation);
                        drop(guard);
                        recover_unseen_core_end(&app, generation);
                        return;
                    }
                    log_app(
                        "WARN",
                        "[reconnect] the core that was to stay has exited - a new one is started",
                    );
                }
            }
        }

        // «Авто-режим» may have been switched off in the meantime. Then only the lost server is left,
        // as if the mode had been off from the start. A walk that the user asked for has its own rule.
        if is_walk
            && kind != crate::lifecycle::WalkKind::Retry
            && !crate::app_settings::get_failover_settings().enabled
        {
            log_app(
                "INFO",
                "[failover] «Авто-режим» switched off before the walk — only the lost server is tried",
            );
            queue.truncate(1);
        }
        let queue = queue;

        // 28-02: how many attempts a REAL candidate of this queue gets. A one-entry queue keeps
        // the full reboot-surviving budget. Index 1 is asked because on a walk the budget is
        // index-dependent — the ORIGIN (index 0) has a rule of its own — and this value is what the
        // log lines and the give-up marker below are about: they describe what each server the walk
        // actually tries was given. The per-candidate budget used by the loop is computed INSIDE
        // the closure, from that candidate's own index.
        //
        // 36-09: the walk is data. Every later decision (attempts, protocol, 5 s limit, label) is
        // read from this plan, never recomputed per candidate.
        let plan = crate::lifecycle::walk_plan(kind, queue.len(), lost_http3);
        let per_candidate = plan.get(1).map_or_else(
            || crate::lifecycle::per_candidate_attempt_budget(kind, queue.len(), 1),
            |step| step.attempts,
        );
        if queue.len() > 1 {
            // What happens to the ORIGIN is the whole difference between the two causes, so the log
            // says which one this walk is. A line that calls the origin skipped where it was in
            // fact retried ten times is exactly the kind of drift that makes a log worse than none.
            // FINDINGS «Misleading lines»: the note is computed from the walk's real first step,
            // so a server drop on an HTTP/3 origin (one HTTP/2 attempt there) never reads as skipped.
            let origin_first = plan.first().is_some_and(|step| step.attempts > 0);
            let origin_note = origin_note(kind, origin_first);
            let limit_note = match plan.get(1).and_then(|step| step.first_answer_limit) {
                Some(limit) => format!(", first answer within {} s", limit.as_secs()),
                None => String::new(),
            };
            log_app(
                "INFO",
                &format!(
                    "[failover] walking {} candidates, {per_candidate} attempt(s) each{limit_note}; {origin_note}",
                    queue.len()
                ),
            );
        }

        // No candidate is started while the PC has no network: the new core would end at once, and
        // the one it replaces takes the Kill Switch block along. Where the give-up below would hold
        // the block, the wait has no end either. Otherwise it is as long as the recovery flow's.
        let network_wait = match crate::kill_switch_hold::hold_decision(&supervisor_hold_facts(
            &app,
            lost_facts.as_ref(),
            false,
            kind == crate::lifecycle::WalkKind::Retry,
        )) {
            crate::kill_switch_hold::HoldDecision::Hold => None,
            crate::kill_switch_hold::HoldDecision::Release => Some(NETWORK_WAIT_POLLS),
        };

        // The protocol of the newest attempt, written by `try_connect` before each spawn and read
        // once the walk returns: a recovery on an HTTP/2 attempt pins HTTP/2 for the session (D-09).
        let last_protocol = Arc::new(Mutex::new(crate::lifecycle::StepProtocol::Profile));

        // The outer queue walk. Each candidate runs the UNCHANGED bounded loop; the walk only
        // decides whether to advance. `run_one_candidate` rebuilds the injected closures per
        // candidate because `run_reconnect_loop` consumes them — they are Arc clones, so this is
        // cheap, and it is what lets each candidate carry its own config path.
        let order = crate::lifecycle::walk_order(kind, queue.len());
        let walk = run_failover_walk(
            &order,
            |index| {
                let candidate = queue[index].clone();
                let another_left = crate::lifecycle::another_server_left(&order, &plan, index);
                // THIS step of the walk plan: its attempts, protocol, first-answer limit and label.
                // Copied out here, before the `async move`, so the plan stays borrowable by the
                // next candidate.
                let step = plan[index];
                let candidate_budget = step.attempts;
                // Whether the progress line talks about ANOTHER server (or the D-07 HTTP/2 retry of
                // the lost one) rather than about retries of the same one. The plan says so; the
                // supervisor no longer derives it from the queue length and the index.
                let (_, _, walking) = step_progress(&step.label, 1, candidate_budget);
                // The candidate's DISPLAY NAME, read here for the same borrow reason as above.
                // Resolved ONLY when the line names a server: on a plain reconnect the server has
                // not changed, so naming it would add a word and no information. The D-07 HTTP/2
                // step names the lost server itself (`candidate` is queue[0] there). `None` when the
                // config is unreadable or unnamed: the frontend then falls back to a sentence that
                // does not pretend to know (see `reconnectLabel.ts`). D-29: the display name only.
                let candidate_name = if walking {
                    crate::commands::manifest::current_display_name(&candidate)
                } else {
                    None
                };
                let step_limit = step.first_answer_limit;
                let last_protocol = Arc::clone(&last_protocol);
                let app = app.clone();
                let log_level = log_level.clone();
                let status_arc = Arc::clone(&status_arc);
                let last_error_arc = Arc::clone(&last_error_arc);
                let gen_arc = Arc::clone(&gen_arc);
                let disc_arc = Arc::clone(&disc_arc);
                let durable_arc = Arc::clone(&user_disconnect_requested_arc);
                async move {
                    // 28-03 (D-04): a candidate past the origin is a real SWITCH — a different
                    // server, so a different exit country and address. Stamp the pending connect
                    // origin BEFORE the respawn so this candidate's `Connected` edge resolves to
                    // the EXISTING `autoSwitched` plate instead of a generic «Подключено»; the
                    // user's global notification toggle still gates it. Index 0 is the origin
                    // server and gets no stamp, not even one left by a step before it — a
                    // successful retry moved nobody.
                    //
                    // Re-stamped PER CANDIDATE, not once per walk: a failed candidate's terminal
                    // Error edge legitimately consumes the origin, so a single up-front stamp
                    // would be spent by candidate #2's failure and #3's success would read Manual.
                    crate::notify::stamp_failover_connect_origin(&app, index);

                    // E-07: a candidate whose profile vanished or does not parse is passed at
                    // once: no spawn, no respawn teardown and none of the 5 s spent on a core that
                    // cannot start. Index and code only in the log (D-29).
                    if let Some(code) = skip_code_for_step(index, &step, || {
                        crate::session_override::precheck_profile(&candidate)
                    }) {
                        log_app(
                            "INFO",
                            &format!(
                                "[failover] candidate #{index} skipped at once: {code} (E-07)"
                            ),
                        );
                        record_walk_step(
                            &app,
                            generation,
                            &candidate,
                            step.protocol == crate::lifecycle::StepProtocol::Http2,
                            crate::session_override::walk_step_reason(Some(code), None, None),
                        );
                        return SupervisorOutcome::GaveUp;
                    }

                    // Injected predicates for the testable core, rebuilt for this candidate.
                    let live_generation = {
                        let gen_arc = Arc::clone(&gen_arc);
                        move || gen_arc.load(Ordering::SeqCst)
                    };
                    // T-31: a user disconnect is observed via EITHER the transient `disconnecting`
                    // flag OR the DURABLE `user_disconnect_requested` flag. The transient one is
                    // cleared at the end of `vpn_disconnect` (WR-01), so a supervisor re-reading
                    // intent after the disconnect completed would miss it and let an in-flight
                    // respawn flip back to Connected (the double-press UAT bug). The durable flag
                    // persists until the next vpn_connect, so the OR sees the user's intent at
                    // every decision point — including the post-success re-check below.
                    let user_disconnected = {
                        let disc_arc = Arc::clone(&disc_arc);
                        let durable = Arc::clone(&durable_arc);
                        move || {
                            *disc_arc.lock().unwrap_or_else(|e| e.into_inner())
                                || durable.load(Ordering::SeqCst)
                        }
                    };

                    // Progress for the UI via the single mutator (D-03). The counts are non-secret
                    // (D-09), so the marker is safe to log/emit.
                    //
                    // WHAT THE TWO NUMBERS MEAN depends on which situation this is, and getting
                    // that wrong is the UAT complaint (2026-08-26). On a plain reconnect of
                    // ONE server they are the retry index — «Попытка 3 из 10», which is exactly what
                    // a person wants to know. On a failover WALK every candidate gets a single
                    // attempt, so the same fields rendered «Попытка 1 из 1» on server after server:
                    // a counter that never moved, over a process the user could not see. On a walk
                    // they now carry the QUEUE position instead — which server of how many — and
                    // the `failover` flag tells the frontend which sentence to render.
                    let on_reconnecting = {
                        let app = app.clone();
                        let candidate = candidate.clone();
                        move |attempt: u32| {
                            let (shown, total, walking) =
                                step_progress(&step.label, attempt, candidate_budget);
                            // D-07 / D-08 / D-09: the label says when this attempt runs over HTTP/2,
                            // whether the step asks for it or the session is already pinned to it.
                            let pinned = http2_pinned(&app, &candidate);
                            let http2_retry = pinned
                                || attempt_protocol(&step, attempt, pinned)
                                    == crate::lifecycle::StepProtocol::Http2;
                            // E-16 / D-29: counts only. The candidate's name reaches the screen through
                            // the progress event below, never through app.log or the activity log.
                            let marker = if walking {
                                format!("failover candidate {shown}/{total}")
                            } else {
                                format!("reconnect attempt {shown}/{total}")
                            };
                            log_app("INFO", &format!("[reconnect] {marker}"));
                            app.emit(
                                "vpn-log",
                                serde_json::json!({ "message": marker, "level": "info" }),
                            )
                            .ok();
                            if let Some(state) = app.try_state::<crate::commands::AppState>() {
                                crate::commands::vpn::set_vpn_status_reconnecting_attempt(
                                    &app,
                                    &state,
                                    shown,
                                    total,
                                    walking,
                                    candidate_name.clone(),
                                    http2_retry,
                                );
                            }
                        }
                    };

                    // The real respawn + wait-for-connected attempt. Returns (succeeded,
                    // elapsed, failure_reason): elapsed feeds the fast-fail decision so an
                    // instant death is counted without sleeping the full window; failure_reason
                    // is the specific Error this attempt landed (read from `last_error`) so the
                    // loop can short-circuit a terminal reason (02-10, T-10-03).
                    let announce = on_reconnecting.clone();
                    let try_connect = {
                        let app = app.clone();
                        let candidate = candidate.clone();
                        let log_level = log_level.clone();
                        let status_arc = Arc::clone(&status_arc);
                        let last_error_arc = Arc::clone(&last_error_arc);
                        move |attempt: u32| {
                            let announce = announce.clone();
                            let app = app.clone();
                            let candidate = candidate.clone();
                            let log_level = log_level.clone();
                            let status_arc = Arc::clone(&status_arc);
                            let last_error_arc = Arc::clone(&last_error_arc);
                            let last_protocol = Arc::clone(&last_protocol);
                            async move {
                                match wait_for_way_out(&app, generation, network_wait).await {
                                    WayOut::Present => {}
                                    // The wait has shown «Восстановление», the attempt goes on.
                                    WayOut::Returned => announce(attempt),
                                    // The loop asks the same question and ends.
                                    WayOut::NotOurs => return (false, Duration::ZERO, None),
                                    WayOut::TimedOut => {
                                        let reason = crate::lifecycle::RECOVERY_TIMEOUT_REASON;
                                        if let Some(state) =
                                            app.try_state::<crate::commands::AppState>()
                                        {
                                            crate::commands::vpn::record_failure_cause(
                                                &state, reason,
                                            );
                                        }
                                        return (false, Duration::ZERO, Some(reason.to_string()));
                                    }
                                }
                                let start = Instant::now();
                                // This attempt's protocol: the step's own, or the alternation of the
                                // one-entry queue (D-08). Recorded before the spawn so a recovery on
                                // this very attempt pins HTTP/2 (D-09).
                                let step_protocol = attempt_protocol(
                                    &step,
                                    attempt,
                                    http2_pinned(&app, &candidate),
                                );
                                *last_protocol.lock().unwrap_or_else(|e| e.into_inner()) =
                                    step_protocol;
                                // FAB-R1: pass the supervisor's captured `generation` so the
                                // respawn can re-check ownership before storing its child (a
                                // mid-respawn switch bump makes this attempt stale). It stays the
                                // generation captured AT THE DROP for every candidate — see
                                // `run_failover_walk` for why an advance must not re-capture it.
                                set_another_server_left(&app, another_left);
                                let ok = respawn_and_wait(
                                    &app,
                                    &candidate,
                                    &log_level,
                                    &status_arc,
                                    generation,
                                    step_protocol,
                                    step_limit,
                                )
                                .await;
                                set_another_server_left(&app, false);
                                // On failure, read the specific Error reason the attempt landed so
                                // the loop can short-circuit a terminal one. Only meaningful when
                                // !ok; on success the reason is irrelevant (loop → Recovered).
                                let reason = if ok {
                                    None
                                } else {
                                    last_error_arc
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clone()
                                };
                                (ok, start.elapsed(), reason)
                            }
                        }
                    };

                    let sleep_interval =
                        || async { tokio::time::sleep(crate::lifecycle::RECONNECT_INTERVAL).await };
                    let outcome = run_reconnect_loop(
                        generation,
                        candidate_budget,
                        try_connect,
                        user_disconnected,
                        live_generation,
                        on_reconnecting,
                        sleep_interval,
                    )
                    .await;
                    // D-15: a step that tried the server and did not get it is part of the report.
                    // The cause is the one the last attempt recorded; a recovered or cut-short step
                    // says nothing against its server.
                    if step.attempts > 0
                        && !matches!(
                            outcome,
                            SupervisorOutcome::Recovered | SupervisorOutcome::Aborted
                        )
                    {
                        let recorded = last_error_arc
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        // A PC without a network says nothing against a server.
                        if recorded.as_deref() != Some(crate::lifecycle::RECOVERY_TIMEOUT_REASON) {
                            record_walk_step(
                                &app,
                                generation,
                                &candidate,
                                step.protocol == crate::lifecycle::StepProtocol::Http2,
                                crate::session_override::walk_step_reason(
                                    None,
                                    last_attempt_failure_of(&app),
                                    recorded.as_deref(),
                                ),
                            );
                        }
                    }
                    outcome
                }
            },
            // T-28-07 + FB-03: the queue-advance gate. An advance spawns a sidecar for a
            // DIFFERENT config, so it must re-prove — against the SAME frozen captured
            // generation — that this walk still owns the session, AND that the user has not
            // revoked the permission that authorized it in the first place. `get_failover_settings`
            // is otherwise read only at queue-build time, so «Авто-режим» switched OFF mid-walk was
            // silently ignored (FB-03). One small file read per advance, at most N-1 times per
            // walk. The decision itself is the pure `lifecycle::failover_advance`.
            || {
                let user_intent = *disc_arc.lock().unwrap_or_else(|e| e.into_inner())
                    || user_disconnect_requested_arc.load(Ordering::SeqCst);
                let still_ours = crate::lifecycle::is_current_generation(
                    generation,
                    gen_arc.load(Ordering::SeqCst),
                );
                // Fails closed exactly like the build-time read: an unreadable/corrupt
                // `app_settings.json` reads OFF, and OFF here simply stops the walk — the current
                // candidate has already run and nothing is torn down mid-flight (D-06 intact).
                let failover_enabled = crate::app_settings::get_failover_settings().enabled;
                let advance =
                    crate::lifecycle::failover_advance(user_intent, still_ours, failover_enabled);
                // D-29: which of the facts refused, never a path or a server name.
                let why = match advance {
                    crate::lifecycle::FailoverAdvance::Allowed => return advance,
                    crate::lifecycle::FailoverAdvance::NotOurs => {
                        "the session is no longer ours (T-28-07)"
                    }
                    crate::lifecycle::FailoverAdvance::SwitchedOff => {
                        "«Авто-режим» switched off mid-walk (FB-03)"
                    }
                };
                log_app("INFO", &format!("[failover] queue advance refused — {why}"));
                advance
            },
        )
        .await;

        // The walk is over, whatever its outcome (landed, aborted, gave up): the hold ends here, so
        // the terminal Error written below is not held, and a user action after this point is never
        // silenced. The landing `Connected` edge has already fired by the time the walk returns.
        set_notify_hold(&app, false);
        // D-15: the report is complete before the terminal Error below tells the screen to ask for it.
        if is_walk {
            close_walk_report(&app, generation, walk.queue_exhausted);
        }

        let outcome = walk.outcome;
        if walk.queue_exhausted {
            log_app(
                "WARN",
                &format!(
                    "[failover] one pass over {} candidates finished with no answer (D-05)",
                    queue.len()
                ),
            );
        } else if let Some(switched_to) = failover_switch_target(&walk, &queue) {
            // FB-01 belt-and-braces: re-verify ownership one last time IMMEDIATELY before the
            // announcement. `run_reconnect_loop` now refuses to classify a success as `Recovered`
            // once the generation moved, so an `Aborted`-shaped race should never reach here — but
            // this emit is the moment the app tells the user (and the window's pointer) which
            // server they are on, and a wrong answer here is invisible and permanent for the
            // session. If someone else owns the session now, say nothing: their own connect path
            // already moved the pointer.
            let still_ours =
                crate::lifecycle::is_current_generation(generation, gen_arc.load(Ordering::SeqCst));
            if !still_ours {
                log_app(
                    "INFO",
                    "[failover] switch announcement suppressed — the session is no longer ours (FB-01)",
                );
            }
            if still_ours {
                // Non-secret: the INDEX in the priority list, never the config path or server name
                // (D-09/D-29). The user-facing announcement of the switch is the frontend's job.
                log_app(
                    "INFO",
                    &format!(
                        "[failover] recovered on candidate #{} of {} (D-04: the frontend announces the switch)",
                        walk.candidate_index + 1,
                        queue.len()
                    ),
                );
                // 28-03 (OQ-1): tell the window WHICH config it is now on, so its frontend-owned
                // active-config pointer follows the server Rust actually connected. Without this,
                // Rust is on B while Routing/Settings/the status panel all still describe A, and
                // the NEXT drop would restart its walk from the original origin
                // (`App.tsx:790-803` documents this exact desync for the retired auto-switch
                // engine).
                //
                // Deliberately the EXISTING `vpn-flow` channel with the same payload shape as the
                // tray connect (`tray.rs`) — not a second channel, and not a Rust write into
                // frontend storage. The switch travels the same direction every other status fact
                // already travels, and the frontend keeps ownership of the pointer.
                //
                // D-29 / T-28-12: origin + action + the config PATH only. Paths already cross this
                // boundary in both directions via the config commands and the tray connect; no
                // credential is added. The log line above still carries only the index.
                app.emit(
                    "vpn-flow",
                    serde_json::json!({
                        "action": "connect",
                        "origin": FAILOVER_FLOW_ORIGIN,
                        "configPath": switched_to,
                    }),
                )
                .ok();
            }
        }

        match outcome {
            SupervisorOutcome::Recovered => {
                log_app("INFO", "[reconnect] reconnect succeeded");
                if let Some(landed) = queue.get(walk.candidate_index) {
                    let protocol = *last_protocol.lock().unwrap_or_else(|e| e.into_inner());
                    record_recovery_protocol(
                        &app,
                        generation,
                        landed,
                        walk.candidate_index,
                        protocol,
                    );
                    // D-07: the walk landed, so the drop's one summary closes here. Only another
                    // server is named; the manifest is read outside every lock.
                    let action =
                        crate::session_override::landing_action(walk.candidate_index, protocol);
                    let landed_id = (action == crate::drop_journal::DropAction::Failover)
                        .then(|| config_id_for_path(landed))
                        .flatten();
                    close_drop_draft(&app, action, landed_id);
                }
                // D-11: the user is told when the walk kept a Kill Switch the landed profile has off.
                // Two sentences, as for the HTTP/2 note: English fixed for app.log, the app's language
                // for the activity log panel. No server name in either (E-16).
                let landed_facts = state
                    .session_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .facts
                    .clone();
                let still_ours = crate::lifecycle::is_current_generation(
                    generation,
                    gen_arc.load(Ordering::SeqCst),
                ) && !user_disconnect_requested_arc.load(Ordering::SeqCst);
                if still_ours
                    && landed_with_kept_killswitch(landed_facts.as_ref(), walk.candidate_index)
                {
                    log_app(
                        "INFO",
                        "[failover] landed with Kill Switch kept on for this connection",
                    );
                    let ru = crate::tray::get_locale(&app) == "ru";
                    app.emit(
                        "vpn-log",
                        serde_json::json!({
                            "message": crate::session_override::session_note_text(
                                crate::session_override::SessionNote::KillswitchKept,
                                ru,
                            ),
                            "level": "info",
                        }),
                    )
                    .ok();
                }
                drop(guard);
                recover_unseen_core_end(&app, generation);
            }
            SupervisorOutcome::Aborted => {
                log_app(
                    "INFO",
                    "[reconnect] supervisor aborted (user intent / generation advanced)",
                );
                // T-31: distinguish the TWO abort causes — they need opposite handling.
                //
                //  - USER DISCONNECT (durable intent set): the abort may have happened
                //    AFTER a successful respawn (the in-flight attempt connected just as
                //    the user clicked Disconnect), leaving a respawned sidecar ALIVE and
                //    the status flipped back to Connected. The user's Disconnect must
                //    WIN: force a clean Disconnected and tear down that respawned sidecar
                //    (it holds the WinTUN adapter + killswitch — R3). This is the fix for
                //    the "Disconnect flashes an error then flips back to Connected, needs
                //    a second press" UAT bug.
                //
                //  - GENERATION ADVANCE from a manual RECONNECT (durable intent NOT set):
                //    a NEW session owns the sidecar now. We must NOT touch it — leave the
                //    status/sidecar to that new session (unchanged behavior).
                //
                // WR-05: before either branch, hand back the `AutoSwitch` this walk stamped for
                // the candidate it was on. `maybe_fire` consumes the pending origin only on a
                // terminal status edge, and the generation-advance branch below deliberately
                // produces none — so the stamp survived the walk and the next TRAY connect, which
                // stamps no origin of its own, was announced as «Переключено автоматически» for a
                // connect the person made by hand. Window-driven manual connects were safe only
                // because `App.tsx` stamps `manual` first. Done for BOTH abort causes: the
                // user-disconnect branch usually spends the stamp through the `set_vpn_status`
                // below, but only when that write is a genuine transition, so it is not a
                // guarantee. `release_failover_connect_origin` is a compare-and-clear on the exact
                // value this walk would have placed, so it cannot clobber an origin the new
                // session already stamped for itself, and it touches neither the status nor the
                // sidecar — the two things this arm must leave alone.
                crate::notify::release_failover_connect_origin(&app, walk.candidate_index);
                // D-09 / E-01: the user's disconnect always releases; the rule is asked so that this
                // site answers through the same table as the other give-up sites.
                if abort_releases_session(
                    user_disconnect_requested_arc.load(Ordering::SeqCst),
                    *status_arc.lock().unwrap_or_else(|e| e.into_inner()),
                ) && crate::kill_switch_hold::hold_decision(&live_hold_facts(
                    &app,
                    crate::kill_switch_hold::GiveUpPath::SupervisorAborted,
                    false,
                    true,
                )) == crate::kill_switch_hold::HoldDecision::Release
                {
                    if let Some(state) = app.try_state::<crate::commands::AppState>() {
                        log_app(
                            "INFO",
                            "[reconnect] aborted by user disconnect — forcing Disconnected and releasing any respawned sidecar (T-31)",
                        );
                        crate::commands::vpn::set_vpn_status(
                            &app,
                            &state,
                            VpnStatus::Disconnected,
                            None,
                        );
                    }
                    // Release the (possibly just-respawned, Connected) sidecar so the
                    // killswitch/adapter can't strand traffic and the next connect is
                    // clean. No-op if the attempt never spawned one. Done OUTSIDE the
                    // `state` borrow (teardown is async / takes the child lock).
                    crate::commands::vpn::teardown_session_sidecar(&app).await;
                }
            }
            SupervisorOutcome::GaveUp | SupervisorOutcome::TerminalFailure => {
                // One final generation re-check before the terminal write so a
                // session that was reconnected/disconnected during the last attempt
                // is not clobbered with an Error.
                let still_ours = crate::lifecycle::is_current_generation(
                    generation,
                    gen_arc.load(Ordering::SeqCst),
                );
                let user_disconnecting = *disc_arc.lock().unwrap_or_else(|e| e.into_inner());
                if !still_ours || user_disconnecting {
                    log_app(
                        "INFO",
                        "[reconnect] gave up but session no longer ours — suppressing terminal Error",
                    );
                    return;
                }
                // D-05: which honest failure was this? A multi-candidate pass that found nobody
                // is «none of your servers answered»; a one-server queue is the unchanged «this
                // server would not come back». Same guards above either way — only the code and
                // the log line differ.
                //
                // D-02 (30.1 blocker 2): a RECOGNISED recorded cause wins over both. The slot is
                // the same one every attempt already writes its failure into, and the only value
                // preferred is one of ours — see `terminal_reason_for_give_up` for why the
                // allowlist may not be widened to «any recorded cause».
                let recorded = last_error_arc
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let reason = walk.give_up_reason(recorded.as_deref());
                let marker = if reason == crate::lifecycle::RECOVERY_TIMEOUT_REASON {
                    "gave up: this PC got no network in time".to_string()
                } else if walk.queue_exhausted {
                    format!(
                        "failover exhausted: {} candidates, {per_candidate} attempt(s) each, none answered",
                        queue.len()
                    )
                } else {
                    format!("reconnect gave up after {per_candidate}/{per_candidate}")
                };
                log_app("WARN", &format!("[reconnect] {marker}"));
                app.emit(
                    "vpn-log",
                    serde_json::json!({ "message": marker, "level": "warn" }),
                )
                .ok();
                // D-09 / D-10: a session that had connected, whose OWN profile has Kill Switch on,
                // keeps its block when the app gives up: one hold core on the origin server instead
                // of the teardown below. The profile values are the lost session's (captured at the
                // start of this walk), never the spawn facts of a candidate (E-02). A terminal
                // reason, a user disconnect and a user retry release exactly as before. Asked
                // before any Error is written or any core is stopped.
                //
                // After a walk the recorded reason is the one of the last server alone. A wrong
                // password there must not open the internet of the session that was lost with
                // another server: only what fails everywhere counts as terminal then.
                let terminal = if walk.cause_is_of_another_server() {
                    crate::lifecycle::fails_on_every_server
                } else {
                    crate::lifecycle::is_terminal_reason
                };
                let facts = supervisor_hold_facts(
                    &app,
                    lost_facts.as_ref(),
                    matches!(outcome, SupervisorOutcome::TerminalFailure)
                        || recorded.as_deref().is_some_and(terminal),
                    user_disconnecting || kind == crate::lifecycle::WalkKind::Retry,
                );
                if crate::kill_switch_hold::hold_decision(&facts)
                    == crate::kill_switch_hold::HoldDecision::Hold
                {
                    log_app(
                        "INFO",
                        "[hold] the supervisor gave up on a connected Kill Switch session, keeping the block (D-09)",
                    );
                    close_drop_draft(&app, crate::drop_journal::DropAction::GaveUp, None);
                    if let Some(state) = app.try_state::<crate::commands::AppState>() {
                        // The hold core runs on the server the user chose, not on the last
                        // candidate of a walk.
                        state.commit_live_config_path(&queue[0]);
                        crate::commands::vpn::set_vpn_status(
                            &app,
                            &state,
                            VpnStatus::Reconnecting,
                            None,
                        );
                    }
                    match start_hold_core(&app, generation).await {
                        Ok(()) => return,
                        // Whoever took the session over owns its status.
                        Err(code) if code == HOLD_STALE => return,
                        Err(code) => {
                            log_app(
                                "WARN",
                                &format!(
                                    "[hold] the hold core could not start ({code}), releasing as before"
                                ),
                            );
                            // The user may have acted while the core was starting: whoever moved
                            // the session owns it.
                            if user_disconnect_requested_arc.load(Ordering::SeqCst)
                                || !crate::lifecycle::is_current_generation(
                                    generation,
                                    gen_arc.load(Ordering::SeqCst),
                                )
                            {
                                return;
                            }
                        }
                    }
                }
                // D-14: a walk that found nobody says so on its one plate. Left before the Error is
                // written, because the writer reads the pending notes on that very edge; a stale
                // Kill Switch note of the last candidate goes with it.
                if let Some(state) = app.try_state::<crate::commands::AppState>() {
                    state
                        .session_context
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending_notes = terminal_plate_notes(walk.queue_exhausted);
                }
                // D-07: the drop ends here without a working server, whichever give-up code it
                // earned. Closed before the terminal status write so the window's drop notice
                // (which reads the journal on the status edge) finds the entry.
                close_drop_draft(&app, crate::drop_journal::DropAction::GaveUp, None);
                // Terminal Error through the single mutator carrying the STABLE
                // secret-free reason code — the user-facing wording is the i18n key
                // on the frontend (Task 4), NOT a Russian literal here.
                if let Some(state) = app.try_state::<crate::commands::AppState>() {
                    crate::commands::vpn::set_vpn_status(
                        &app,
                        &state,
                        VpnStatus::Error,
                        Some(reason.to_string()),
                    );
                }
                // R3 (UAT 65692c test 7): the last respawned sidecar is STILL ALIVE,
                // holding the WinTUN adapter + the killswitch but with NO working tunnel.
                // Leaving it fail-closes ALL traffic until the app restarts AND makes the
                // next vpn_connect refuse with "VPN is already running". Release it now —
                // the terminal Error is already written above; while `guard`
                // (reconnect_in_progress) is still held the sidecar Terminated arm defers,
                // and after it drops the arm keeps the already-set Error (R3 guard).
                crate::commands::vpn::teardown_session_sidecar(&app).await;
            }
        }
    });
}

/// How often a wait for the network looks for it.
const WAY_OUT_POLL: Duration = Duration::from_secs(1);

/// The five minutes the recovery flow waits for the network, counted in looks.
const NETWORK_WAIT_POLLS: u32 =
    RECOVERY_TIMEOUT_CHECKS * (ADAPTER_POLL_INTERVAL_SECS / WAY_OUT_POLL.as_secs()) as u32;

/// How a wait for a way out of this PC ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayOut {
    /// There was one, nothing was waited for.
    Present,
    /// It came back.
    Returned,
    /// The limit passed without one.
    TimedOut,
    /// The user ended the session, or another one took over.
    NotOurs,
}

/// The wait itself. `limit` is a number of looks and not a time: a PC that slept through the wait
/// has not waited, and after a wake its network needs some seconds. A network that comes back counts
/// once it is still there `settle` later: a weak Wi-Fi shows up for a moment, and the core that is
/// started for it ends at once, with the one that had the block already gone.
async fn poll_for_way_out(
    present: impl Fn() -> bool,
    ours: impl Fn() -> bool,
    on_wait: impl FnOnce(),
    limit: Option<u32>,
    poll: Duration,
    settle: Duration,
) -> WayOut {
    if !ours() {
        return WayOut::NotOurs;
    }
    if present() {
        return WayOut::Present;
    }
    on_wait();
    let mut looks = 0u32;
    loop {
        tokio::time::sleep(poll).await;
        if !ours() {
            return WayOut::NotOurs;
        }
        if present() {
            tokio::time::sleep(settle).await;
            if !ours() {
                return WayOut::NotOurs;
            }
            if present() {
                return WayOut::Returned;
            }
        }
        looks = looks.saturating_add(1);
        if limit.is_some_and(|limit| looks >= limit) {
            return WayOut::TimedOut;
        }
    }
}

/// Whoever replaces the core of a session waits here first. A core without a network ends at once,
/// and the one that was stopped for it has taken its Kill Switch block along: the PC would be open
/// in the very moment its network returns. The old core just stays and never ends by itself.
async fn wait_for_way_out(app: &tauri::AppHandle, generation: u64, limit: Option<u32>) -> WayOut {
    let on_wait = || {
        log_app(
            "INFO",
            "[connectivity] this PC has no way out: the core stays as it is, no new one is started until there is one",
        );
        if let Some(state) = app.try_state::<crate::commands::AppState>() {
            show_recovering(app, &state);
        }
    };
    let ours = || session_is_ours(app, generation);
    let end = poll_for_way_out(
        core_finds_a_way_out,
        ours,
        on_wait,
        limit,
        WAY_OUT_POLL,
        NETWORK_SETTLES,
    )
    .await;
    match end {
        WayOut::Returned => log_app("INFO", "[connectivity] this PC has a way out again"),
        WayOut::TimedOut => log_app("WARN", "[connectivity] this PC got no way out in time"),
        WayOut::Present | WayOut::NotOurs => {}
    }
    end
}

/// «Восстановление»: the PC itself has no network. The status goes through its one owner (D-01),
/// the event gives the window the sentence for it.
fn show_recovering(app: &tauri::AppHandle, state: &crate::commands::AppState) {
    crate::commands::vpn::set_vpn_status(app, state, VpnStatus::Recovering, None);
    app.emit(
        "internet-status",
        crate::commands::vpn::InternetStatusPayload {
            online: false,
            action: Some(crate::commands::vpn::InternetStatusAction::Disconnect),
            reason: Some(crate::commands::vpn::InternetStatusReason::InternetLost),
        },
    )
    .ok();
}

/// Has nobody ended the session, or begun another one, since `generation`?
fn session_is_ours(app: &tauri::AppHandle, generation: u64) -> bool {
    app.try_state::<crate::commands::AppState>()
        .is_some_and(|state| {
            let leaving = *state
                .disconnecting
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            !leaving
                && !state.user_disconnect_requested.load(Ordering::SeqCst)
                && crate::lifecycle::is_current_generation(
                    generation,
                    state.connection_generation.load(Ordering::SeqCst),
                )
        })
}

/// Did the newest core say after `since` that it is connected again?
fn core_connected_since(app: &tauri::AppHandle, since: Instant) -> bool {
    app.try_state::<crate::commands::AppState>()
        .is_some_and(|state| {
            let ctx = state.session_context.lock();
            let ctx = ctx.unwrap_or_else(|e| e.into_inner());
            crate::session_override::core_connected_after(&ctx, since)
        })
}

/// Does the session have a core? The reader of a core that has ended empties the slot first.
fn holds_core(app: &tauri::AppHandle) -> bool {
    app.try_state::<crate::commands::AppState>()
        .is_some_and(|state| {
            let core = state.sidecar_child.lock();
            core.unwrap_or_else(|e| e.into_inner()).is_some()
        })
}

/// A core that ends while a recovery still owns the session leaves everything to that recovery, and
/// a recovery that has just succeeded does not look again: «Подключено» would stay without a core,
/// and without its Kill Switch. So whoever lets go of the session after a success looks once more.
fn recover_unseen_core_end(app: &tauri::AppHandle, generation: u64) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    let planned = crate::session_override::in_planned_restart(
        &state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        Instant::now(),
    );
    if !core_ended_unseen(
        holds_core(app),
        status,
        *state
            .disconnecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            || state.user_disconnect_requested.load(Ordering::SeqCst)
            || planned,
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    ) {
        return;
    }
    let Some(config_path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return;
    };
    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    log_app(
        "WARN",
        "[reconnect] the core has ended while its session was being handed back — starting supervisor",
    );
    let queue = failover_queue_for_drop(app, TUNNEL_LOST_REASON, &config_path);
    open_drop_draft(app, crate::drop_journal::DropCause::CoreExited);
    start_reconnect_supervisor(
        app.clone(),
        queue,
        log_level,
        generation,
        crate::lifecycle::WalkKind::LocalProcessDeath,
    );
}

/// «Подключено» of this very session without a core, and nobody who took the core away.
fn core_ended_unseen(
    has_core: bool,
    status: VpnStatus,
    taken_away: bool,
    generation: u64,
    live_generation: u64,
) -> bool {
    !has_core
        && status == VpnStatus::Connected
        && !taken_away
        && crate::lifecycle::is_current_generation(generation, live_generation)
}

/// How a pause ended.
#[derive(Debug, PartialEq, Eq)]
enum PauseEnd {
    /// The whole pause has passed.
    Over,
    /// There is no reason to wait any longer, and this is why.
    Cut(&'static str),
    /// The lost core carries traffic again, so there is nothing to start.
    CoreIsBack,
}

/// The pause before one more core is started for a server whose tunnel breaks every time.
///
/// The lost core stays alive meanwhile: its Kill Switch keeps the traffic in, and it goes on trying
/// by itself, more and more rarely. When it is connected again and `passes` finds that traffic goes
/// through, a new core would only be one more interruption. It is asked about each return of the
/// core once: when that has held for `core_back_hold`, or at the end of the pause. `over` says why
/// there is no reason to wait any longer, `core_back` since when the core has been connected.
async fn wait_before_reconnect<Answer: std::future::Future<Output = bool>>(
    pause: Duration,
    over: impl Fn() -> Option<&'static str>,
    core_back: impl Fn() -> Option<Instant>,
    passes: impl Fn() -> Answer,
) -> PauseEnd {
    let started = Instant::now();
    let hold = core_back_hold(pause);
    let mut asked = None;
    loop {
        if let Some(why) = over() {
            return PauseEnd::Cut(why);
        }
        let last = started.elapsed() >= pause;
        let since =
            core_back().filter(|since| asked != Some(*since) && (last || since.elapsed() >= hold));
        if since.is_some() {
            asked = since;
            // The question takes a while: the user may have disconnected, the core may be gone.
            if passes().await && over().is_none() && core_back() == since {
                return PauseEnd::CoreIsBack;
            }
        }
        if last {
            return PauseEnd::Over;
        }
        tokio::time::sleep(PAUSE_POLL_INTERVAL).await;
    }
}

/// How often a pause looks whether it is still needed.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// So long a core that is connected again has to hold before a pause ends for it. The core looks
/// after a silent session of its own every 7 s, so a session that died at once is out by then. The
/// longer the pause, the more often the tunnel broke and the longer it has to hold.
fn core_back_hold(pause: Duration) -> Duration {
    (pause / 3).max(Duration::from_secs(10))
}

/// One reconnect attempt: release the held WinTUN adapter (kill the prior child +
/// sweep the stale saved-PID sidecar — Pitfall 3), respawn the job-armed sidecar,
/// and wait up to `RECONNECT_ATTEMPT_WINDOW` for the single `vpn_status` owner to
/// read `Connected`. Returns true on a connect within the window.
///
/// Lives here (not in the testable core) because it touches the real sidecar; the
/// `run_reconnect_loop` core is exercised without it via injected closures.
///
/// `protocol` is the walk step's protocol, forwarded to the spawn. `limit` is the walk step's
/// first-answer limit (FAIL-07, D-05): `Some` only for an automatic-walk step, `None` for the
/// single-server reconnect loop (D-06). With a limit, a candidate whose core logged the
/// endpoint-contact start but gave no first answer within it is abandoned. The clock is the
/// core's own start line (E-08), so the previous core's cleanup, routing prep, process start and
/// adapter creation are never on it, and a restarted core (new pid) starts a new clock. A candidate
/// that answered is never cut by it (E-09): the traffic-readiness cap and the
/// `RECONNECT_ATTEMPT_WINDOW` backstop govern it. A core that never logs the start line is not
/// judged either, so the backstop stays the only limit and a core change cannot add a failure mode.
async fn respawn_and_wait(
    app: &tauri::AppHandle,
    config_path: &str,
    log_level: &str,
    status_arc: &Arc<Mutex<VpnStatus>>,
    captured_generation: u64,
    protocol: crate::lifecycle::StepProtocol,
    limit: Option<Duration>,
) -> bool {
    // D-15: every attempt starts with no recorded failure, so the walk never reads the one of an
    // earlier attempt as the reason of this one.
    record_attempt_failure(app, None);
    // FAB-R1 (review of Phase 14): thread the supervisor's captured
    // generation into `respawn_sidecar` so it can re-check ownership right before
    // storing the fresh child — a config switch's `vpn_connect(B)` that bumped the
    // generation mid-respawn makes this A-retry stale and it must not store a second
    // live sidecar.
    //
    // G-03.1-7: `Some(Reconnecting)` keeps the supervisor's status write byte-identical — its
    // respawn is a RE-establish and must read «Переподключение». (The adapter retry of a first
    // connect passes `None` so it keeps «Подключение...».)
    crate::commands::vpn::respawn_sidecar(
        app,
        config_path,
        log_level,
        captured_generation,
        Some(VpnStatus::Reconnecting),
        protocol,
        crate::commands::vpn::BeforeStart::Nothing,
    )
    .await;

    // 3.8 F-2 (review): the respawned child's `Connected` edge is now gated on real
    // traffic-readiness (up to ~45s on http3 — the 3.8 delay-green). The old flat 15s poll counted
    // every still-warming respawn as a FAILED attempt, and the NEXT attempt killed the warming
    // child — so auto-reconnect became STRUCTURALLY unable to succeed on a slow-warmup protocol.
    // Poll instead until the FIRST of:
    //   - status == Connected                     → attempt succeeded,
    //   - status terminal (Error / Disconnected)  → attempt failed (fatal marker / user cancel),
    //   - the respawned child DIED (dead PID / slot cleared by a newer session) → fail now,
    //   - the per-attempt CEILING (RECONNECT_ATTEMPT_WINDOW, now 55s) → wedged-but-alive backstop.
    // A child that is still ALIVE and still `Reconnecting` past the old 15s is IN-PROGRESS
    // (warming), NOT failed — keep waiting. The supervisor holds `reconnect_in_progress`, so the
    // Terminated arm DEFERS and a dead respawn stays `Reconnecting` on the wire — status alone
    // can't reveal the death, so we probe the PID directly (still poison-recover on the locks).
    let deadline = Instant::now() + crate::lifecycle::RECONNECT_ATTEMPT_WINDOW;
    loop {
        let status = *status_arc.lock().unwrap_or_else(|e| e.into_inner());
        // Green says what was true a moment ago. A core that has ended since is the failed attempt
        // it always was, and is counted as such below.
        if status == VpnStatus::Connected && holds_core(app) {
            return true;
        }
        if matches!(status, VpnStatus::Error | VpnStatus::Disconnected) {
            // CA-4: name the branch so a post-mortem can tell a fatal marker / user-cancel
            // supersede from a child that never reached Connected. PID-only elsewhere; here
            // there is no child PID — the terminal status IS the signal (D-29: no secret).
            log_app(
                "WARN",
                "[reconnect] respawn attempt ended: terminal status (fatal marker or user disconnect superseded)",
            );
            record_attempt_failure(app, Some(crate::session_override::ATTEMPT_TERMINAL_STATUS));
            return false; // fatal marker landed, or a user disconnect superseded the attempt
        }
        // The gate of this very core has waited long enough (`pass_over_silent_server`).
        if last_attempt_failure_of(app) == Some(crate::session_override::ATTEMPT_NO_TRAFFIC) {
            log_app(
                "WARN",
                "[failover] nothing came back through this server — moving on",
            );
            return false;
        }
        // Is the respawned child still alive? Read its PID from the shared slot and probe it.
        let child_pid = match app.try_state::<crate::commands::AppState>() {
            Some(state) => state
                .sidecar_child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|c| c.child.pid()),
            None => None,
        };
        match child_pid {
            // Alive → still warming (3.8 delay-green) → keep waiting, unless this is a walk step
            // whose core has been in contact with the endpoint for the whole limit and has not
            // answered (FAIL-07). The next respawn kills the abandoned core; on the last candidate
            // the terminal arm's teardown does.
            Some(pid) if crate::sidecar::process_is_alive(pid) => {
                if let Some(limit) = limit {
                    let (since_start, answered) = match app.try_state::<crate::commands::AppState>()
                    {
                        Some(state) => {
                            let ctx = state
                                .session_context
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            crate::session_override::contact_elapsed(
                                &ctx.contact,
                                pid,
                                Instant::now(),
                            )
                        }
                        None => (None, false),
                    };
                    if crate::lifecycle::first_answer_verdict(since_start, answered, limit)
                        == crate::lifecycle::FirstAnswer::Expired
                    {
                        log_app(
                            "WARN",
                            &format!(
                                "[failover] candidate gave no first answer within {} s — moving on (FAIL-07)",
                                limit.as_secs()
                            ),
                        );
                        record_attempt_failure(
                            app,
                            Some(crate::session_override::ATTEMPT_NO_ANSWER),
                        );
                        return false;
                    }
                }
            }
            // Spawned then DIED (connection refused / server rebooting). R2-5 (re-review):
            // fail the attempt, but SPACE it. A fast connection-refused exit would otherwise let the
            // 10-attempt budget burn in seconds (fast-fail skips the inter-attempt sleep) and give up
            // BEFORE a rebooting server returns — regressing the UAT'd reboot-recovery guarantee.
            // Sleeping the interval here pushes the attempt's elapsed past FAST_FAIL_GRACE so the
            // retries stay spaced (~10 attempts over a reboot-sized window). A spawn-FAILURE (no
            // child stored — a local problem, not a transient server drop) stays fast: nothing to
            // wait out.
            Some(pid) => {
                // CA-4: the child SPAWNED then DIED (connection refused / server rebooting) —
                // «child dies (server down)». PID only (A2-approved — D-29: no secret).
                log_app(
                    "WARN",
                    &format!("[reconnect] respawn attempt failed: child pid {pid} died (server down / connection refused)"),
                );
                // FAIL-07: a walk step has a limit and moves on at once; only the reconnect loop
                // (no limit) keeps the spacing above (R2-5).
                record_attempt_failure(app, Some(crate::session_override::ATTEMPT_CORE_EXITED));
                if limit.is_none() {
                    tokio::time::sleep(crate::lifecycle::RECONNECT_INTERVAL).await;
                }
                return false;
            }
            None => {
                // CA-4: no child was stored (spawn FAILURE — a local problem, not a transient
                // server drop) OR the slot was cleared by a newer session (disjoint death).
                log_app(
                    "WARN",
                    "[reconnect] respawn attempt failed: no child stored (spawn failure or slot cleared by a newer session)",
                );
                record_attempt_failure(app, Some(crate::session_override::ATTEMPT_SPAWN_FAILED));
                return false;
            }
        }
        if Instant::now() >= deadline {
            // CA-4: the child is still ALIVE but never reached Connected within the
            // per-attempt ceiling — «child alive but never Connected». No secret (D-29).
            log_app(
                "WARN",
                "[reconnect] respawn attempt failed: wedged-but-alive backstop (child alive but never Connected within the window)",
            );
            record_attempt_failure(app, Some(crate::session_override::ATTEMPT_NO_TRAFFIC));
            return false; // wedged-but-alive backstop
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// DIAG-02: the only text written about the adapter. The values are compared in memory and never
/// logged (T-37.2-31).
pub(crate) const ADAPTER_CHANGED_LINE: &str = "[connectivity] physical adapter changed";

/// The address and gateway of the last physical adapter that was found, as text, for the change check.
static LAST_ADAPTER: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Did the physical adapter's address or gateway change since the last one that was found?
pub(crate) fn adapter_changed(prev: Option<&(String, String)>, now: &(String, String)) -> bool {
    prev != Some(now)
}

/// The line of the monitor's skipped first cycle: after a declaration the VPN did not connect for
/// the first time, it reconnected (FINDINGS «Misleading lines», item 5).
pub(crate) fn skip_cycle_line(after_declaration: bool) -> &'static str {
    if after_declaration {
        "[connectivity] VPN reconnected — skipping first check cycle"
    } else {
        "[connectivity] VPN just connected — skipping first check cycle"
    }
}

/// What the failover walk's first line says about the origin, from what the walk really does.
///
/// `origin_first` is true when the walk's first step really runs the origin (its attempt budget is
/// above zero): a server drop on an HTTP/3 origin gets one HTTP/2 attempt there, so the line must
/// not call the origin skipped (FINDINGS «Misleading lines», item 5). The other causes keep their
/// fixed texts: they always run the origin.
pub(crate) fn origin_note(kind: crate::lifecycle::WalkKind, origin_first: bool) -> &'static str {
    match kind {
        crate::lifecycle::WalkKind::ServerDrop if origin_first => {
            "the origin is tried first (one attempt on HTTP/2, it just went silent)"
        }
        crate::lifecycle::WalkKind::ServerDrop => "the origin is skipped (it just went silent)",
        crate::lifecycle::WalkKind::SessionLoss => {
            "the origin is tried first, once (it accepts a connection when asked directly)"
        }
        crate::lifecycle::WalkKind::RepeatedLoss => {
            "the origin is tried last, once (its tunnel broke every time soon after it connected)"
        }
        crate::lifecycle::WalkKind::LocalProcessDeath => {
            "the origin is retried in full FIRST (local process death)"
        }
        crate::lifecycle::WalkKind::Retry => "the origin is tried FIRST, once (user retry)",
    }
}

/// Physical adapter info: IP address + gateway IP.
struct AdapterInfo {
    ip: IpAddr,
    gateway: IpAddr,
}

/// Does this PC have a way out at all? `find_physical_adapter` leaves out whatever calls itself
/// virtual or has no gateway. A PC whose network runs through a Hyper-V switch or a dial-up
/// connection then seemed to have no network, and a server that died was taken for a lost internet:
/// no other server was tried.
fn uplink_present() -> bool {
    physical_network().is_some()
}

/// Is there any sense in starting a core now? The core looks for a way out itself, once, at its
/// start, and ends where it finds none: this is its own question. `uplink_present` is no answer to
/// it: that one also takes a dial-up or VPN connection of Windows, which the core never does. The
/// adapter of another VPN program, which the core would take, is no way out alone.
pub(crate) fn core_finds_a_way_out() -> bool {
    !crate::net_egress::WaysOut::now().none()
}

/// The IPv4 addresses of a way out that `find_physical_adapter` leaves out.
fn other_uplink() -> Option<Vec<IpAddr>> {
    // `ipconfig` has no name for mobile broadband (the types 243 and 244), the raw rows have.
    let modems: Vec<String> = crate::net_egress::enumerate_adapters()
        .into_iter()
        .filter(|row| matches!(row.if_type, 243 | 244))
        .map(|row| row.guid)
        .collect();
    ipconfig::get_adapters().ok()?.iter().find_map(|a| {
        let own: Vec<IpAddr> = a
            .ip_addresses()
            .iter()
            .copied()
            .filter(IpAddr::is_ipv4)
            .collect();
        is_other_uplink(
            a.oper_status() == ipconfig::OperStatus::IfOperStatusUp,
            a.if_type() == ipconfig::IfType::Ppp
                || modems.iter().any(|guid| guid == a.adapter_name()),
            a.description(),
            !own.is_empty(),
            a.gateways().iter().any(|gw| gw.is_ipv4()),
        )
        .then_some(own)
    })
}

/// A Hyper-V switch with an IPv4 gateway (the switches of virtual machines have none), or a direct
/// line with an IPv4 address: a dial-up connection (PPPoE) or a modem. It may have no gateway.
fn is_other_uplink(
    up: bool,
    direct: bool,
    description: &str,
    address: bool,
    gateway: bool,
) -> bool {
    let switch = description.to_lowercase().contains("hyper-v");
    up && address && (direct || (switch && gateway))
}

/// The routers of a network without IPv4. Not the addresses of the PC: Windows makes new ones every
/// day, and these would look like another network.
fn ipv6_only_uplink() -> Option<Vec<IpAddr>> {
    ipconfig::get_adapters().ok()?.iter().find_map(|a| {
        let routers: Vec<IpAddr> = a
            .gateways()
            .iter()
            .copied()
            .filter(IpAddr::is_ipv6)
            .collect();
        let real = matches!(
            a.if_type(),
            ipconfig::IfType::EthernetCsmacd | ipconfig::IfType::Ieee80211
        ) && !named_virtual(a.description());
        let up = a.oper_status() == ipconfig::OperStatus::IfOperStatusUp;
        (up && real && !routers.is_empty()).then_some(routers)
    })
}

/// The adapters of VPN programs and virtual machines, told by their names.
fn named_virtual(description: &str) -> bool {
    let name = description.to_lowercase();
    ["wintun", "vpn", "virtual", "tap-"]
        .iter()
        .any(|word| name.contains(word))
}

/// The address of the PC and of its router: other ones mean another network.
pub(crate) fn physical_network() -> Option<Vec<IpAddr>> {
    find_physical_adapter()
        .map(|adapter| vec![adapter.ip, adapter.gateway])
        .or_else(other_uplink)
        .or_else(ipv6_only_uplink)
}

/// Find the primary physical network adapter (not VPN, not loopback).
/// Returns adapter IP + gateway IP. The gateway is on the local subnet
/// and is always reachable without going through VPN routing.
fn find_physical_adapter() -> Option<AdapterInfo> {
    let adapters = ipconfig::get_adapters().ok()?;

    let adapter = adapters
        .iter()
        .filter(|a| a.oper_status() == ipconfig::OperStatus::IfOperStatusUp)
        .filter(|a| !a.gateways().is_empty())
        .filter(|a| {
            let if_type = a.if_type();
            if_type == ipconfig::IfType::EthernetCsmacd || if_type == ipconfig::IfType::Ieee80211
        })
        .filter(|a| !named_virtual(a.description()))
        .find(|a| {
            // Must have at least one IPv4 address and one IPv4 gateway
            a.ip_addresses().iter().any(|ip| ip.is_ipv4())
                && a.gateways().iter().any(|gw| gw.is_ipv4())
        })?;

    let ip = adapter
        .ip_addresses()
        .iter()
        .copied()
        .find(|ip| ip.is_ipv4())?;
    let gateway = adapter.gateways().iter().copied().find(|gw| gw.is_ipv4())?;

    // DIAG-02: the old line carried both values fully masked, on every call. The pair is compared
    // in memory instead and a fixed line is written only when it changed (T-37.2-31).
    let now = (ip.to_string(), gateway.to_string());
    {
        let mut last = LAST_ADAPTER.lock().unwrap_or_else(|e| e.into_inner());
        if adapter_changed(last.as_ref(), &now) {
            log_app("INFO", ADAPTER_CHANGED_LINE);
            *last = Some(now);
        }
    }
    Some(AdapterInfo { ip, gateway })
}

/// Active TUNNEL-path liveness probe (02-07, UAT Gap #1).
///
/// Issues a short HTTP 204 request via DEFAULT routing with NO socket bind to the
/// physical adapter. While VPN is up, default routing carries this request THROUGH
/// the tunnel — so its success proves the tunnel/server path is alive, and its
/// failure means the server is silent EVEN IF the local gateway is still reachable.
/// This is the key difference from the old gateway probe, which stayed "online"
/// when only the server died (root cause of the slow server-silent detection).
///
/// Each endpoint is given a tight `TUNNEL_PROBE_TIMEOUT_SECS` budget. A single
/// failed probe does NOT declare offline — the caller requires `MAX_FAILURES`
/// consecutive misses, so one transient timeout under heavy load is tolerated
/// (T-07-01: never false-kill a busy-but-healthy tunnel).
/// Pure LIVENESS classifier for a traffic probe HTTP response, factored out so the
/// strict 2xx/204 "traffic reached a live upstream" rule is a single testable decision.
/// Used by the ongoing liveness probe `check_tunnel_alive` (and `check_adapter_online`).
///
/// NOTE (16-11): the READINESS gate (`probe_traffic_once`) no longer routes through this
/// classifier — readiness uses the more-lenient `probe_reachable` (ANY completed round-trip
/// = ready). Liveness stays STRICT on purpose: a middlebox block page can return 200/404,
/// which must NOT read as a live upstream mid-session.
///
/// A 204 (the classic captive-portal / generate_204 answer) is explicitly accepted
/// alongside any 2xx — everything else (3xx redirect, 4xx, 5xx) means we did NOT
/// reach a healthy upstream through the path. Exhaustively tested (2xx/204 → true,
/// 3xx/4xx/5xx → false) so the liveness rule can never silently widen.
fn traffic_status_ok(status: u16) -> bool {
    status == 204 || (200..300).contains(&status)
}

/// Yandex DoH host — its TLS cert is issued for this HOSTNAME (not the IP), so it must be
/// reached by name with a resolve-override pin, never as a bare IP literal (that would
/// fail TLS SAN validation). Single source of truth shared by the endpoint list, the
/// `.resolve_to_addrs` pin, and the DNS-free test.
pub(crate) const YANDEX_DOH_HOST: &str = "common.dot.dns.yandex.net";

/// The two Yandex Common-DNS anycast IPs the DoH host is pinned to. Pinning here means the
/// probe performs NO system DNS lookup for the Yandex endpoint (DNS-free) while still
/// presenting the correct SNI so the hostname cert validates.
pub(crate) const YANDEX_DOH_ADDRS: [&str; 2] = ["77.88.8.8:443", "77.88.8.1:443"];

/// DET-04 / D-23: one DNS-independent probe endpoint — a HOST NAME pinned to fixed public
/// addresses with `reqwest::ClientBuilder::resolve_to_addrs`, so no system DNS lookup happens and the
/// certificate is still verified in full for the host name.
///
/// Research Q2: with routing overrides on, the core's early-ack SNI scan sends a TLS connection to
/// an IP literal (no SNI) back to its fake upstream, so the former `https://1.1.1.1/` family never
/// answered in 24 h on either server. A named, pinned host sends a real SNI and passes.
pub(crate) struct DnsFreeProbe {
    /// Fixed id written to the log instead of the URL (L-20: `sanitize` masks every IPv4 and the
    /// report labels hosts, so a URL would hide which endpoint failed).
    pub id: &'static str,
    pub host: &'static str,
    /// Socket addresses (port 443) the host is pinned to.
    pub addrs: &'static [&'static str],
    pub path: &'static str,
}

/// RFC 8484 GET request path for the Yandex DoH endpoint: wire query id 0, `example.com` A IN,
/// base64url without padding. D-23: a bare `GET /` gets an empty reply from this endpoint, so the
/// probe asks it a real DNS question.
pub(crate) const YANDEX_DOH_QUERY_PATH: &str =
    "/dns-query?dns=AAABAAABAAAAAAAAB2V4YW1wbGUDY29tAAABAAE";

/// The DNS-independent endpoints: the readiness gate, the strict liveness probe and the log facts
/// all read this one table, so they cannot drift apart. Any completed exchange passes
/// (`pinned_probe_passes`).
pub(crate) const DNS_FREE_PROBES: [DnsFreeProbe; 3] = [
    DnsFreeProbe {
        id: "dnsfree-1",
        host: YANDEX_DOH_HOST,
        addrs: &YANDEX_DOH_ADDRS,
        path: YANDEX_DOH_QUERY_PATH,
    },
    DnsFreeProbe {
        id: "dnsfree-2",
        host: "dns.quad9.net",
        addrs: &["9.9.9.9:443", "149.112.112.112:443"],
        path: "/",
    },
    DnsFreeProbe {
        id: "dnsfree-3",
        host: "dns.adguard-dns.com",
        addrs: &["94.140.14.14:443", "94.140.15.15:443"],
        path: "/",
    },
];

/// The ordinary host-name probes of the strict liveness check (system DNS; 2xx/204 only). Fixed
/// ids for the log, like the pinned table.
pub(crate) const HOST_PROBES: [(&str, &str); 3] = [
    ("host-1", "https://clients3.google.com/generate_204"),
    ("host-2", "https://cp.cloudflare.com"),
    ("host-3", "http://www.msftconnecttest.com/connecttest.txt"),
];

/// Every host the probes ask, with its port, for the rules that can send it past the VPN.
pub(crate) fn probe_hosts() -> Vec<(&'static str, u16)> {
    let pinned = DNS_FREE_PROBES.iter().map(|p| (p.host, 443));
    let hosts = HOST_PROBES.iter().filter_map(|&(_, url)| host_of(url));
    pinned.chain(hosts).collect()
}

fn host_of(url: &'static str) -> Option<(&'static str, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let port = if scheme == "https" { 443 } else { 80 };
    Some((rest.split('/').next()?, port))
}

/// Why one endpoint of a probe cycle failed. Only fixed words reach the log (D-29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeFail {
    Timeout,
    Connect,
    /// The connection was broken off by force: by the server, by the way or by a program on this PC.
    Reset,
    /// It was closed quietly before the answer.
    Closed,
    Dns,
    Tls,
    Redirect,
    Status(u16),
    Body,
    Other,
}

impl ProbeFail {
    /// Fixed ASCII words only, or `status-<digits>`: nothing from the error text (D-29).
    pub(crate) fn as_text(&self) -> String {
        match self {
            Self::Timeout => "timeout".to_string(),
            Self::Connect => "connect".to_string(),
            Self::Reset => "reset".to_string(),
            Self::Closed => "closed".to_string(),
            Self::Dns => "dns".to_string(),
            Self::Tls => "tls".to_string(),
            Self::Redirect => "redirect".to_string(),
            Self::Status(code) => format!("status-{code}"),
            Self::Body => "body".to_string(),
            Self::Other => "other".to_string(),
        }
    }
}

/// The yes/no facts of a `reqwest::Error`, kept apart from it so the class choice is a pure function.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ErrorFlags {
    pub timeout: bool,
    pub connect: bool,
    pub redirect: bool,
    /// `is_body() || is_decode()`.
    pub body: bool,
    /// An error of the socket among the causes says so.
    pub reset: bool,
    pub closed: bool,
}

/// Pure choice of the one reason class of a failed request. `chain_text` is the lower-cased text of
/// the error and its sources, read in memory only.
pub(crate) fn probe_fail_class(flags: ErrorFlags, chain_text: &str) -> ProbeFail {
    let text = chain_text.to_lowercase();
    if flags.timeout {
        ProbeFail::Timeout
    } else if flags.redirect {
        ProbeFail::Redirect
    } else if flags.body {
        ProbeFail::Body
    } else if flags.connect && text.contains("dns error") {
        ProbeFail::Dns
    } else if flags.reset {
        ProbeFail::Reset
    } else if flags.closed || text.contains("connection closed") {
        ProbeFail::Closed
    } else if text.contains("certificate") || text.contains("handshake") {
        ProbeFail::Tls
    } else if flags.connect {
        ProbeFail::Connect
    } else {
        ProbeFail::Other
    }
}

/// The HTTP client packs what the socket said into another error, whose own kind is `Other`.
fn innermost(mut e: &std::io::Error) -> &std::io::Error {
    while let Some(inner) = e.get_ref().and_then(|inner| inner.downcast_ref()) {
        e = inner;
    }
    e
}

/// The reason class of a failed probe request. The error chain is walked in memory and never
/// logged: it quotes the URL, the host and the address (D-29).
fn classify_probe_error(e: &reqwest::Error) -> ProbeFail {
    use std::io::ErrorKind;
    let mut text = String::new();
    let (mut reset, mut closed) = (false, false);
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cause {
        text.push_str(&c.to_string().to_lowercase());
        text.push(' ');
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            let kind = innermost(io).kind();
            reset |= matches!(
                kind,
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            );
            closed |= kind == ErrorKind::UnexpectedEof;
        }
        cause = c.source();
    }
    probe_fail_class(
        ErrorFlags {
            timeout: e.is_timeout(),
            connect: e.is_connect(),
            redirect: e.is_redirect(),
            body: e.is_body() || e.is_decode(),
            reset,
            closed,
        },
        &text,
    )
}

/// Pure verdict of a completed response: a pinned probe passes on any status, a host probe keeps
/// the strict 2xx/204 rule and then names the status.
fn judge_response(rule: ProbeRule, status: u16) -> (bool, Option<ProbeFail>) {
    match rule {
        ProbeRule::AnyExchange => (pinned_probe_passes(true), None),
        // 16-08: the 2xx/204 rule is single-sourced in `traffic_status_ok`.
        ProbeRule::Strict => {
            let ok = traffic_status_ok(status);
            (ok, (!ok).then_some(ProbeFail::Status(status)))
        }
    }
}

/// L-20: the one INFO line of a failed probe cycle. Fixed ids instead of URLs, because `sanitize`
/// masks every IPv4 and the report labels hosts, so neither would show which endpoint failed.
/// A passed endpoint reads `ok`. Ids are in table order, then `host-1..3`.
pub(crate) fn probe_fact_line(report: &ProbeReport) -> String {
    let facts: Vec<String> = report
        .results
        .iter()
        .map(|r| {
            let value = if r.passed {
                "ok".to_string()
            } else {
                r.fail.unwrap_or(ProbeFail::Other).as_text()
            };
            format!("{}={}", r.id, value)
        })
        .collect();
    format!("[connectivity] probe failed: {}", facts.join(" "))
}

/// DIAG-02: how often the routine probe results are summed into one app.log line.
pub(crate) const PROBE_SUMMARY_INTERVAL: Duration = Duration::from_secs(600);

/// DIAG-02: the passed and failed probe cycles of the current summary window, per endpoint id.
pub(crate) struct ProbeStats {
    ok_cycles: u32,
    /// Those of them in which every answer came past the VPN: they say nothing about the tunnel.
    direct_cycles: u32,
    failed_cycles: u32,
    /// In order of first sight.
    per_id: Vec<EndpointStats>,
    link_events: u32,
    /// How often the adapters or the network were really other ones.
    link_changes: u32,
    since: Instant,
}

/// What became of one endpoint in the summary window.
pub(crate) struct EndpointStats {
    id: &'static str,
    passed: u32,
    /// Cycles it took part in.
    total: u32,
    /// Why it failed and how often, in order of first sight.
    fails: Vec<(ProbeFail, u32)>,
}

impl EndpointStats {
    /// `dnsfree-1 ok 125/134 (reset 8, timeout 1)`: fixed words and numbers only (D-29).
    fn text(&self) -> String {
        let mut text = format!("{} ok {}/{}", self.id, self.passed, self.total);
        if !self.fails.is_empty() {
            let mut fails: Vec<_> = self.fails.iter().collect();
            fails.sort_by_key(|(_, times)| std::cmp::Reverse(*times));
            let fails: Vec<String> = fails
                .iter()
                .map(|(why, times)| format!("{} {times}", why.as_text()))
                .collect();
            text.push_str(&format!(" ({})", fails.join(", ")));
        }
        text
    }
}

impl ProbeStats {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            ok_cycles: 0,
            direct_cycles: 0,
            failed_cycles: 0,
            per_id: Vec::new(),
            link_events: 0,
            link_changes: 0,
            since: now,
        }
    }

    /// One probe cycle: it counts as ok when any endpoint passed (the monitor's own rule), and every
    /// endpoint of the report counts towards its own `passed/total`.
    pub(crate) fn record(&mut self, report: &ProbeReport) {
        if report.alive() {
            self.ok_cycles = self.ok_cycles.saturating_add(1);
            if report.results.iter().all(|r| r.direct || !r.passed) {
                self.direct_cycles = self.direct_cycles.saturating_add(1);
            }
        } else {
            self.failed_cycles = self.failed_cycles.saturating_add(1);
        }
        for result in &report.results {
            let slot = match self.per_id.iter().position(|e| e.id == result.id) {
                Some(index) => index,
                None => {
                    self.per_id.push(EndpointStats {
                        id: result.id,
                        passed: 0,
                        total: 0,
                        fails: Vec::new(),
                    });
                    self.per_id.len() - 1
                }
            };
            let entry = &mut self.per_id[slot];
            entry.total = entry.total.saturating_add(1);
            if result.passed {
                entry.passed = entry.passed.saturating_add(1);
                continue;
            }
            let why = result.fail.unwrap_or(ProbeFail::Other);
            match entry.fails.iter_mut().find(|(known, _)| *known == why) {
                Some((_, times)) => *times = times.saturating_add(1),
                None => entry.fails.push((why, 1)),
            }
        }
    }

    /// A link-state wake of the monitor, honored or coalesced.
    pub(crate) fn note_link_event(&mut self) {
        self.link_events = self.link_events.saturating_add(1);
    }

    /// The adapters or the network are not the ones of before.
    pub(crate) fn note_link_change(&mut self) {
        self.link_changes = self.link_changes.saturating_add(1);
    }

    pub(crate) fn due_summary(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= PROBE_SUMMARY_INTERVAL
    }

    /// The summary line of the window that ends at `now`; the counts start again from zero.
    pub(crate) fn take_summary(&mut self, now: Instant) -> String {
        // Whole minutes, rounded: a full window reads "10 min", a partial flush its real length.
        let secs = now.saturating_duration_since(self.since).as_secs();
        let minutes = ((secs + 30) / 60).max(1);
        let mut line = probe_summary_line(
            minutes,
            self.ok_cycles,
            self.direct_cycles,
            self.failed_cycles,
            &self.per_id,
            self.link_events,
        );
        line.push_str(&link_event_details(
            self.link_changes,
            &crate::link_watch::take_reported(),
        ));
        *self = Self::new(now);
        line
    }

    /// The summary of a window that ended early (the session went down): only when it holds any
    /// cycle, and the window restarts either way.
    pub(crate) fn flush(&mut self, now: Instant) -> Option<String> {
        if self.ok_cycles == 0 && self.failed_cycles == 0 {
            crate::link_watch::take_reported();
            *self = Self::new(now);
            return None;
        }
        Some(self.take_summary(now))
    }
}

/// What the reports of Windows were about: `, real changes 2 (virtual 298, Wi-Fi 3)`. Nothing where
/// there is nothing to say.
fn link_event_details(changes: u32, reported: &str) -> String {
    let mut text = String::new();
    if changes > 0 {
        text.push_str(&format!(", real changes {changes}"));
    }
    if !reported.is_empty() {
        text.push_str(&format!(" ({reported})"));
    }
    text
}

/// DIAG-02: the one line that replaces the routine probe lines of a window. Endpoint ids and counts
/// only (L-20): `sanitize` would mask addresses and the report labels hosts.
pub(crate) fn probe_summary_line(
    minutes: u64,
    ok_cycles: u32,
    direct_cycles: u32,
    failed_cycles: u32,
    per_id: &[EndpointStats],
    link_events: u32,
) -> String {
    let mut line = format!(
        "[connectivity] probes in the last {minutes} min: {ok_cycles} cycles ok, {failed_cycles} failed"
    );
    if direct_cycles > 0 {
        line.push_str(&format!(", {direct_cycles} ok past the VPN only"));
    }
    if !per_id.is_empty() {
        let ids: Vec<String> = per_id.iter().map(EndpointStats::text).collect();
        line.push_str("; ");
        line.push_str(&ids.join(", "));
    }
    line.push_str(&format!("; link events {link_events}"));
    line
}

/// DIAG-02: the line that ends a run of failed probes, written on the first pass after it.
pub(crate) fn run_end_line(run: Duration, counted: u32, ignored: u32) -> String {
    format!(
        "[connectivity] probes pass again after {} s of failures: counted {counted}, ignored {ignored}",
        run.as_secs()
    )
}

/// D-05: the shortest run of failed probes that is worth a near-drop entry. Shorter runs are the
/// ordinary noise of a busy or lossy line.
pub(crate) const NEAR_DROP_MIN_RUN: Duration = Duration::from_secs(20);

/// D-17 / DD-10: runs separated by passes shorter than this merge into one episode, so one bad hour
/// on a flaky line leaves a few entries and never pushes real drops out of the list.
pub(crate) const NEAR_DROP_MERGE_GAP: Duration = Duration::from_secs(60);

/// D-17: the failed-probe runs of a working session that the app did not act on, merged into one
/// episode. Lives in the monitor, never in the session's drop-draft slot (DD-07): a near-drop must
/// not swallow or alter a real drop.
#[derive(Debug, Default)]
pub(crate) struct NearDropEpisode {
    /// The first failed probe of the first run of the open episode.
    start: Option<Instant>,
    /// The probe that passed and ended the newest run of the open episode.
    last_end: Option<Instant>,
    /// An episode a later, unmergeable run pushed out before a pass tick could close it.
    ready: Option<(Instant, Instant)>,
}

impl NearDropEpisode {
    /// A run of failed probes ended in a pass: keep it when it lasted `NEAR_DROP_MIN_RUN`, merging
    /// it into the open episode when the pass between them was shorter than the merge gap.
    pub(crate) fn on_run_end(&mut self, run_start: Instant, run_end: Instant) {
        if run_end.saturating_duration_since(run_start) < NEAR_DROP_MIN_RUN {
            return;
        }
        match (self.start, self.last_end) {
            (Some(_), Some(last))
                if run_start.saturating_duration_since(last) < NEAR_DROP_MERGE_GAP =>
            {
                self.last_end = Some(run_end.max(last));
            }
            (Some(start), Some(last)) => {
                // The pass between the runs outlasted the gap but no tick closed the first
                // episode yet: hand it out on the next tick instead of losing it.
                self.ready = Some((start, last));
                self.start = Some(run_start);
                self.last_end = Some(run_end);
            }
            _ => {
                self.start = Some(run_start);
                self.last_end = Some(run_end);
            }
        }
    }

    /// A probe passed at `now`: the episode closes once passes have lasted the merge gap. Returns
    /// its first failed probe and the end of its last run, once.
    pub(crate) fn on_pass_tick(&mut self, now: Instant) -> Option<(Instant, Instant)> {
        if let Some(ready) = self.ready.take() {
            return Some(ready);
        }
        let last = self.last_end?;
        if now.saturating_duration_since(last) >= NEAR_DROP_MERGE_GAP {
            return self.take();
        }
        None
    }

    /// The open episode, whatever its age; forgets it.
    pub(crate) fn take(&mut self) -> Option<(Instant, Instant)> {
        let open = self.start.take().zip(self.last_end.take());
        self.ready.take().or(open)
    }

    /// Forgets the episode without writing it (DD-06: a sleep or a VPN-down gap is not a near-drop).
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// D-05: the INFO line of a written near-drop. A fixed phrase and a number only.
pub(crate) fn near_drop_line(gone: Duration) -> String {
    format!(
        "[connectivity] near-drop: probes failed for {} s, the connection was kept (D-05)",
        gone.as_secs()
    )
}

/// DIAG-01 / L-10: how far before a near-drop's first failed probe its kept core excerpt starts.
pub(crate) const NEAR_DROP_EXCERPT_LEAD: Duration = Duration::from_secs(15);

/// D-17 / DD-06 / DD-07: does the run of failed probes that just ended deserve a near-drop? Only
/// a real stall of a working session does: not a Kill Switch warm-up (the first probe had not
/// passed yet), not a planned restart (its entry is the summary), and not a run during which a drop
/// draft opened (that drop already tells the story, with one number).
pub(crate) fn near_drop_due(
    warm_up_done_at_start: bool,
    planned_restart_at_end: bool,
    drops_opened_during_run: u64,
) -> bool {
    warm_up_done_at_start && !planned_restart_at_end && drops_opened_during_run == 0
}

/// DD-07: how many drop drafts the session has stored so far; 0 without app state.
fn drop_opened_seq_now(app: &tauri::AppHandle) -> u64 {
    app.try_state::<crate::commands::AppState>()
        .map_or(0, |state| {
            state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drop_opened_seq
        })
}

/// DET-03: copy the monitor's run anchor (`failed_run_since`) into `SessionContext.probe_run_since`,
/// where the openers that run on other tasks (a core self-recovery, a core exit) read it through
/// `draft_symptom`. Called whenever the anchor changes.
fn mirror_probe_run(app: &tauri::AppHandle, anchor: Option<Instant>) {
    if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .probe_run_since = anchor;
    }
}

/// DD-06 / DD-07: the two facts that end-of-run rules need, read under one session lock: whether a
/// planned restart is in progress at `now`, and the count of stored drop drafts.
fn run_end_facts(app: &tauri::AppHandle, now: Instant) -> (bool, u64) {
    app.try_state::<crate::commands::AppState>()
        .map_or((false, 0), |state| {
            let ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (
                crate::session_override::in_planned_restart(&ctx, now),
                ctx.drop_opened_seq,
            )
        })
}

/// DIAG-01 / L-10: where the kept core excerpt of a near-drop starts, from the local time of its
/// first failed probe.
fn near_drop_excerpt_since(
    run_start: chrono::DateTime<chrono::Local>,
) -> chrono::DateTime<chrono::Local> {
    run_start
        - chrono::Duration::from_std(NEAR_DROP_EXCERPT_LEAD)
            .unwrap_or_else(|_| chrono::Duration::zero())
}

/// The outcome of one endpoint in one probe cycle.
pub(crate) struct EndpointResult {
    pub id: &'static str,
    pub passed: bool,
    pub fail: Option<ProbeFail>,
    /// The rules of the user send this answer past the VPN, so it proves nothing about the tunnel.
    pub direct: bool,
}

/// All endpoint outcomes of one probe cycle, in table order.
#[derive(Default)]
pub(crate) struct ProbeReport {
    pub results: Vec<EndpointResult>,
}

impl ProbeReport {
    /// Any one passing endpoint means the tunnel is alive; an empty report is not.
    pub(crate) fn alive(&self) -> bool {
        self.results.iter().any(|r| r.passed)
    }

    /// The report of the gate's lenient probe, which only yields one verdict.
    pub(crate) fn lenient(passed: bool) -> Self {
        Self {
            results: vec![EndpointResult {
                id: "gate",
                passed,
                fail: (!passed).then_some(ProbeFail::Other),
                direct: false,
            }],
        }
    }
}

fn pinned_url(p: &DnsFreeProbe) -> String {
    format!("https://{}{}", p.host, p.path)
}

/// A pinned probe passes on any completed HTTP exchange: the certificate for its own host name was
/// verified and bytes crossed the tunnel (T-37.2-01: a block page cannot present a valid
/// certificate for these names, and redirects are not followed).
fn pinned_probe_passes(completed: bool) -> bool {
    probe_reachable(completed)
}

/// The one client of every probe: no system proxy, no redirects, and every table host pinned to its
/// fixed addresses (the other hosts resolve normally).
pub(crate) fn probe_client(timeout: Duration) -> Option<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    for p in DNS_FREE_PROBES.iter() {
        let addrs: Vec<SocketAddr> = p.addrs.iter().filter_map(|a| a.parse().ok()).collect();
        builder = builder.resolve_to_addrs(p.host, &addrs);
    }
    builder.build().ok()
}

/// How one endpoint is judged.
#[derive(Clone, Copy)]
enum ProbeRule {
    /// Pinned table entry: any completed exchange.
    AnyExchange,
    /// Host-name probe: 2xx/204 only.
    Strict,
}

/// One request of a probe cycle, as a report entry.
async fn probe_endpoint(
    client: reqwest::Client,
    id: &'static str,
    url: String,
    rule: ProbeRule,
) -> EndpointResult {
    let mut request = client.get(url);
    if matches!(rule, ProbeRule::AnyExchange) {
        request = request.header(reqwest::header::ACCEPT, "application/dns-message");
    }
    let ((passed, fail), direct) = match request.send().await {
        Ok(resp) => {
            let from = resp.remote_addr().map(|a| a.ip());
            let direct =
                answers_past_the_vpn(&crate::probe_routes::current(), resp.url().host_str(), from);
            (judge_response(rule, resp.status().as_u16()), direct)
        }
        Err(e) => ((false, Some(classify_probe_error(&e))), false),
    };
    // DIAG-02: a passing endpoint writes nothing; `ProbeStats` sums the cycles into one line.
    EndpointResult {
        id,
        passed,
        fail,
        direct,
    }
}

/// Did this answer come past the VPN? A filter on this PC (an ad blocker, an antivirus) can stand in
/// the way as a local proxy. The socket then names this PC, which says nothing about the way, so
/// only the name is left to judge by.
fn answers_past_the_vpn(
    rules: &crate::probe_routes::DirectRules,
    host: Option<&str>,
    from: Option<std::net::IpAddr>,
) -> bool {
    let from = from.filter(|a| !a.to_canonical().is_loopback());
    host.is_none_or(|host| rules.sends_direct(host, from))
}

/// Pure acceptance predicate for the READINESS gate.
///
/// `completed` = the HTTPS attempt resolved to `Ok(_response)` (a full round-trip
/// finished), regardless of HTTP status. `Err(_)` (transport error / timeout) ⇒ the
/// attempt did NOT complete.
///
/// This is intentionally MORE LENIENT than `traffic_status_ok` (the liveness rule used
/// by `check_tunnel_alive`, which stays strict 2xx/204). Rationale: a *completed* HTTPS
/// exchange to a public anycast host proves the tunnel carried traffic end-to-end (the
/// TLS handshake + request + response all flowed over the tunnel), which is exactly what
/// "ready to paint green" means — even a 404/403 answer proves reachability. Google's
/// `https://8.8.8.8/` answers 404 at `/`, so a strict 2xx/204 rule would reject a
/// perfectly reachable operator. Liveness stays strict on purpose (a middlebox block
/// page can return 200, which must NOT read as a live upstream), but readiness only needs
/// proof that bytes crossed the tunnel.
fn probe_reachable(completed: bool) -> bool {
    completed
}

/// 16-11 (MINOR-4): a SINGLE DNS-independent readiness round-trip against the pinned host-name
/// table (`DNS_FREE_PROBES`). Returns true the moment ANY endpoint COMPLETES an HTTPS round-trip
/// within `timeout` (`Ok(_response)`, ANY HTTP status); false when every endpoint errors/times out.
///
/// This is the readiness primitive the sidecar delay-green gate (`sidecar::dns_probe`)
/// waits on. It does NOT back the monitor's liveness probe (`check_tunnel_alive` runs its
/// own strict 2xx/204 rule via `traffic_status_ok` for the host probes); readiness uses the
/// more-lenient `probe_reachable` (a completed exchange of ANY status = ready — see that
/// predicate for why). It needs NO DNS: every endpoint is a host NAME pinned to fixed addresses via
/// `resolve_to_addrs` (so no system DNS lookup happens while the correct SNI/cert is still used,
/// full TLS verification kept). Not IP literals: the core's SNI scan black-holes those (research
/// Q2). A stalled sidecar DNS proxy can therefore never false-fail it — that is exactly why the
/// delay-green gate waits on THIS instead of a DNS-only `lookup_host`.
///
/// All attempts run concurrently on THIS task via `FuturesUnordered` (no detached spawns
/// to leak) and we return on the FIRST completed round-trip, so a live path greens as fast
/// as the fastest operator answers; a fully dead path costs ~ONE `timeout` (the shared
/// reqwest client `.timeout`), not one per endpoint.
pub(crate) async fn probe_traffic_once(timeout: Duration) -> bool {
    // `StreamExt` (`.next()`) now lives in the extracted `first_ready` helper (TA-6); this scope
    // only builds the `FuturesUnordered` set, so it no longer imports `StreamExt`.
    use futures_util::stream::FuturesUnordered;

    // MINOR-1 (16-10, review): `probe_client` bypasses any WinINET-registry or env (HTTPS_PROXY)
    // system proxy. This probe is a *tunnel* readiness signal — it must reflect the tunnel
    // data-path, not a system proxy (a live proxy could answer while the tunnel is still
    // settling, a dead proxy entry could hang every attempt to the timeout cap).
    let Some(client) = probe_client(timeout) else {
        return false;
    };
    // Per-attempt round-trip: ANY completed response (`Ok(_)`, any status) = the tunnel carried
    // bytes end-to-end = ready. See `probe_reachable` for why this is deliberately more lenient
    // than the liveness rule.
    let attempts: FuturesUnordered<_> = DNS_FREE_PROBES
        .iter()
        .map(|p| {
            let client = client.clone();
            let url = pinned_url(p);
            async move {
                pinned_probe_passes(
                    client
                        .get(url)
                        .header(reqwest::header::ACCEPT, "application/dns-message")
                        .send()
                        .await
                        .is_ok(),
                )
            }
        })
        .collect();
    // Return on the FIRST endpoint that reports ready; if all resolve without a ready,
    // fall through to false. The short-circuit fold lives in the pure `first_ready` helper
    // (TA-6) so it can be unit-tested with a deterministic stream of bools.
    first_ready(attempts).await
}

/// How long the pinned servers have for themselves at the gate before ordinary pages are asked too.
const GATE_PAGES_AFTER: Duration = Duration::from_secs(1);

/// The pinned servers that the rules of the user leave inside the VPN.
fn probes_inside(rules: &crate::probe_routes::DirectRules) -> Vec<&'static DnsFreeProbe> {
    let direct = |p: &DnsFreeProbe| {
        p.addrs.iter().any(|a| {
            let address = a.parse::<SocketAddr>().ok();
            rules.sends_direct(p.host, address.map(|a| a.ip()))
        })
    };
    DNS_FREE_PROBES.iter().filter(|p| !direct(p)).collect()
}

/// The question of the delay-green gate: does anything come back through the VPN?
///
/// `probe_traffic_once` takes any answer. When a rule of the user sends one of the pinned servers
/// past the VPN (the Russian «Напрямую» list holds the Yandex one), that server answers first and
/// proves nothing. Here only an answer through the tunnel counts. Where the rules leave no pinned
/// server inside it (only the listed sites use the VPN), any answer counts as before.
pub(crate) async fn probe_gate_once(timeout: Duration) -> bool {
    let Some(client) = probe_client(timeout) else {
        return false;
    };
    let ask = |id, url, rule| probe_endpoint(client.clone(), id, url, rule);
    match gate_round(timeout, &crate::probe_routes::current(), ask).await {
        Some(passed) => passed,
        None => probe_traffic_once(timeout).await,
    }
}

/// One round of the gate: the first answer through the VPN ends it. Behind some servers a pinned one
/// is blocked, so when none has answered for a moment the ordinary pages are asked as well. `None`:
/// no pinned server is inside the VPN.
async fn gate_round<Ask, Answer>(
    timeout: Duration,
    rules: &crate::probe_routes::DirectRules,
    ask: Ask,
) -> Option<bool>
where
    Ask: Fn(&'static str, String, ProbeRule) -> Answer,
    Answer: std::future::Future<Output = EndpointResult>,
{
    let pinned = probes_inside(rules);
    if pinned.is_empty() {
        return None;
    }
    let pinned = pinned
        .into_iter()
        .map(|p| (Duration::ZERO, p.id, pinned_url(p), ProbeRule::AnyExchange));
    let inside = |url| host_of(url).is_some_and(|(host, _)| !rules.sends_direct(host, None));
    let pages = HOST_PROBES
        .iter()
        .filter(|(_, url)| inside(url))
        .map(|&(id, url)| (GATE_PAGES_AFTER, id, url.to_string(), ProbeRule::Strict));
    let ask = &ask;
    let answers: futures_util::stream::FuturesUnordered<_> = pinned
        .chain(pages)
        .map(|(after, id, url, rule)| async move {
            tokio::time::sleep(after).await;
            let answer = ask(id, url, rule).await;
            answer.passed && !answer.direct
        })
        .collect();
    let first = tokio::time::timeout(timeout, first_ready(answers)).await;
    Some(first.unwrap_or(false))
}

/// TA-6: the pure short-circuit fold at the heart of `probe_traffic_once` — drain a stream of
/// bool-yielding futures and return `true` the moment ANY yields `true` (dropping the rest, so a
/// live path greens as fast as the fastest answer), `false` only when the whole stream is
/// exhausted without a `true` (and `false` for an empty stream). Extracted from the inline
/// `while let Some(..) = stream.next().await` so the racing semantics are exercised by a unit test
/// with a synthetic `[false, true, false]` / `[false, false, false]` / `[]` stream — no network,
/// byte-identical behaviour to the previous inline loop.
pub(crate) async fn first_ready<S>(mut stream: S) -> bool
where
    S: futures_util::stream::Stream<Item = bool> + Unpin,
{
    use futures_util::stream::StreamExt;
    while let Some(ready) = stream.next().await {
        if ready {
            return true;
        }
    }
    false
}

async fn check_tunnel_alive() -> bool {
    check_tunnel_alive_within(Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS))
        .await
        .alive()
}

/// The tunnel liveness probe with a caller-chosen per-request budget (the fast check of a fresh
/// HTTP/3 session uses a tighter one). `check_tunnel_alive` is the default-budget form.
///
/// FIX-E (T-32) / DET-04: DNS-INDEPENDENT liveness. The sidecar DNS-proxy intermittently fails
/// mid-session; the host-name probes then fail to RESOLVE even though the tunnel/route is alive,
/// which was misread as tunnel-lost → false reconnect → death spiral. The `DNS_FREE_PROBES` are
/// host names PINNED to fixed addresses (not IP literals: the core's SNI scan black-holes those,
/// research Q2), so a DNS-proxy stall can no longer false-fail the probe. Any-one-success = alive.
///
/// R6 (UAT build 65692c test 7): all endpoints run CONCURRENTLY on this task (no detached spawns to
/// leak) so a failed call costs ~ONE timeout, not one per endpoint; the per-request budget is the
/// client `.timeout`. NOT bound to the physical adapter, so while VPN is up these travel through
/// the tunnel (the whole point).
async fn check_tunnel_alive_within(timeout: Duration) -> ProbeReport {
    // MINOR-1 (16-10, review): the verdict ignores any WinINET/env system proxy (`probe_client`).
    let Some(client) = probe_client(timeout) else {
        return ProbeReport::default();
    };
    let pinned = DNS_FREE_PROBES
        .iter()
        .map(|p| probe_endpoint(client.clone(), p.id, pinned_url(p), ProbeRule::AnyExchange));
    let hosts = HOST_PROBES
        .iter()
        .map(|&(id, url)| probe_endpoint(client.clone(), id, url.to_string(), ProbeRule::Strict));
    let results = futures_util::future::join_all(pinned.chain(hosts)).await;
    let report = ProbeReport { results };
    if !report.alive() {
        log_app("INFO", &probe_fact_line(&report));
    }
    report
}

/// Which of `HOST_PROBES` a healthy session is asked for. It stays the same while it answers, as on
/// any phone or computer, and the next one takes over when it does not: behind some servers one of
/// them is blocked.
static HEALTHY_TARGET: AtomicUsize = AtomicUsize::new(0);

/// How long that one endpoint may take before all of them are asked.
const HEALTHY_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// The question to a session that answered last time: one ordinary connectivity check instead of
/// the whole table, which would draw the same picture of requests behind the server all day. Only
/// the whole table may call the session silent.
async fn ask_healthy_tunnel(timeout: Duration) -> ProbeReport {
    let turn = HEALTHY_TARGET.load(Ordering::Relaxed);
    let (id, url) = HOST_PROBES[turn % HOST_PROBES.len()];
    if let Some(client) = probe_client(HEALTHY_ANSWER_TIMEOUT.min(timeout)) {
        let answer = probe_endpoint(client, id, url.to_string(), ProbeRule::Strict).await;
        if answer.passed {
            return ProbeReport {
                results: vec![answer],
            };
        }
    }
    HEALTHY_TARGET.store(turn.wrapping_add(1), Ordering::Relaxed);
    check_tunnel_alive_within(timeout).await
}

/// Check if the physical network adapter has connectivity (without VPN).
/// Used during adapter recovery — VPN is disconnected, so we check gateway directly.
///
/// 02-09 (UAT Gap #2): ALSO reused by `vpn_connect` as a NON-BLOCKING pre-flight —
/// it returns `false` when the adapter is down / gateway unreachable, which the
/// connect path records (never blocks on) to classify a never-connected sidecar
/// exit as `no-internet` rather than a generic `sidecar-exit`. Made `pub(crate)`
/// for that reuse.
///
/// The router is asked first and alone; a site joins in when the router says no or keeps silent for
/// `GATEWAY_HEAD_START`. One after the other cost two seconds with every router that has nothing on
/// port 80 (Windows tries a closed port that long before it says so) and three with a silent one.
pub(crate) async fn check_adapter_online() -> bool {
    first_yes(gateway_answers(), site_answers(), GATEWAY_HEAD_START).await
}

/// How long the router alone may think before a site is asked as well.
const GATEWAY_HEAD_START: Duration = Duration::from_millis(150);

/// Is one of the two answers a yes? `second` is asked when `first` says no or takes longer than
/// `head_start`, and the first yes settles it.
async fn first_yes(
    first: impl std::future::Future<Output = bool>,
    second: impl std::future::Future<Output = bool>,
    head_start: Duration,
) -> bool {
    tokio::pin!(first, second);
    match tokio::time::timeout(head_start, &mut first).await {
        Ok(true) => return true,
        Ok(false) => return second.await,
        Err(_) => {}
    }
    tokio::select! {
        yes = &mut first => yes || second.await,
        yes = &mut second => yes || first.await,
    }
}

/// Does the router take a connection? Bound to the physical adapter, so no tunnel is asked.
async fn gateway_answers() -> bool {
    let adapter = find_physical_adapter();

    if let Some(ref info) = adapter {
        let adapter_ip = info.ip;
        let gateway_ip = info.gateway;
        let tcp_ok = tokio::task::spawn_blocking(move || {
            let target = SocketAddr::new(gateway_ip, 80);
            let socket = match Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) {
                Ok(s) => s,
                Err(_) => return false,
            };

            if socket
                .bind(&SockAddr::from(SocketAddr::new(adapter_ip, 0)))
                .is_err()
            {
                return false;
            }

            socket
                .connect_timeout(&SockAddr::from(target), Duration::from_secs(3))
                .is_ok()
        })
        .await
        .unwrap_or(false);

        log_app(
            "DEBUG",
            &format!("[connectivity] adapter_online gateway TCP: {}", tcp_ok),
        );

        if tcp_ok {
            return true;
        }
    }
    false
}

/// Does an ordinary site answer?
async fn site_answers() -> bool {
    // Fallback: UNBOUND HTTP probe — rides whatever default routing currently is.
    // AUDIT-2026-06-11 #16 (T-36): the old comment claimed "VPN is disconnected
    // during recovery, so default routing = physical" — stale: in the 02-20 flow the
    // dead-tunnel sidecar (WinTUN routes + fail-closed killswitch) stays ALIVE for
    // the whole Recovering wait, so an unbound request rides the DEAD tunnel and
    // always fails. run_recovery_flow therefore no longer calls this; it uses
    // find_physical_adapter() as the adapter-back signal. This fallback is only
    // truthful where default routing is genuinely physical (e.g. the vpn_connect
    // pre-flight before any sidecar is spawned).
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.get("http://clients3.google.com/generate_204").send(),
    )
    .await;

    match result {
        Ok(Ok(resp)) => {
            let ok = resp.status().as_u16() == 204 || resp.status().is_success();
            if ok {
                log_app("DEBUG", "[connectivity] adapter_online HTTP => OK");
            }
            ok
        }
        _ => false,
    }
}

#[cfg(test)]
mod adapter_online_tests {
    use super::*;

    /// An answer that comes after `ms`, and a mark that the question was asked at all.
    async fn answer(ms: u64, yes: bool, asked: &AtomicBool) -> bool {
        asked.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        yes
    }

    async fn ask(router: (u64, bool), site: (u64, bool)) -> (bool, bool, Duration) {
        let (first, second) = (AtomicBool::new(false), AtomicBool::new(false));
        let started = Instant::now();
        let online = first_yes(
            answer(router.0, router.1, &first),
            answer(site.0, site.1, &second),
            Duration::from_millis(100),
        )
        .await;
        (online, second.load(Ordering::SeqCst), started.elapsed())
    }

    #[tokio::test]
    async fn a_router_that_answers_is_enough() {
        let (online, site_asked, _) = ask((1, true), (1, true)).await;
        assert!(online && !site_asked);
    }

    #[tokio::test]
    async fn a_router_that_keeps_silent_does_not_hold_the_answer_up() {
        let (online, site_asked, took) = ask((3_000, false), (20, true)).await;
        assert!(online && site_asked);
        assert!(took < Duration::from_millis(1_000), "{took:?}");
    }

    #[tokio::test]
    async fn a_no_of_the_router_asks_the_site_at_once() {
        let (online, _, took) = ask((1, false), (1, true)).await;
        assert!(online);
        assert!(took < Duration::from_millis(100), "{took:?}");
    }

    #[tokio::test]
    async fn only_two_noes_mean_offline() {
        assert!(!ask((1, false), (1, false)).await.0);
        assert!(!ask((150, false), (1, false)).await.0);
        assert!(!ask((120, false), (200, false)).await.0);
        // A slow yes of the router still counts after the site said no.
        assert!(ask((250, true), (1, false)).await.0);
    }
}

#[cfg(test)]
mod detection_cadence_tests {
    use super::*;

    // ── 16-08 (gap 5c): the honest-green traffic probe ─────────────────────────

    #[test]
    fn traffic_status_ok_accepts_only_2xx_and_204() {
        // The delay-green readiness rule: a live upstream answered through the path.
        // 2xx (incl. the 200 root) and the captive-portal 204 mean READY.
        assert!(traffic_status_ok(200), "200 = reached a live upstream");
        assert!(
            traffic_status_ok(204),
            "204 = generate_204 / captive-portal OK"
        );
        assert!(traffic_status_ok(299), "any 2xx counts");
        // Everything else means we did NOT reach a healthy upstream — the gate must
        // NOT green on a redirect, a 4xx block page, or a 5xx.
        assert!(!traffic_status_ok(301), "3xx redirect ≠ traffic-ready");
        assert!(!traffic_status_ok(403), "4xx ≠ traffic-ready");
        assert!(!traffic_status_ok(500), "5xx ≠ traffic-ready");
        assert!(!traffic_status_ok(199), "sub-200 informational ≠ ready");
        assert!(!traffic_status_ok(300), "300 is the 3xx boundary, not 2xx");
    }

    #[test]
    fn readiness_acceptance_is_lenient_completed_any_status() {
        // 16-11 (MINOR-4): the READINESS gate greens on ANY completed HTTPS round-trip,
        // regardless of HTTP status. `probe_reachable` maps the per-attempt outcome:
        //   Ok(_response) of ANY status → reachable (bytes crossed the tunnel = ready)
        //   Err(_) transport error / timeout → NOT reachable
        // The reqwest attempt collapses to a bool (`.send().await.is_ok()`) before this
        // predicate, so a completed 200/204/404/403 all arrive here as `true` and only a
        // transport error / timeout arrives as `false`. This is intentionally MORE lenient
        // than the strict 2xx/204 liveness rule (`traffic_status_ok`) — a completed
        // exchange to a public anycast host (incl. Google's 404 at `/`) proves the tunnel
        // carries traffic; liveness must stay strict to avoid a middlebox block-page 200
        // reading as a live upstream.
        assert!(
            probe_reachable(true),
            "a completed round-trip (any status) ⇒ ready"
        );
        assert!(
            !probe_reachable(false),
            "a transport error / timeout ⇒ not ready"
        );

        // TA-12: the old `for status in [200,204,404,403] { assert!(probe_reachable(true)) }` loop
        // called the status-IGNORING predicate four times with the loop var unused — four copies of
        // the same always-true assert masquerading as status-dependent. Dropped. The meaningful
        // divergence is the cross-check against the STRICT liveness rule at the 4xx statuses where
        // the two rules deliberately disagree: readiness=ready, liveness=not-alive.
        assert!(probe_reachable(true) && !traffic_status_ok(404));
        assert!(probe_reachable(true) && !traffic_status_ok(403));
    }

    // TA-6: the racing short-circuit fold at the core of `probe_traffic_once` — «first ready wins /
    // all-fail → false» — is exercised directly on `first_ready` with a synthetic stream of bools
    // (no network). This is the MINOR-4 fix's core the audit flagged as untested: the previous
    // inline `while let Some(..) = stream.next().await` had no unit coverage.
    #[tokio::test]
    async fn first_ready_returns_true_on_the_first_ready_and_short_circuits() {
        use futures_util::stream;
        // [false, true, false] → true; the fold must return as soon as it sees the `true`.
        assert!(
            first_ready(stream::iter([false, true, false])).await,
            "a stream containing a ready ⇒ true",
        );
    }

    #[tokio::test]
    async fn first_ready_returns_false_when_every_attempt_fails() {
        use futures_util::stream;
        // [false, false, false] → false; the whole stream drains with no ready.
        assert!(
            !first_ready(stream::iter([false, false, false])).await,
            "all attempts failing ⇒ false",
        );
    }

    #[tokio::test]
    async fn first_ready_returns_false_on_an_empty_stream() {
        use futures_util::stream;
        // [] → false; nothing to be ready.
        assert!(
            !first_ready(stream::iter(Vec::<bool>::new())).await,
            "an empty stream ⇒ false",
        );
    }

    // DET-04 / D-23 (research Q2): the former IP-literal endpoints were black-holed by the core's
    // SNI scan, so every DNS-free endpoint is a host name pinned to fixed public addresses.
    #[test]
    fn the_dns_free_table_pins_host_names_to_fixed_addresses() {
        let ids: Vec<&str> = DNS_FREE_PROBES.iter().map(|p| p.id).collect();
        assert_eq!(ids, ["dnsfree-1", "dnsfree-2", "dnsfree-3"]);
        for p in DNS_FREE_PROBES.iter() {
            assert!(
                p.host.parse::<IpAddr>().is_err(),
                "`{}` must be a host name, not an IP literal",
                p.id
            );
            assert!(!p.addrs.is_empty(), "`{}` needs a pinned address", p.id);
            for a in p.addrs {
                let sock: std::net::SocketAddr = a
                    .parse()
                    .unwrap_or_else(|_| panic!("`{a}` is a socket address"));
                assert_eq!(sock.port(), 443, "`{}` pins the HTTPS port", p.id);
            }
        }
    }

    #[test]
    fn no_production_probe_url_is_an_ip_literal() {
        let mut urls: Vec<String> = DNS_FREE_PROBES.iter().map(pinned_url).collect();
        urls.extend(HOST_PROBES.iter().map(|(_, u)| u.to_string()));
        assert_eq!(urls.len(), DNS_FREE_PROBES.len() + 3);
        for url in urls {
            let host = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
                .expect("an http(s) probe URL")
                .split(['/', '?'])
                .next()
                .unwrap_or("");
            assert!(
                !host.is_empty() && host.parse::<IpAddr>().is_err(),
                "`{host}` would be an IP literal"
            );
        }
    }

    fn passed(id: &'static str) -> EndpointResult {
        EndpointResult {
            id,
            passed: true,
            fail: None,
            direct: false,
        }
    }

    fn failed(id: &'static str) -> EndpointResult {
        EndpointResult {
            id,
            passed: false,
            fail: Some(ProbeFail::Other),
            direct: false,
        }
    }

    // -- The gate counts only what comes through the VPN --

    fn direct_rules(entries: &[&str]) -> crate::probe_routes::DirectRules {
        let policy: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
        crate::probe_routes::DirectRules::read(false, &policy, &probe_hosts())
    }

    #[test]
    fn every_probe_host_is_known_to_the_rules_with_its_port() {
        let hosts = probe_hosts();
        assert_eq!(hosts.len(), DNS_FREE_PROBES.len() + HOST_PROBES.len());
        assert!(hosts.contains(&(YANDEX_DOH_HOST, 443)));
        assert!(hosts.contains(&("clients3.google.com", 443)));
        assert!(hosts.contains(&("cp.cloudflare.com", 443)));
        assert!(hosts.contains(&("www.msftconnecttest.com", 80)));
    }

    /// An ad blocker on the PC may answer the socket itself. Such an answer is judged by its name,
    /// or no answer would ever count there.
    #[test]
    fn an_answer_through_a_filter_on_this_pc_is_judged_by_its_name() {
        let rules = direct_rules(&["127.0.0.0/8", "198.51.100.0/24", "*.example.net"]);
        let past = |host: Option<&str>, from: Option<&str>| {
            let from = from.map(|a| a.parse().expect("an address"));
            answers_past_the_vpn(&rules, host, from)
        };
        assert!(past(Some("dns.quad9.net"), Some("198.51.100.9")));
        for filtered in [
            Some("127.0.0.1"),
            Some("::1"),
            Some("::ffff:127.0.0.1"),
            None,
        ] {
            assert!(!past(Some("dns.quad9.net"), filtered), "{filtered:?}");
        }
        assert!(past(None, Some("192.0.2.1")));
    }

    /// The scheduler and the routing page write new lists while an old core runs. What the probes
    /// prove is judged by the rules of the core, so only a connect takes them over.
    #[test]
    fn only_a_connect_takes_the_rules_over_for_the_probes() {
        let source = include_str!("./routing_rules.rs").replace("\r\n", "\n");
        assert_eq!(source.matches("probe_routes::adopt(").count(), 1);
        let connect = source
            .split("pub async fn prepare_and_apply_for_connect(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the door of a connect");
        assert!(connect.contains("probe_routes::adopt("));
    }

    #[test]
    fn a_pinned_server_that_a_rule_sends_past_the_vpn_is_not_asked_at_the_gate() {
        let inside = |entries: &[&str]| -> Vec<&str> {
            probes_inside(&direct_rules(entries))
                .iter()
                .map(|p| p.id)
                .collect()
        };
        let all = ["dnsfree-1", "dnsfree-2", "dnsfree-3"];
        assert_eq!(inside(&[]), all);
        // By its name, by one of its two addresses, by a range of a country list.
        assert_eq!(inside(&["*.yandex.net"]), all[1..]);
        assert_eq!(inside(&["77.88.8.1"]), all[1..]);
        let yandex = "77.88.0.0/18"; // pii-gate-allow: a public range, as a country list has it
        assert_eq!(inside(&[yandex, "dns.quad9.net"]), all[2..]);
        assert!(inside(&["*:443"]).is_empty());
    }

    /// What the gate asked, when, and what it made of the answers.
    fn gate(
        entries: &[&str],
        timeout: Duration,
        answers: impl Fn(&'static str) -> Option<EndpointResult>,
    ) -> (Option<bool>, Vec<&'static str>) {
        let asked = std::cell::RefCell::new(Vec::new());
        let rules = direct_rules(entries);
        let ask = |id: &'static str, _: String, _: ProbeRule| {
            asked.borrow_mut().push(id);
            let answer = answers(id);
            async move {
                match answer {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            }
        };
        let passed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(gate_round(timeout, &rules, ask));
        (passed, asked.into_inner())
    }

    #[test]
    fn the_first_answer_through_the_vpn_ends_the_round_before_a_page_is_asked() {
        let started = Instant::now();
        let yandex = "77.88.8.0/24"; // pii-gate-allow: the public range of Yandex DNS
        let (passed_, asked) = gate(&[yandex], Duration::from_secs(5), |id| {
            (id == "dnsfree-3").then(|| passed(id))
        });
        assert_eq!(passed_, Some(true));
        assert_eq!(asked, ["dnsfree-2", "dnsfree-3"]);
        assert!(started.elapsed() < GATE_PAGES_AFTER);
    }

    #[test]
    fn when_no_pinned_server_answers_a_page_does_unless_it_comes_past_the_vpn() {
        let pages = |direct: bool| {
            gate(
                &["cp.cloudflare.com"],
                GATE_PAGES_AFTER + Duration::from_millis(300),
                move |id| match id {
                    "host-1" => Some(EndpointResult {
                        direct,
                        ..passed(id)
                    }),
                    "dnsfree-1" => Some(failed(id)),
                    _ => None,
                },
            )
        };
        assert_eq!(pages(false).0, Some(true));
        // The address it came from is in the direct list: no proof, and the round ends in time.
        let (passed, asked) = pages(true);
        assert_eq!(passed, Some(false));
        // The page that a rule names is not asked at all.
        assert_eq!(
            asked,
            ["dnsfree-1", "dnsfree-2", "dnsfree-3", "host-1", "host-3"]
        );
    }

    #[test]
    fn without_a_pinned_server_inside_the_vpn_the_gate_has_nothing_to_ask() {
        let (passed, asked) = gate(&["*:443"], Duration::from_secs(1), |_| None);
        assert_eq!(passed, None);
        assert!(asked.is_empty());
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let gate = source
            .find("pub(crate) async fn probe_gate_once(")
            .expect("the gate");
        let gate = &source[gate..gate + source[gate..].find("\n}\n").expect("its end")];
        assert!(gate.contains("None => probe_traffic_once(timeout).await"));
    }

    #[test]
    fn a_report_is_alive_when_any_endpoint_passed() {
        let report = ProbeReport {
            results: vec![failed("dnsfree-1"), passed("host-1"), failed("host-2")],
        };
        assert!(report.alive());
        let dead = ProbeReport {
            results: vec![failed("dnsfree-1"), failed("host-1")],
        };
        assert!(!dead.alive());
        assert!(!ProbeReport::default().alive(), "an empty report is dead");
        assert!(ProbeReport::lenient(true).alive());
        assert!(!ProbeReport::lenient(false).alive());
    }

    #[test]
    fn a_pinned_probe_passes_on_any_completed_exchange_a_host_probe_stays_strict() {
        assert!(pinned_probe_passes(true));
        assert!(!pinned_probe_passes(false));
        // the host probes keep the 2xx/204 rule: a block page must not read as a live upstream
        assert!(traffic_status_ok(204) && !traffic_status_ok(503) && !traffic_status_ok(302));
    }

    fn flags() -> ErrorFlags {
        ErrorFlags::default()
    }

    #[test]
    fn an_error_maps_to_one_reason_class() {
        let timeout = ErrorFlags {
            timeout: true,
            ..flags()
        };
        assert_eq!(probe_fail_class(timeout, ""), ProbeFail::Timeout);
        let connect = ErrorFlags {
            connect: true,
            ..flags()
        };
        assert_eq!(
            probe_fail_class(
                connect,
                "client error (connect) dns error: failed to lookup"
            ),
            ProbeFail::Dns
        );
        assert_eq!(
            probe_fail_class(connect, "tcp connect error"),
            ProbeFail::Connect
        );
        assert_eq!(
            probe_fail_class(connect, "invalid peer Certificate: Expired"),
            ProbeFail::Tls
        );
        assert_eq!(
            probe_fail_class(flags(), "received fatal alert during HANDSHAKE"),
            ProbeFail::Tls
        );
        let redirect = ErrorFlags {
            redirect: true,
            ..flags()
        };
        assert_eq!(probe_fail_class(redirect, ""), ProbeFail::Redirect);
        let body = ErrorFlags {
            body: true,
            ..flags()
        };
        assert_eq!(probe_fail_class(body, ""), ProbeFail::Body);
        assert_eq!(probe_fail_class(flags(), ""), ProbeFail::Other);
        // A connection that somebody ended says so, whatever phase it was in.
        let reset = ErrorFlags {
            connect: true,
            reset: true,
            ..flags()
        };
        assert_eq!(probe_fail_class(reset, "tls handshake"), ProbeFail::Reset);
        let closed = ErrorFlags {
            connect: true,
            closed: true,
            ..flags()
        };
        assert_eq!(
            probe_fail_class(closed, "tls handshake eof"),
            ProbeFail::Closed
        );
        assert_eq!(
            probe_fail_class(flags(), "connection closed before message completed"),
            ProbeFail::Closed
        );
    }

    /// The classes of a connection that ends early, from the errors the HTTP client really returns.
    #[test]
    fn a_connection_that_is_cut_off_is_told_from_one_that_is_closed() {
        use std::io::{Read, Write};
        let class = |reset: bool| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port");
            let address = listener.local_addr().expect("its address");
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().expect("the client");
                let mut stream = stream;
                let mut hello = [0u8; 64];
                let _ = stream.read(&mut hello);
                if reset {
                    // Unread bytes and no lingering: the close is a reset.
                    socket2::SockRef::from(&stream)
                        .set_linger(Some(Duration::ZERO))
                        .expect("linger");
                } else {
                    while matches!(stream.read(&mut [0u8; 4096]), Ok(n) if n == 4096) {}
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
            });
            let error = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    probe_client(Duration::from_secs(5))
                        .expect("the client")
                        .get(format!("https://{address}/"))
                        .send()
                        .await
                        .expect_err("nobody answers")
                });
            server.join().expect("the server");
            classify_probe_error(&error)
        };
        assert_eq!(class(true), ProbeFail::Reset);
        assert_eq!(class(false), ProbeFail::Closed);
    }

    #[test]
    fn a_host_probe_status_is_a_failure_class_a_pinned_probe_never_is() {
        assert_eq!(
            judge_response(ProbeRule::Strict, 503),
            (false, Some(ProbeFail::Status(503)))
        );
        assert_eq!(judge_response(ProbeRule::Strict, 204), (true, None));
        assert_eq!(judge_response(ProbeRule::AnyExchange, 503), (true, None));
        assert_eq!(judge_response(ProbeRule::AnyExchange, 421), (true, None));
        assert_eq!(ProbeFail::Status(503).as_text(), "status-503");
    }

    #[test]
    fn a_fail_class_is_a_fixed_word() {
        for (fail, word) in [
            (ProbeFail::Timeout, "timeout"),
            (ProbeFail::Connect, "connect"),
            (ProbeFail::Reset, "reset"),
            (ProbeFail::Closed, "closed"),
            (ProbeFail::Dns, "dns"),
            (ProbeFail::Tls, "tls"),
            (ProbeFail::Redirect, "redirect"),
            (ProbeFail::Body, "body"),
            (ProbeFail::Other, "other"),
        ] {
            assert_eq!(fail.as_text(), word);
        }
    }

    #[test]
    fn the_failed_cycle_line_names_every_endpoint_by_id_and_class_only() {
        let fails = [
            ("dnsfree-1", ProbeFail::Timeout),
            ("dnsfree-2", ProbeFail::Timeout),
            ("dnsfree-3", ProbeFail::Connect),
            ("host-1", ProbeFail::Dns),
            ("host-2", ProbeFail::Dns),
            ("host-3", ProbeFail::Dns),
        ];
        let report = ProbeReport {
            results: fails
                .iter()
                .map(|&(id, f)| EndpointResult {
                    fail: Some(f),
                    ..failed(id)
                })
                .collect(),
        };
        let line = probe_fact_line(&report);
        assert_eq!(
            line,
            "[connectivity] probe failed: dnsfree-1=timeout dnsfree-2=timeout dnsfree-3=connect host-1=dns host-2=dns host-3=dns"
        );
        let values = line.split(": ").nth(1).expect("the facts");
        assert!(!line.contains("://"));
        assert!(!values.contains('.'), "no host or address: {values}");
        let longest_digits = values
            .split(|c: char| !c.is_ascii_digit())
            .map(str::len)
            .max()
            .unwrap_or(0);
        assert!(longest_digits <= 3, "no address-like digit run: {values}");
    }

    #[test]
    fn the_yandex_doh_query_is_a_valid_example_com_a_record_query() {
        use base64::Engine as _;
        let encoded = YANDEX_DOH_QUERY_PATH
            .strip_prefix("/dns-query?dns=")
            .expect("RFC 8484 GET path");
        let wire = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .expect("base64url without padding");
        assert_eq!(wire.len(), 29);
        assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1, "QDCOUNT 1");
        assert_eq!(&wire[12..25], b"\x07example\x03com\x00");
        assert_eq!(u16::from_be_bytes([wire[25], wire[26]]), 1, "QTYPE A");
        assert_eq!(u16::from_be_bytes([wire[27], wire[28]]), 1, "QCLASS IN");
    }

    #[test]
    fn offline_floor_is_snappy() {
        // 02-07 (UAT Gap #1): the OLD floor was POLL=20s × MAX_FAILURES=4 = ~80s of
        // sleep before a drop could even be declared. Assert the NEW cadence keeps the
        // worst-case declaration window ~10-15s (mirrors lifecycle::consts_are_snappy
        // so the comment and the value can never drift). The window is the cadence
        // sleeps plus the final probe + reason-gate probe timeouts.
        let cadence_floor = Duration::from_secs(POLL_INTERVAL_SECS) * MAX_FAILURES;
        // Pure cadence sleep stays under ~15s.
        assert!(
            cadence_floor <= Duration::from_secs(15),
            "cadence floor must be ~10-15s, got {cadence_floor:?}",
        );
        // And it must be a real improvement over the old ~80s floor.
        assert!(
            cadence_floor < Duration::from_secs(20),
            "cadence floor must collapse the old ~80s floor",
        );
        // The per-probe timeout is tight so a failed cycle does not balloon the window.
        // Const block: both sides are compile-time constants, so this invariant is proved by
        // const evaluation rather than by the test happening to be run — a bad edit to the
        // constant can no longer slip past a `--skip`/filtered run.
        //
        // Measured, because the exact enforcement point is not obvious: an in-body const block
        // is evaluated at CODEGEN, so `cargo test` (which builds the lib-test binary this
        // module lives in) turns a violation into a hard E0080. `cargo check` and `cargo
        // clippy` never get that far, which is why both clippy gates stay green. Plain `cargo
        // build` does not cover it either — this is `#[cfg(test)]` code and is not in that
        // build at all. Same for every other `const { assert!(…) }` in this file.
        const { assert!(TUNNEL_PROBE_TIMEOUT_SECS <= 5) };
        // Worst-case declaration window (cadence + final tunnel probe + reason-gate
        // probe) stays well under the old ~95-140s.
        let worst_case = cadence_floor + Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS * 2);
        assert!(
            worst_case < Duration::from_secs(30),
            "worst-case detection window must be far below the old ~95-140s, got {worst_case:?}",
        );
        // Require N>1 failures so a single transient miss never declares offline
        // (T-07-01: don't false-kill a busy tunnel).
        const {
            assert!(
                MAX_FAILURES >= 2,
                "must tolerate at least one transient miss"
            )
        };
    }

    #[test]
    fn resume_gap_detects_suspend_not_a_slow_probe() {
        // 02-10 (Tier-3): a normal iteration gap (cadence + a slow probe) must NOT be
        // read as a resume, but a real multi-minute suspend must. The threshold sits
        // well above the worst-case normal iteration (~10s) and below a real sleep.
        assert!(!is_resume_gap(Duration::from_secs(POLL_INTERVAL_SECS))); // normal cadence
        assert!(!is_resume_gap(Duration::from_secs(10))); // cadence + slow probe — NOT a resume
        assert!(!is_resume_gap(Duration::from_secs(
            RESUME_GAP_THRESHOLD_SECS - 1
        )));
        assert!(is_resume_gap(Duration::from_secs(
            RESUME_GAP_THRESHOLD_SECS
        ))); // at the boundary
        assert!(is_resume_gap(Duration::from_secs(600))); // a 10-minute laptop sleep
                                                          // The threshold is safely above the worst-case normal iteration window.
        let worst_case_iteration = Duration::from_secs(POLL_INTERVAL_SECS)
            + Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS * 2);
        assert!(
            !is_resume_gap(worst_case_iteration),
            "a worst-case normal iteration must never be mistaken for a resume",
        );
    }

    #[tokio::test]
    async fn notify_wakes_the_select_before_the_cadence_elapses() {
        // 02-14 (STATUS-05): the heart of the real-time wake. The monitor races the
        // POLL_INTERVAL cadence sleep against `wake.notified()`; a link-state event
        // must win that race and let the iteration proceed to its re-check WELL before
        // the full cadence would elapse. We model that exact `select!` with a long
        // cadence and a notify fired immediately: the select must resolve via the
        // notify arm in far less than the cadence, proving the immediate re-check
        // collapses the local-loss latency.
        let wake = Arc::new(Notify::new());
        // Fire the wake "from another thread" the way the OS callback would.
        let signaller = Arc::clone(&wake);
        tokio::spawn(async move {
            signaller.notify_one();
        });

        let start = Instant::now();
        // A deliberately huge cadence: if the notify did NOT win, this test would hang
        // far past its assertion budget.
        let woke_via_notify = tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3600)) => false,
            _ = wake.notified() => true,
        };
        let elapsed = start.elapsed();

        assert!(
            woke_via_notify,
            "the link-state notify must win the race against the cadence sleep"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "the wake must trigger an immediate re-check, not wait out the cadence (elapsed={elapsed:?})",
        );
    }

    #[test]
    fn notify_wake_gap_is_never_a_resume() {
        // 02-14 + 02-10 interplay: a notify-driven wake is a SHORT gap (sub-second),
        // so the resume-from-suspend detector must never mistake it for a suspend —
        // otherwise a mere cable flap would trigger the post-resume re-baseline path.
        // Any plausible notify-wake gap stays far below RESUME_GAP_THRESHOLD_SECS.
        assert!(!is_resume_gap(Duration::from_millis(1)));
        assert!(!is_resume_gap(Duration::from_millis(250)));
        assert!(!is_resume_gap(Duration::from_secs(1)));
    }

    #[test]
    fn event_wake_debounce_honors_first_then_coalesces_a_burst() {
        // WR-01 (02-14 review): the FIRST event-driven wake of a burst must be honored
        // (last == None) so a genuine link-down is still detected fast. A subsequent
        // wake arriving sooner than EVENT_WAKE_MIN_INTERVAL_MS must be COALESCED, and
        // once that interval has elapsed a fresh wake is honored again. We model the
        // monotonic clock with explicit Instants so the decision is deterministic.
        let t0 = Instant::now();

        // First wake of a burst — no prior event-driven re-check, so honor it.
        assert!(
            should_honor_event_wake(t0, None),
            "the first wake of a burst must always be honored (fast link-down detection)",
        );

        // A wake immediately after the honored one (same instant) is too soon — coalesce.
        assert!(
            !should_honor_event_wake(t0, Some(t0)),
            "a back-to-back wake must be coalesced, not run another immediate re-check",
        );

        // A wake just under the floor is still coalesced.
        let just_under = t0 + Duration::from_millis(EVENT_WAKE_MIN_INTERVAL_MS - 1);
        assert!(
            !should_honor_event_wake(just_under, Some(t0)),
            "a wake under EVENT_WAKE_MIN_INTERVAL_MS must be coalesced",
        );

        // At exactly the floor the next wake is honored again (>= boundary).
        let at_floor = t0 + Duration::from_millis(EVENT_WAKE_MIN_INTERVAL_MS);
        assert!(
            should_honor_event_wake(at_floor, Some(t0)),
            "once the debounce interval has elapsed a fresh wake must be honored",
        );

        // Well past the floor a wake is honored.
        let well_past = t0 + Duration::from_secs(5);
        assert!(should_honor_event_wake(well_past, Some(t0)));
    }

    #[test]
    fn event_wake_debounce_stays_under_resume_threshold() {
        // The debounce floor must be well below the resume threshold so coalescing a
        // burst never interferes with resume-from-suspend detection (02-10), and below
        // the poll cadence so a coalesced event is still covered by the next poll.
        const {
            assert!(
                EVENT_WAKE_MIN_INTERVAL_MS < RESUME_GAP_THRESHOLD_SECS * 1000,
                "the wake debounce must stay far under the resume threshold",
            )
        };
        const {
            assert!(
                EVENT_WAKE_MIN_INTERVAL_MS < POLL_INTERVAL_SECS * 1000,
                "a coalesced wake must be re-covered by the next poll cadence",
            )
        };
    }

    /// Windows-only: registering the interface-change notifier and dropping it must
    /// pair the CancelMibChangeNotify2 + free the boxed context with no leak, panic,
    /// or double-free (T-14-02). We can't observe a link-state event in a unit test
    /// (that's manual UAT — unplug the cable), but we CAN prove the RAII register →
    /// drop lifecycle is clean, which is the leak-safety contract.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn interface_notifier_register_and_drop_is_leak_safe() {
        let wake = Arc::new(Notify::new());
        let notifier = InterfaceChangeNotifier::register(Arc::clone(&wake));
        // Registration normally succeeds on a real Windows host; if the environment
        // denies it (rare CI sandbox), `register` returns None after freeing its box —
        // still leak-safe, so either outcome satisfies the contract.
        if let Some(n) = notifier {
            // Explicit drop exercises CancelMibChangeNotify2 + Box reclaim exactly once.
            drop(n);
        }
        // The Arc we still hold must be the sole owner again after the notifier's box
        // is freed — proving the boxed clone was reclaimed (no leaked Arc strong ref).
        assert_eq!(
            Arc::strong_count(&wake),
            1,
            "the boxed Notify context must be freed on drop (no leak)"
        );
    }

    #[test]
    fn uplink_loss_is_confirmed_only_when_every_sample_is_absent() {
        // T-18-01 (02-18): the flap-safe confirm. The short-circuit declares offline
        // ONLY if the physical adapter stayed gone across EVERY sample of the confirm
        // window; if ANY sample saw it back, it was a transient flap (Wi-Fi roam / DHCP
        // renew) and must NOT false-kill.

        // All-absent across the window → a genuine disable/unplug → confirmed offline.
        assert!(
            uplink_loss_confirmed(&[false, false, false]),
            "an uplink that stays gone the whole window must be confirmed offline",
        );
        assert!(
            uplink_loss_confirmed(&[false]),
            "a single all-absent sample is a confirmed loss"
        );

        // ANY sample sees the adapter back → transient flap → do NOT declare offline.
        assert!(
            !uplink_loss_confirmed(&[false, true, false]),
            "a mid-window recovery (flap) must NOT be declared offline",
        );
        assert!(
            !uplink_loss_confirmed(&[false, false, true]),
            "a late-window recovery (flap) must NOT be declared offline",
        );
        assert!(
            !uplink_loss_confirmed(&[true, false, false]),
            "an early recovery (flap) must NOT be declared offline",
        );

        // Defensive: an empty sample set is never a confirmed loss (we always take ≥1).
        assert!(
            !uplink_loss_confirmed(&[]),
            "no samples must never be a confirmed loss"
        );

        // The confirm window is sane: >1 check (so one blip can't kill) and stays well
        // under the resume threshold so a confirm pass is never mistaken for a suspend.
        const {
            assert!(
                UPLINK_CONFIRM_CHECKS >= 2,
                "must take more than one sample to be flap-safe"
            )
        };
        let window = Duration::from_millis(UPLINK_CONFIRM_INTERVAL_MS) * UPLINK_CONFIRM_CHECKS;
        assert!(
            window < Duration::from_secs(RESUME_GAP_THRESHOLD_SECS),
            "the confirm window must stay far under the resume threshold",
        );
        // And fast enough to be "real-time" (~1-2s), collapsing the old ~1-minute floor.
        assert!(
            window <= Duration::from_secs(3),
            "the confirm window must keep detection real-time (~1-2s), got {window:?}",
        );
    }

    #[test]
    fn corroboration_only_declares_offline_when_tunnel_probe_also_fails() {
        // WR-04: once the physical adapter is CONFIRMED gone over the flap window, the
        // short-circuit runs ONE tunnel probe before killing. This guards the
        // false-kill where find_physical_adapter()'s description blacklist
        // (wintun|vpn|virtual|tap-) misclassifies a real NIC as absent: if the tunnel
        // probe still succeeds, the uplink is demonstrably fine and we must NOT declare
        // offline.

        // Adapter confirmed gone AND tunnel probe failed → a genuine whole-internet
        // loss → declare offline (the fast path is preserved; a no-route probe fails
        // fast).
        assert!(
            should_declare_offline_after_corroboration(true, false),
            "confirmed-gone adapter + dead tunnel must declare offline",
        );

        // Adapter confirmed gone BUT tunnel probe succeeded → the NIC only LOOKED gone
        // (blacklist misclassification) while the tunnel is alive → must NOT declare
        // offline (this is the false-kill WR-04 eliminates).
        assert!(
            !should_declare_offline_after_corroboration(true, true),
            "a live tunnel must veto an offline declaration even when the adapter looked gone",
        );

        // Adapter NOT confirmed gone → the short-circuit branch is never entered for an
        // offline decision regardless of the probe; the predicate must reflect that.
        assert!(
            !should_declare_offline_after_corroboration(false, false),
            "no confirmed uplink loss must never declare offline via this path",
        );
        assert!(
            !should_declare_offline_after_corroboration(false, true),
            "no confirmed uplink loss must never declare offline via this path",
        );
    }

    #[test]
    fn recovery_timeout_is_five_minutes() {
        // 02-20 status-UX split (SPEC §5; user decision UAT fd63ec): the «Восстановление»
        // adapter-wait timeout is the PRODUCTION ~5 minutes — a brief outage / router reboot
        // must not give up too early, and the user can «Отмена» any time. Lock the value so
        // a future edit can't silently change it. Total = RECOVERY_TIMEOUT_CHECKS ×
        // ADAPTER_POLL_INTERVAL_SECS.
        let total = Duration::from_secs(ADAPTER_POLL_INTERVAL_SECS) * RECOVERY_TIMEOUT_CHECKS;
        assert_eq!(RECOVERY_TIMEOUT_CHECKS, 60);
        assert_eq!(total, Duration::from_secs(300)); // 60 × 5s = 5 minutes
                                                     // One consistent 5-minute budget: it matches the legacy adapter-recovery wait.
        assert_eq!(RECOVERY_TIMEOUT_CHECKS, ADAPTER_RECOVERY_TIMEOUT_CHECKS);
    }

    #[test]
    fn recovery_timeout_reason_is_ascii_and_cyrillic_free() {
        // D-09/D-29: the recovery-wait give-up reason is a STABLE ASCII token Stage 2
        // localizes — never a Russian string, never a config/server line. Mirror of the
        // tunnel/internet-lost reason-code test.
        let reason = crate::lifecycle::RECOVERY_TIMEOUT_REASON;
        assert_eq!(reason, "recovery-timeout");
        assert!(reason.is_ascii(), "reason code must be ASCII");
        assert!(
            !reason
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "reason code must contain NO Cyrillic",
        );
        // Distinct from the tunnel-reconnect give-up so the UI can tell the two apart.
        assert_ne!(reason, RECONNECT_GAVE_UP_REASON);
    }

    #[test]
    fn reason_codes_are_ascii_and_cyrillic_free() {
        // T-07-02 / D-09/D-29: offline reason codes are STABLE ASCII tokens — no
        // Cyrillic, no config/server text. Plan 02-09 localizes them on the frontend.
        for reason in [TUNNEL_LOST_REASON, INTERNET_LOST_REASON] {
            assert!(reason.is_ascii(), "reason code {reason:?} must be ASCII");
            assert!(
                !reason
                    .chars()
                    .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
                "reason code {reason:?} must contain NO Cyrillic",
            );
        }
        // The two classes must be distinguishable by the UI.
        assert_ne!(TUNNEL_LOST_REASON, INTERNET_LOST_REASON);
        assert_eq!(TUNNEL_LOST_REASON, "tunnel-lost");
        assert_eq!(INTERNET_LOST_REASON, "internet-lost");
    }
}

#[cfg(test)]
mod reconnect_supervisor_tests {
    #[test]
    fn a_failed_protection_edit_is_terminal_and_preserved_as_the_reason() {
        // WR-03: the walk must say «protection could not be kept», not «unknown error».
        let reason = crate::session_override::SESSION_OVERRIDE_FAILED;
        assert!(crate::lifecycle::is_terminal_reason(reason));
        for exhausted in [false, true] {
            assert_eq!(
                super::terminal_reason_for_give_up(Some(reason), exhausted),
                reason
            );
        }
    }

    #[test]
    fn routing_preparation_failure_is_terminal_and_preserved() {
        for reason in [
            crate::lifecycle::ROUTING_RULES_APPLY_FAILED_REASON,
            crate::lifecycle::ROUTING_DATA_UNAVAILABLE_REASON,
        ] {
            assert!(crate::lifecycle::is_terminal_reason(reason));
            assert_eq!(
                super::terminal_reason_for_give_up(Some(reason), false),
                reason
            );
            assert_eq!(
                super::terminal_reason_for_give_up(Some(reason), true),
                reason
            );
        }
    }

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Instant;

    /// A no-op async sleep so the loop's inter-attempt wait is observable in tests
    /// without real time passing. Each call bumps `slept` so the fast-fail test can
    /// prove the full window was skipped.
    fn never_sleeps() {}

    #[test]
    fn reconnect_guard_try_claim_is_exclusive() {
        // R1 (CAS): the FIRST claim of a free slot wins; a SECOND claim while the first
        // guard is still alive is rejected (None). This is exactly what stops two
        // supervisors — or a supervisor and the recovery flow — from both owning recovery
        // and racing the status (the «застряло на Подключено» class of bug). Dropping the
        // first guard releases the slot so a genuine NEW drop can claim it again.
        let owner = Arc::new(RecoveryOwner::default());
        let claim = |generation| ReconnectInProgressGuard::try_claim(owner.clone(), generation);

        let first = claim(0);
        assert!(first.is_some(), "first claim of a free slot must win");
        assert!(owner.is_live(0), "claim takes the slot");

        assert!(
            claim(0).is_none(),
            "a second claim while the first guard is held must be rejected"
        );

        drop(first);
        assert!(!owner.is_live(0), "dropping the guard releases the slot");
        assert!(claim(0).is_some(), "after release a fresh claim wins again");
    }

    /// The user disconnects and connects anew while a supervisor of the lost session sleeps between
    /// two attempts: the new session is nobody's, and whoever takes it keeps it when the sleeper goes.
    #[test]
    fn a_sleeping_supervisor_of_an_older_session_does_not_own_the_new_one() {
        let owner = Arc::new(RecoveryOwner::default());
        let claim = |generation| ReconnectInProgressGuard::try_claim(owner.clone(), generation);

        let sleeper = claim(7).expect("a free slot");
        assert!(owner.is_live(7) && !owner.is_live(9));

        let newer = claim(9).expect("an older owner is replaced");
        assert!(owner.is_live(9) && !owner.is_live(7));
        assert!(claim(7).is_none(), "an older session takes nothing back");

        drop(sleeper);
        assert!(owner.is_live(9), "the sleeper frees only what is his");
        drop(newer);
        assert!(!owner.is_live(9));
    }

    #[test]
    fn green_without_a_core_is_a_lost_connection_unless_the_core_was_taken_away() {
        use VpnStatus::{Connected, Reconnecting};
        assert!(core_ended_unseen(false, Connected, false, 3, 3));
        assert!(!core_ended_unseen(true, Connected, false, 3, 3));
        assert!(!core_ended_unseen(false, Reconnecting, false, 3, 3));
        assert!(!core_ended_unseen(false, Connected, true, 3, 3));
        assert!(!core_ended_unseen(false, Connected, false, 3, 4));
    }

    /// The places that let go of a session after a success look once more, and only after they
    /// have let go: before that the reader of the core would still leave its end to them.
    #[test]
    fn whoever_lets_go_after_a_success_looks_for_the_core_once_more() {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let own = source
            .find("\nmod adapter_online_tests {")
            .expect("the first tests");
        let code: String = source[..own].split_whitespace().collect();
        assert!(code.contains(
            "drop(recovery_guard);recover_unseen_core_end(app,captured_generation);return;"
        ));
        assert!(code.contains(
            "drop(guard);recover_unseen_core_end(&app,generation);}SupervisorOutcome::Aborted"
        ));
        assert!(code.contains(
            "end_unstarted_walk(&app,generation);drop(guard);recover_unseen_core_end(&app,generation);return;"
        ));
        assert_eq!(code.matches("recover_unseen_core_end(").count(), 4);
        assert!(code.contains("ifstatus==VpnStatus::Connected&&holds_core(app){returntrue;}"));
    }

    #[tokio::test]
    async fn attempts_bounded_to_max() {
        // D-02: with a try-connect that always fails SLOWLY (past FAST_FAIL_GRACE so the
        // loop would normally sleep), the loop calls it exactly RECONNECT_MAX_ATTEMPTS
        // times and ends in GaveUp — never one more. Asserted against the const so a retune
        // can't drift the test.
        let calls = Cell::new(0u32);
        let sleeps = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async {
                    // "Slow" failure: elapsed beyond FAST_FAIL_GRACE so it is NOT a
                    // fast-fail (the inter-attempt sleep path is taken). Transient
                    // reason (None) so the terminal short-circuit does NOT fire.
                    (
                        false,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        None,
                    )
                }
            },
            || false, // user not disconnecting
            || 7,     // generation unchanged
            |_attempt| {},
            || {
                sleeps.set(sleeps.get() + 1);
                async {}
            },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        let max = crate::lifecycle::RECONNECT_MAX_ATTEMPTS;
        assert_eq!(
            calls.get(),
            max,
            "must attempt exactly RECONNECT_MAX_ATTEMPTS times"
        );
        assert_eq!(max, 10);
        // Slept between every attempt except after the last (give-up) one → max - 1 sleeps.
        assert_eq!(
            sleeps.get(),
            max - 1,
            "interval slept only between attempts"
        );
    }

    #[tokio::test]
    async fn stops_on_first_success() {
        // Fails twice then succeeds on attempt 3 → Recovered, no terminal Error.
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            1,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |attempt| {
                calls.set(calls.get() + 1);
                async move {
                    let ok = attempt == 3;
                    (
                        ok,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        None,
                    )
                }
            },
            || false,
            || 1,
            |_attempt| {},
            || async { never_sleeps() },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::Recovered);
        assert_eq!(calls.get(), 3, "stopped exactly on the successful attempt");
    }

    #[tokio::test]
    async fn user_disconnect_during_inflight_reconnect_aborts_not_recovers() {
        // T-31 regression: the user clicks Disconnect WHILE a reconnect attempt is in
        // flight. The attempt then SUCCEEDS (the respawn connected just as the user
        // disconnected), but the user's intent must WIN — the loop must return Aborted,
        // NOT Recovered, so the supervisor tears the respawned sidecar down to a clean
        // Disconnected instead of flipping the session back to Connected (the
        // "Disconnect needs a second press" UAT bug).
        //
        // Model: user_disconnected() is false at the pre-attempt guard (so the attempt
        // runs) and flips to true DURING the attempt (the disconnect landed mid-respawn).
        // The post-success re-check then observes the intent and aborts.
        let disconnected = Cell::new(false);
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            1,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                // The attempt connects, but the user disconnected meanwhile.
                disconnected.set(true);
                async { (true, Duration::from_secs(1), None) }
            },
            || disconnected.get(), // false at pre-attempt guard, true after the attempt
            || 1,                  // generation unchanged (this is a DISCONNECT, not a reconnect)
            |_attempt| {},
            || async { never_sleeps() },
        )
        .await;

        assert_eq!(
            outcome,
            SupervisorOutcome::Aborted,
            "a user disconnect during an in-flight reconnect must abort, never report Recovered",
        );
        assert_eq!(calls.get(), 1, "exactly one attempt ran before the abort");
    }

    #[tokio::test]
    async fn a_manual_connect_during_an_in_flight_attempt_aborts_not_recovers() {
        // FB-01 regression (Phase-28 review). A CONNECT race, not a disconnect race.
        //
        // The walk is inside `respawn_and_wait` on candidate C. The user — watching
        // «Переподключение…» — clicks server B's card. `vpn_connect(B)` bumps the generation;
        // FAB-R1 makes the walk's C-child refuse to store and die. But `respawn_and_wait` polls the
        // SHARED status arc, so it observes B reaching Connected and reports success, and the user
        // did not DISCONNECT (they connected), so the intent flag is clear.
        //
        // Pre-fix the loop returned Recovered at candidate C: the terminal arm emitted
        // `vpn-flow { origin: "failover", configPath: C }` and the window adopted C while the
        // tunnel actually ran B. The outcome must be Aborted.
        let generation = Cell::new(7u64); // captured at the drop
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::FAILOVER_ATTEMPTS_PER_CANDIDATE,
            |_attempt| {
                calls.set(calls.get() + 1);
                // The user's vpn_connect(B) lands DURING the attempt and bumps the generation…
                generation.set(8);
                // …and the poll then observes B's Connected and calls the attempt a success.
                async { (true, Duration::from_secs(2), None) }
            },
            || false, // no disconnect intent — the user CONNECTED, they did not disconnect
            || generation.get(),
            |_attempt| {},
            || async { never_sleeps() },
        )
        .await;

        assert_eq!(
            outcome,
            SupervisorOutcome::Aborted,
            "someone else's connect must never be classified as this walk's own recovery",
        );
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn respects_disconnecting_flag() {
        // D-04: if the user-intent predicate is true at the first attempt, the loop
        // returns Aborted immediately and NEVER respawns or sets a status.
        let calls = Cell::new(0u32);
        let reconnecting = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            1,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async { (false, Duration::from_secs(10), None) }
            },
            || true, // user disconnecting → abort before any attempt
            || 1,
            |_attempt| reconnecting.set(reconnecting.get() + 1),
            || async { never_sleeps() },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::Aborted);
        assert_eq!(calls.get(), 0, "no respawn when the user is disconnecting");
        assert_eq!(reconnecting.get(), 0, "no Reconnecting status write either");
    }

    #[tokio::test]
    async fn stops_when_generation_advanced() {
        // if the live generation no longer equals the captured one
        // (manual reconnect / disconnect bumped it), the loop aborts before the next
        // respawn / status-write and does NOT act.
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            5, // captured generation
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async { (false, Duration::from_secs(10), None) }
            },
            || false,
            || 6, // live generation advanced past captured → stale supervisor
            |_attempt| {},
            || async { never_sleeps() },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::Aborted);
        assert_eq!(calls.get(), 0, "a stale supervisor must not respawn");
    }

    #[tokio::test]
    async fn fast_fail_skips_full_window() {
        // fast-fail: a respawn that "dies" in less than FAST_FAIL_GRACE counts
        // the failure immediately and does NOT wait out the full attempt window. With
        // a real sleep injected, total wall time for 3 instant deaths stays far below
        // 3× RECONNECT_ATTEMPT_WINDOW (proving the window was skipped).
        let sleeps = Cell::new(0u32);
        let start = Instant::now();
        let outcome = run_reconnect_loop(
            1,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| async {
                // Instant death: elapsed below FAST_FAIL_GRACE → fast-fail. Transient
                // (None) so it is the fast-fail path under test, not the terminal one.
                (false, Duration::from_millis(1), None)
            },
            || false,
            || 1,
            |_attempt| {},
            || {
                // If the loop ever decides to sleep on a fast-fail, this would run a
                // REAL interval sleep and blow the time budget. It must never run.
                sleeps.set(sleeps.get() + 1);
                async { tokio::time::sleep(crate::lifecycle::RECONNECT_INTERVAL).await }
            },
        )
        .await;
        let elapsed = start.elapsed();

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        assert_eq!(
            sleeps.get(),
            0,
            "fast-fail must skip the inter-attempt sleep"
        );
        // Fast-fail must not wait out even a SINGLE full per-attempt window.
        assert!(
            elapsed < crate::lifecycle::RECONNECT_ATTEMPT_WINDOW,
            "fast-fail path must not wait out even a single full window (elapsed={elapsed:?})",
        );
    }

    #[tokio::test]
    async fn terminal_reason_stops_after_first_attempt() {
        // 02-10 (T-10-03): unlike attempts_bounded_to_three (which calls try_connect 3
        // times on transient failures), a TERMINAL failure reason short-circuits the
        // loop after attempt 1 — the user sees the honest error immediately instead of
        // after all three pointless retries. Outcome is still GaveUp (terminal Error),
        // but with calls == 1.
        let calls = Cell::new(0u32);
        let sleeps = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async {
                    // Fail with a TERMINAL reason (bad creds) — a retry cannot fix it.
                    (
                        false,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        Some("Authorization failed".to_string()),
                    )
                }
            },
            || false,
            || 7,
            |_attempt| {},
            || {
                sleeps.set(sleeps.get() + 1);
                async {}
            },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        assert_eq!(
            calls.get(),
            1,
            "terminal reason must stop after the FIRST attempt"
        );
        assert_eq!(
            sleeps.get(),
            0,
            "no inter-attempt sleep on a terminal short-circuit"
        );
    }

    #[tokio::test]
    async fn a_supervised_adapter_failure_stops_the_loop_at_the_first_connect_budget() {
        // G-03.1-7 / WR-01: Windows creates or releases the WinTUN adapter within seconds, so a
        // respawn that died on the adapter is TRANSIENT and is retried (not short-circuited after
        // one attempt) — but with the SAME small budget a first connect gets: 1 + retries starts.
        // Before this bound the loop spent the whole 10-attempt budget (about 3 minutes of
        // «Переподключение») on a fault that keeps failing, and then reported a generic reason.
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async {
                    (
                        false,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        Some(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON.to_string()),
                    )
                }
            },
            || false,
            || 7,
            |_attempt| {},
            || async {},
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        assert_eq!(
            calls.get(),
            crate::lifecycle::ADAPTER_RETRY_MAX_ATTEMPTS + 1,
            "an adapter failure is retried, but only as often as a first connect retries it",
        );
        assert!(
            calls.get() < crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            "the adapter bound must be tighter than the general reconnect budget",
        );
    }

    #[tokio::test]
    async fn only_attempts_that_ended_on_the_adapter_reason_spend_the_adapter_budget() {
        // WR-01: the adapter budget counts attempts that landed the adapter reason, not attempts
        // in general — a server that also fails for other reasons in between keeps the ordinary
        // 10-attempt budget for those.
        let calls = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |attempt| {
                calls.set(calls.get() + 1);
                let reason = if attempt % 2 == 1 {
                    Some(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON.to_string())
                } else {
                    None
                };
                async move {
                    (
                        false,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        reason,
                    )
                }
            },
            || false,
            || 7,
            |_attempt| {},
            || async {},
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        // Attempts 1, 3 and 5 landed the adapter reason: the third of those is the budget.
        assert_eq!(
            calls.get(),
            2 * crate::lifecycle::ADAPTER_RETRY_MAX_ATTEMPTS + 1
        );
    }

    #[tokio::test]
    async fn an_unreadable_rules_file_stops_the_loop_after_one_attempt() {
        // D-02 (30.1 blocker 2), the budget half. `respawn_sidecar` records this cause in the
        // shared slot and bails; `try_connect` reads that slot; the loop short-circuits on a
        // terminal cause. Without the registration in `lifecycle::is_terminal_reason` the loop
        // would spend its whole budget re-reading a file that is byte-identical every time —
        // about a minute per attempt of «Переподключение…» that could not possibly succeed.
        let calls = Cell::new(0u32);
        let sleeps = Cell::new(0u32);
        let outcome = run_reconnect_loop(
            7,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| {
                calls.set(calls.get() + 1);
                async {
                    (
                        false,
                        crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1),
                        Some(crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON.to_string()),
                    )
                }
            },
            || false,
            || 7,
            |_attempt| {},
            || {
                sleeps.set(sleeps.get() + 1);
                async {}
            },
        )
        .await;

        assert_eq!(outcome, SupervisorOutcome::GaveUp);
        assert_eq!(
            calls.get(),
            1,
            "a corrupt rules file is identical on every read — the loop must stop after ONE \
             attempt rather than burn the reconnect budget on it",
        );
        assert_eq!(sleeps.get(), 0);
    }

    async fn run_core_1111_candidates(
        reasons: &[Option<&'static str>],
    ) -> (FailoverWalkResult, u32, u32, u32) {
        let candidates = Cell::new(0u32);
        let attempts = Cell::new(0u32);
        let sleeps = Cell::new(0u32);
        let result = run_failover_walk(
            &(0..reasons.len()).collect::<Vec<_>>(),
            |index| {
                candidates.set(candidates.get() + 1);
                let reason = reasons[index];
                let attempts = &attempts;
                let sleeps = &sleeps;
                async move {
                    run_reconnect_loop(
                        7,
                        crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
                        |_attempt| {
                            attempts.set(attempts.get() + 1);
                            async move {
                                (reason.is_none(), Duration::ZERO, reason.map(str::to_owned))
                            }
                        },
                        || false,
                        || 7,
                        |_attempt| {},
                        || {
                            sleeps.set(sleeps.get() + 1);
                            async {}
                        },
                    )
                    .await
                }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;
        (result, candidates.get(), attempts.get(), sleeps.get())
    }

    #[tokio::test]
    async fn core_1111_future_certificate_skips_the_failed_server_and_recovers_on_the_next() {
        let reason =
            crate::sidecar::core_exit_error_reason("Error: 8 certificate is not yet valid")
                .expect("the paired core's certificate-time error must be understood");
        assert!(crate::lifecycle::is_terminal_reason(reason));
        let (result, candidates, attempts, sleeps) =
            run_core_1111_candidates(&[Some(reason), None, None]).await;
        assert_eq!(result.outcome, SupervisorOutcome::Recovered);
        assert_eq!(result.candidate_index, 1);
        assert!(!result.queue_exhausted);
        assert_eq!((candidates, attempts, sleeps), (2, 2, 0));
    }

    #[tokio::test]
    async fn core_1111_all_future_certificates_finish_one_pass_and_keep_the_diagnosis() {
        let reason = crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON;
        let (result, candidates, attempts, sleeps) =
            run_core_1111_candidates(&[Some(reason), Some(reason), Some(reason)]).await;
        assert_eq!(result.outcome, SupervisorOutcome::GaveUp);
        assert_eq!(result.candidate_index, 2);
        assert!(result.queue_exhausted);
        assert_eq!((candidates, attempts, sleeps), (3, 3, 0));
        assert_eq!(
            crate::lifecycle::never_connected_exit_reason(false, false, true, Some(reason)),
            Some(reason),
        );
        for exhausted in [false, true] {
            assert_eq!(terminal_reason_for_give_up(Some(reason), exhausted), reason);
        }
    }

    #[tokio::test]
    async fn core_1111_version_mismatch_stops_before_trying_any_other_server() {
        let reason = crate::lifecycle::CORE_VERSION_MISMATCH_REASON;
        let (result, candidates, attempts, sleeps) =
            run_core_1111_candidates(&[Some(reason), None, None]).await;
        assert_eq!(result.outcome, SupervisorOutcome::TerminalFailure);
        assert_eq!(result.candidate_index, 0);
        assert!(!result.queue_exhausted);
        assert_eq!((candidates, attempts, sleeps), (1, 1, 0));
        assert_eq!(terminal_reason_for_give_up(Some(reason), false), reason);
    }

    #[test]
    fn the_terminal_write_prefers_our_own_recorded_cause_and_nothing_else() {
        use crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON;

        // D-02. Exhaustive truth table over BOTH inputs, in the style of the module's other
        // decision functions — the guard is only worth what its table is worth.
        //
        // Column 1: the ONE preferred value. It wins on both walk shapes, because «your rule file
        // is unreadable» is true whether the walk had one server or five, and «ни один сервер не
        // ответил» would send the user to check servers that are perfectly healthy.
        for exhausted in [false, true] {
            assert_eq!(
                terminal_reason_for_give_up(Some(ROUTING_RULES_UNREADABLE_REASON), exhausted),
                ROUTING_RULES_UNREADABLE_REASON,
                "the recorded cause must survive to the terminal write (queue_exhausted={exhausted})",
            );
        }

        // WR-01 (G-03.1-7): the WinTUN adapter reason is the second preferred value. It is a
        // fixed English phrase, but unlike the core's other phrases it HAS a row in the frontend
        // map (`CORE_MESSAGE_I18N` → `errors.wintun_missing`; `adapter_reason_is_byte_identical_
        // to_the_frontend_key` holds the spelling), so it reaches the screen localized. Without
        // this a supervised adapter fault that exhausts its budget lost its diagnosis and read as
        // the generic «сервер не вернулся».
        for exhausted in [false, true] {
            assert_eq!(
                terminal_reason_for_give_up(
                    Some(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON),
                    exhausted,
                ),
                crate::lifecycle::ADAPTER_CREATION_FAILED_REASON,
                "a recorded adapter failure must survive to the terminal write \
                 (queue_exhausted={exhausted})",
            );
        }

        // Column 2: EVERYTHING else falls back to the walk-shape answer. The first rows are
        // the C++ core's own fixed English phrases, and they are the reason this allowlist is
        // narrow: `vpnEventHelpers.ts` passes unmapped values through UNCHANGED (SAFETY-03), so
        // preferring one of these would print «Authorization failed» on a Russian screen. The
        // core's phrases already have their own localisation path via CORE_MESSAGE_I18N on the
        // status they were actually raised on — they must not be re-surfaced through this seam.
        // (The adapter phrase above is the one exception, proven by its own frontend row.)
        let must_not_be_preferred = [
            None,
            Some("Authorization failed."),
            Some("VPN adapter creation failed."),
            Some("Configuration parse error. Check your config file."),
            Some("Server refused the connection"),
            Some("Failed to start VPN tunnel"),
            Some("tunnel-lost"),
            Some("internet-lost"),
            Some("sidecar-exit"),
            Some("no-internet"),
            Some("connect-timeout"),
            Some(RECONNECT_GAVE_UP_REASON),
            Some(FAILOVER_EXHAUSTED_REASON),
            Some(""),
            Some("some unrecognised failure"),
            // A near-miss on our own code: preference is EQUALITY, never a prefix or a contains.
            Some("routing-rules-unreadable-ish"),
            Some("routing-rules"),
        ];
        for recorded in must_not_be_preferred {
            assert_eq!(
                terminal_reason_for_give_up(recorded, false),
                RECONNECT_GAVE_UP_REASON,
                "a one-server walk must keep reporting «this server would not come back» for \
                 recorded={recorded:?}",
            );
            assert_eq!(
                terminal_reason_for_give_up(recorded, true),
                FAILOVER_EXHAUSTED_REASON,
                "an exhausted queue must keep reporting «none of your servers answered» for \
                 recorded={recorded:?}",
            );
        }

        // And the preference cannot silently widen: every value it DOES prefer must have a row in
        // the frontend's reason map, or it reaches a Russian screen as raw text. Asserted here as
        // the rule; the map itself is pinned on the frontend side.
        assert!(
            ROUTING_RULES_UNREADABLE_REASON.is_ascii()
                && ROUTING_RULES_UNREADABLE_REASON.contains('-')
                && !ROUTING_RULES_UNREADABLE_REASON.contains(' '),
            "a preferred value must be a kebab TOKEN, not a sentence — sentences are what the \
             core emits and what must never be preferred here",
        );
    }

    #[test]
    fn a_one_server_walk_names_what_the_server_said() {
        use crate::lifecycle::{
            AUTHORIZATION_FAILED_PHRASE, CORE_AUTH_FAILED_REASON, CORE_CERTIFICATE_FAILED_REASON,
        };
        for (recorded, shown) in [
            (AUTHORIZATION_FAILED_PHRASE, CORE_AUTH_FAILED_REASON),
            (CORE_AUTH_FAILED_REASON, CORE_AUTH_FAILED_REASON),
            (
                CORE_CERTIFICATE_FAILED_REASON,
                CORE_CERTIFICATE_FAILED_REASON,
            ),
        ] {
            assert_eq!(terminal_reason_for_give_up(Some(recorded), false), shown);
            assert_eq!(
                terminal_reason_for_give_up(Some(recorded), true),
                FAILOVER_EXHAUSTED_REASON,
                "the last server of a walk does not speak for the others"
            );
        }
    }

    /// «Авто-режим» is switched off while the second server is tried, and that one refuses the
    /// login: its word is neither shown for the lost server nor a reason to open its Kill Switch.
    #[tokio::test]
    async fn a_walk_switched_off_on_the_way_does_not_speak_for_the_lost_server() {
        use crate::lifecycle::{
            FailoverAdvance, AUTHORIZATION_FAILED_PHRASE, CORE_AUTH_FAILED_REASON,
            ROUTING_RULES_UNREADABLE_REASON,
        };
        let asked = std::cell::Cell::new(0);
        let walk = run_failover_walk(
            &[0, 1, 2],
            |_| async { SupervisorOutcome::GaveUp },
            || {
                asked.set(asked.get() + 1);
                if asked.get() == 1 {
                    FailoverAdvance::Allowed
                } else {
                    FailoverAdvance::SwitchedOff
                }
            },
        )
        .await;
        assert_eq!((walk.candidate_index, walk.queue_exhausted), (1, false));
        assert!(walk.cause_is_of_another_server());
        assert_eq!(
            walk.give_up_reason(Some(AUTHORIZATION_FAILED_PHRASE)),
            RECONNECT_GAVE_UP_REASON
        );
        let not_yet_valid = crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON;
        assert_eq!(
            walk.give_up_reason(Some(not_yet_valid)),
            RECONNECT_GAVE_UP_REASON
        );
        // What fails everywhere is told as before.
        assert_eq!(
            walk.give_up_reason(Some(ROUTING_RULES_UNREADABLE_REASON)),
            ROUTING_RULES_UNREADABLE_REASON
        );

        let alone = FailoverWalkResult {
            candidate_index: 0,
            ..walk
        };
        assert!(!alone.cause_is_of_another_server());
        assert_eq!(
            alone.give_up_reason(Some(AUTHORIZATION_FAILED_PHRASE)),
            CORE_AUTH_FAILED_REASON
        );
        assert_eq!(
            alone.give_up_reason(Some(not_yet_valid)),
            not_yet_valid,
            "the lost server said it itself"
        );
        let exhausted = FailoverWalkResult {
            queue_exhausted: true,
            ..walk
        };
        assert_eq!(exhausted.give_up_reason(Some(not_yet_valid)), not_yet_valid);
        assert_eq!(
            exhausted.give_up_reason(Some(AUTHORIZATION_FAILED_PHRASE)),
            FAILOVER_EXHAUSTED_REASON
        );
    }

    #[tokio::test]
    async fn a_pc_without_a_network_ends_the_walk_and_no_server_is_blamed() {
        let reason = crate::lifecycle::RECOVERY_TIMEOUT_REASON;
        let (result, candidates, attempts, sleeps) =
            run_core_1111_candidates(&[Some(reason), None, None]).await;
        assert_eq!(result.outcome, SupervisorOutcome::TerminalFailure);
        assert!(!result.queue_exhausted);
        assert_eq!((candidates, attempts, sleeps), (1, 1, 0));
        for exhausted in [false, true] {
            assert_eq!(terminal_reason_for_give_up(Some(reason), exhausted), reason);
        }
    }

    #[test]
    fn a_one_server_walk_that_ends_on_its_profile_names_the_profile() {
        // The spawn door records these codes and the loop stops on them (they are terminal), so
        // «this server would not come back» would send the person to a server that is fine. Each
        // has a row in the frontend reason map (`vpnEventHelpers.ts`). On an exhausted queue the
        // slot holds only the last tried candidate's cause, so the walk keeps its own answer and
        // the per-step report names the profile.
        for code in [
            crate::session_override::PROFILE_INVALID,
            crate::session_override::PROFILE_MISSING,
            crate::session_override::PROFILE_PASSWORD_MISSING,
            crate::session_override::PROFILE_ENDPOINT_CHANGED,
        ] {
            assert!(crate::lifecycle::is_terminal_reason(code), "{code}");
            assert_eq!(terminal_reason_for_give_up(Some(code), false), code);
            assert_eq!(
                terminal_reason_for_give_up(Some(code), true),
                FAILOVER_EXHAUSTED_REASON,
                "{code}"
            );
        }
        // Equality only, never a prefix.
        assert_eq!(
            terminal_reason_for_give_up(Some("profile-invalid-ish"), false),
            RECONNECT_GAVE_UP_REASON
        );
    }

    #[test]
    fn the_give_up_arm_still_lands_on_error_and_still_tears_the_sidecar_down() {
        // D-02 names the state an aborted reconnect lands in: TERMINAL `Error` carrying the code,
        // with the arm's existing teardown having run so no child keeps the WinTUN adapter and the
        // killswitch. The reason CHOICE is proven by the truth table above; this pins the two
        // facts around it, which are what make «terminal Error» a real state rather than a label.
        //
        // A source guard because the arm lives inside a spawned task that owns a live AppHandle —
        // there is no seam to call it from a unit test, and the R3 teardown it performs is exactly
        // the kind of line a later refactor drops without any test noticing.
        let source = include_str!("./connectivity.rs");
        // BUILT AT RUNTIME, and this is not style. `include_str!` embeds this very test in the
        // source it searches, so a literal needle matches ITSELF — measured: the locate-first arm
        // reported 2 hits on the first run. Assembling it here keeps the guard's subject to the
        // production arm alone. (Same trap, same fix, as `updater.rs::function_body`.)
        let needle = format!(
            "SupervisorOutcome::{}{} | SupervisorOutcome::{}{} => {{",
            "Gave", "Up", "Terminal", "Failure"
        );
        let needle = needle.as_str();
        let hits = source.matches(needle).count();
        assert_eq!(
            hits, 1,
            "cannot measure the terminal arm: {hits} matches for `{needle}`, expected exactly 1 — \
             renamed, removed or duplicated. This is a FAILURE, not a pass.",
        );
        let arm = source.split(needle).nth(1).unwrap_or("");
        let arm = &arm[..arm.find("\n            }\n").unwrap_or(arm.len())];

        assert!(
            arm.contains("walk.give_up_reason(recorded.as_deref())")
                && arm.contains("if walk.cause_is_of_another_server() {"),
            "the terminal arm must choose its code through the cause-preference function, or a \
             refusal the user was told about becomes a generic «не удалось переподключиться»",
        );
        assert!(
            arm.contains("VpnStatus::Error"),
            "the aborted reconnect must land on a NAMED terminal state, not simply stop",
        );
        assert!(
            arm.contains("teardown_session_sidecar(&app).await"),
            "the terminal arm must release the sidecar — leaving it alive fail-closes ALL traffic \
             behind a killswitch with no working tunnel until the app restarts (R3)",
        );
    }

    // ── Phase 28 (D-02 / D-05 / D-06): the failover queue walk ──────────────
    //
    // Driven by a scripted `run_one_candidate` so the whole walk runs with NO sidecar and NO
    // network — the same injected-closure technique `run_reconnect_loop` is already tested with.
    // The real A→B→C path is manual UAT.

    /// Build a scripted candidate runner plus the call log it writes into.
    fn scripted(
        outcomes: &[SupervisorOutcome],
    ) -> (Vec<SupervisorOutcome>, Rc<RefCell<Vec<usize>>>) {
        (outcomes.to_vec(), Rc::new(RefCell::new(Vec::new())))
    }

    #[tokio::test]
    async fn the_walk_advances_on_give_up_and_reports_the_candidate_that_won() {
        // The headline row: server A goes silent, A's one attempt fails, B's fails, C answers.
        // The walk must report C — the third candidate — and must have run all three in order.
        let (script, seen) = scripted(&[
            SupervisorOutcome::GaveUp,
            SupervisorOutcome::GaveUp,
            SupervisorOutcome::Recovered,
        ]);
        let log = Rc::clone(&seen);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |index| {
                log.borrow_mut().push(index);
                let outcome = script[index];
                async move { outcome }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::Recovered);
        assert_eq!(
            result.candidate_index, 2,
            "the THIRD candidate is the one that won"
        );
        assert!(
            !result.queue_exhausted,
            "a walk that recovered never exhausted the queue"
        );
        assert_eq!(
            *seen.borrow(),
            vec![0, 1, 2],
            "candidates tried in priority order"
        );
    }

    #[tokio::test]
    async fn the_walk_stops_immediately_when_the_origin_comes_back() {
        // D-02: the origin gets its one attempt FIRST. If it answers, nobody is moved to another
        // country — the walk must not touch candidate 2 at all.
        let calls = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&calls);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                *counter.borrow_mut() += 1;
                async { SupervisorOutcome::Recovered }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::Recovered);
        assert_eq!(
            result.candidate_index, 0,
            "the origin won — no failover happened"
        );
        assert_eq!(
            *calls.borrow(),
            1,
            "no further candidate may be tried after a recovery"
        );
    }

    #[tokio::test]
    async fn the_walk_stops_on_abort_and_changes_nothing() {
        // A user disconnect (or a manual reconnect that bumped the generation) mid-walk: the
        // walk is stale, so it stops where it stands, reports Aborted, and leaves the session to
        // whoever took it over. Aborted is NOT exhaustion — no terminal Error may be written.
        let calls = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&calls);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                *counter.borrow_mut() += 1;
                async { SupervisorOutcome::Aborted }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::Aborted);
        assert!(
            !result.queue_exhausted,
            "an abort must never be reported as an exhausted queue"
        );
        assert_eq!(
            *calls.borrow(),
            1,
            "the walk stopped on the aborting candidate"
        );
    }

    #[tokio::test]
    async fn a_queue_advance_re_checks_ownership_before_touching_a_different_server() {
        // T-28-07: an ADVANCE reconnects to a DIFFERENT config, which is closer to a
        // `vpn_connect` than to a retry — so ownership is re-checked on every advance, not only
        // on every attempt inside `run_reconnect_loop`. Here the first candidate gives up and the
        // advance gate refuses (a switch/disconnect landed): the walk must abort WITHOUT starting
        // candidate 2 on a session it no longer owns («застряло на Подключено» phantom class).
        let calls = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&calls);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                *counter.borrow_mut() += 1;
                async { SupervisorOutcome::GaveUp }
            },
            || crate::lifecycle::FailoverAdvance::NotOurs, // ownership lost between candidate 1 and candidate 2
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::Aborted);
        assert!(!result.queue_exhausted);
        assert_eq!(
            *calls.borrow(),
            1,
            "a stale walk must not connect to the next server"
        );
    }

    #[tokio::test]
    async fn a_walk_whose_permission_is_revoked_gives_up_on_its_server() {
        // «Авто-режим» was switched off mid-walk. Nobody else owns the session, so an `Aborted`
        // here would leave the window on «Переподключение» for ever: the walk itself has to end it,
        // on the server it was on, and that is not an exhausted queue.
        let calls = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&calls);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                *counter.borrow_mut() += 1;
                async { SupervisorOutcome::GaveUp }
            },
            || crate::lifecycle::FailoverAdvance::SwitchedOff,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::GaveUp);
        assert!(!result.queue_exhausted);
        assert_eq!(result.candidate_index, 0);
        assert_eq!(*calls.borrow(), 1);
    }

    #[test]
    fn an_aborted_supervisor_leaves_a_connect_that_followed_the_disconnect_alone() {
        for status in [
            VpnStatus::Connected,
            VpnStatus::Reconnecting,
            VpnStatus::Disconnecting,
            VpnStatus::Disconnected,
            VpnStatus::Error,
        ] {
            assert!(abort_releases_session(true, status), "{status:?}");
            assert!(!abort_releases_session(false, status), "{status:?}");
        }
        assert!(!abort_releases_session(true, VpnStatus::Connecting));
    }

    #[tokio::test]
    async fn an_aborted_walk_gives_back_the_auto_switch_stamp_of_the_candidate_it_ran() {
        // WR-05, the walk-side half. This pins the INPUT the abort arm feeds the release: which
        // candidate the walk stopped on, and therefore whose stamp is still armed.
        //
        // The scenario is the real one. Candidate #1 (the origin) gives up, so the walk advances to
        // candidate #2 and stamps `AutoSwitch` before respawning it — that respawn IS a switch. The
        // attempt on #2 is then aborted because the generation moved: a new session owns the
        // sidecar. The abort arm leaves the status and the sidecar to that session, so no terminal
        // edge ever reaches `maybe_fire` and nothing consumes the stamp. Before WR-05 it stayed
        // armed and the next TRAY connect — which stamps no origin of its own — was announced as
        // «Переключено автоматически» for a connect the person made by hand.
        let slot = std::sync::Mutex::new(crate::notify::ConnectOrigin::Manual);

        let result = run_failover_walk(
            &[0, 1, 2],
            |index| {
                // Exactly what `respawn_sidecar`'s caller does before each candidate.
                crate::notify::stamp_failover_origin_in(&slot, index);
                async move {
                    if index == 0 {
                        SupervisorOutcome::GaveUp
                    } else {
                        SupervisorOutcome::Aborted
                    }
                }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::Aborted);
        assert_eq!(
            result.candidate_index, 1,
            "the walk stopped on candidate #2 — the one whose stamp is live",
        );
        assert_eq!(
            *slot.lock().unwrap(),
            crate::notify::ConnectOrigin::AutoSwitch,
            "the walk left its stamp behind: no terminal edge spent it",
        );

        // What the `SupervisorOutcome::Aborted` arm now does, before it decides anything about the
        // status or the sidecar.
        crate::notify::release_failover_origin_in(&slot, result.candidate_index);

        assert_eq!(
            crate::notify::decide_notification(
                VpnStatus::Connecting,
                VpnStatus::Connected,
                *slot.lock().unwrap(),
                true,
                false,
                false,
            ),
            Some(crate::notify::NotifyKind::Connected),
            "the next tray connect must read «Подключено», not «Переключено автоматически»",
        );
    }

    #[tokio::test]
    async fn a_full_pass_with_no_answer_reports_an_exhausted_queue() {
        // D-05: ONE pass. Every participating server gave up → the queue is exhausted, which is a
        // DIFFERENT fact from «this one server would not come back».
        let calls = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&calls);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                *counter.borrow_mut() += 1;
                async { SupervisorOutcome::GaveUp }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::GaveUp);
        assert!(
            result.queue_exhausted,
            "all three candidates gave up → exhausted"
        );
        assert_eq!(
            *calls.borrow(),
            3,
            "exactly ONE pass — no silent second lap (D-05)"
        );
        assert_eq!(result.candidate_index, 2);
    }

    #[tokio::test]
    async fn a_single_candidate_queue_that_gives_up_is_not_an_exhausted_queue() {
        // The failover-disabled path and the internet-lost recovery path both walk a
        // one-entry queue. Their give-up must stay `reconnect-gave-up`: «this server would not
        // come back» and «none of your servers answered» must not collapse into one message.
        let result = run_failover_walk(
            &[0],
            |_index| async { SupervisorOutcome::GaveUp },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(result.outcome, SupervisorOutcome::GaveUp);
        assert!(
            !result.queue_exhausted,
            "a one-server queue gave up; it did not exhaust a list of servers",
        );
        assert_eq!(
            give_up_reason(result.queue_exhausted),
            RECONNECT_GAVE_UP_REASON
        );
    }

    #[test]
    fn the_exhausted_queue_reason_is_distinct_stable_ascii() {
        // D-09/D-29 + T-28-08: a FIXED lowercase-ASCII kebab token — never Cyrillic, never a
        // server name or a config path, localized only at the frontend presentation boundary.
        assert_eq!(FAILOVER_EXHAUSTED_REASON, "failover-exhausted");
        assert!(
            FAILOVER_EXHAUSTED_REASON.is_ascii(),
            "reason code must be ASCII"
        );
        assert!(
            !FAILOVER_EXHAUSTED_REASON
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "reason code must contain NO Cyrillic",
        );
        assert!(
            FAILOVER_EXHAUSTED_REASON
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '-'),
            "reason code must be a plain lowercase-kebab token — no digits, no server text",
        );
        // Reusing `reconnect-gave-up` is forbidden: it would make «this one server would not come
        // back» and «none of your servers answered» the same message to the user, which is the
        // exact collapse 27 D-15 is fixing on the other side of the app.
        assert_ne!(FAILOVER_EXHAUSTED_REASON, RECONNECT_GAVE_UP_REASON);
        assert_ne!(
            FAILOVER_EXHAUSTED_REASON,
            crate::lifecycle::RECOVERY_TIMEOUT_REASON
        );
        // …and it is TRANSIENT: a later attempt (or a server coming back) may succeed, so it must
        // never short-circuit a future reconnect loop.
        assert!(!crate::lifecycle::is_terminal_reason(
            FAILOVER_EXHAUSTED_REASON
        ));
    }

    #[test]
    fn the_give_up_reason_selector_separates_the_two_failures() {
        assert_eq!(give_up_reason(true), FAILOVER_EXHAUSTED_REASON);
        assert_eq!(give_up_reason(false), RECONNECT_GAVE_UP_REASON);
    }

    // ─── 28-03: the OQ-1 switch announcement ───

    fn queue_of(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn a_recovery_on_a_later_candidate_is_a_switch_to_announce() {
        // The whole point of OQ-1: Rust connected to a DIFFERENT server than the one the app's
        // pointer names. The winning path is what the window needs to adopt.
        let queue = queue_of(&["/a.toml", "/b.toml", "/c.toml"]);
        let walk = FailoverWalkResult {
            outcome: SupervisorOutcome::Recovered,
            candidate_index: 2,
            queue_exhausted: false,
        };
        assert_eq!(failover_switch_target(&walk, &queue), Some("/c.toml"));
    }

    #[test]
    fn a_recovery_on_the_origin_is_not_a_switch() {
        // A successful RETRY of the same server moved nobody. Announcing it would re-point the
        // app at the config it is already on and fire a «переключено автоматически» plate for a
        // switch that never happened.
        let queue = queue_of(&["/a.toml", "/b.toml"]);
        let walk = FailoverWalkResult {
            outcome: SupervisorOutcome::Recovered,
            candidate_index: 0,
            queue_exhausted: false,
        };
        assert_eq!(failover_switch_target(&walk, &queue), None);
    }

    #[test]
    fn a_walk_that_did_not_recover_announces_nothing() {
        // Neither an exhausted queue nor an abort leaves the user ON a server, so there is no
        // pointer to move. The exhaustion has its own terminal Error + reason code (D-05).
        let queue = queue_of(&["/a.toml", "/b.toml", "/c.toml"]);
        for outcome in [SupervisorOutcome::GaveUp, SupervisorOutcome::Aborted] {
            let walk = FailoverWalkResult {
                outcome,
                candidate_index: 2,
                queue_exhausted: outcome == SupervisorOutcome::GaveUp,
            };
            assert_eq!(
                failover_switch_target(&walk, &queue),
                None,
                "{outcome:?} must not announce a switch",
            );
        }
    }

    #[test]
    fn a_win_on_the_origin_in_another_spelling_is_not_a_switch() {
        // CR-02 belt. `failover_queue` now de-dupes on the canonical key so this queue should be
        // unreachable — but this function is the LAST gate before the app tells the user it moved
        // them. A candidate that IS the origin in a different string form must never announce a
        // switch, or the user gets a «Переключено автоматически» plate for a move that never
        // happened and the window re-adopts the config it is already on in the other spelling
        // (which then propagates back into `tt_config_path`, keeping the mismatch alive).
        let queue = queue_of(&["C:\\cfg\\A.toml", "c:/cfg/a.toml"]);
        let walk = FailoverWalkResult {
            outcome: SupervisorOutcome::Recovered,
            candidate_index: 1,
            queue_exhausted: false,
        };
        assert_eq!(failover_switch_target(&walk, &queue), None);

        // …while a genuinely different server at the same index still announces normally.
        let real = queue_of(&["C:\\cfg\\A.toml", "c:/cfg/b.toml"]);
        assert_eq!(failover_switch_target(&walk, &real), Some("c:/cfg/b.toml"));
    }

    #[test]
    fn an_index_past_the_queue_announces_nothing_instead_of_panicking() {
        // Defensive: the index and the queue arrive from two places. A mismatch must degrade to
        // «no announcement» — an out-of-bounds index in a background task would panic the walk's
        // terminal arm and the user would never learn the outcome at all.
        let queue = queue_of(&["/a.toml"]);
        let walk = FailoverWalkResult {
            outcome: SupervisorOutcome::Recovered,
            candidate_index: 7,
            queue_exhausted: false,
        };
        assert_eq!(failover_switch_target(&walk, &queue), None);
    }

    #[test]
    fn the_failover_flow_origin_is_a_stable_token_distinct_from_the_tray() {
        // The receiving side early-returns on an unrecognised origin, so this token IS the wire
        // contract; `shared/ipc/events.ts` mirrors it as a closed union. D-29: an origin token,
        // never a server name.
        assert_eq!(FAILOVER_FLOW_ORIGIN, "failover");
        assert_ne!(FAILOVER_FLOW_ORIGIN, "tray");
        assert!(
            FAILOVER_FLOW_ORIGIN
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '-'),
            "origin token must be a plain lowercase-kebab ASCII token",
        );
    }

    #[tokio::test]
    async fn the_walk_offers_no_teardown_seam_between_candidates() {
        // D-06 / T-28-05 (safety invariant): traffic stays BLOCKED for the whole sequence. The
        // sidecar is torn down exactly ONCE, at the end, never between candidates — a mid-walk
        // teardown releases the WinTUN adapter and the fail-closed killswitch with it, which is
        // precisely the leak D-06 exists to prevent.
        //
        // Modelled as the production shape: `teardowns` is bumped ONLY where the caller does it —
        // in the terminal arm AFTER the walk returns. Each candidate records the count it can see
        // when it starts, so any teardown that had leaked into the loop body would show up as a
        // non-zero observation.
        let teardowns = Rc::new(RefCell::new(0u32));
        let observed_mid_walk = Rc::new(RefCell::new(Vec::<u32>::new()));
        let seen = Rc::clone(&observed_mid_walk);
        let counter = Rc::clone(&teardowns);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |_index| {
                seen.borrow_mut().push(*counter.borrow());
                async { SupervisorOutcome::GaveUp }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;

        assert_eq!(
            *observed_mid_walk.borrow(),
            vec![0, 0, 0],
            "no candidate may start after a teardown — traffic must stay blocked mid-walk (D-06)",
        );

        // The caller's SINGLE end-of-walk teardown, on the terminal arm.
        if matches!(result.outcome, SupervisorOutcome::GaveUp) {
            *teardowns.borrow_mut() += 1;
        }
        assert_eq!(
            *teardowns.borrow(),
            1,
            "exactly one teardown across a three-candidate walk"
        );
    }

    #[tokio::test]
    async fn the_per_attempt_outcome_is_event_driven_not_clock_driven() {
        // D-03 (the landmine): the attempt ends as soon as the OUTCOME is known — it is never
        // capped by a flat per-attempt timer. Drive `try_connect` with an elapsed time PAST
        // FAST_FAIL_GRACE (so it is not a fast-fail) but well under RECONNECT_ATTEMPT_WINDOW, and
        // report SUCCESS: the loop must neither wait out the ceiling nor count that success as a
        // failure. A ceiling-driven loop would do both — which is how auto-reconnect once became
        // structurally unable to succeed on a slow-warmup protocol (3.8 F-2).
        let mid_flight = crate::lifecycle::FAST_FAIL_GRACE + Duration::from_secs(1);
        assert!(
            mid_flight < crate::lifecycle::RECONNECT_ATTEMPT_WINDOW,
            "the fixture must sit strictly between the grace and the ceiling",
        );

        let sleeps = Cell::new(0u32);
        let start = Instant::now();
        let outcome = run_reconnect_loop(
            1,
            crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            |_attempt| async move { (true, mid_flight, None) },
            || false,
            || 1,
            |_attempt| {},
            || {
                sleeps.set(sleeps.get() + 1);
                async { tokio::time::sleep(crate::lifecycle::RECONNECT_ATTEMPT_WINDOW).await }
            },
        )
        .await;
        let elapsed = start.elapsed();

        assert_eq!(
            outcome,
            SupervisorOutcome::Recovered,
            "a connect that took longer than the fast-fail grace is a SUCCESS, not a failure",
        );
        assert_eq!(
            sleeps.get(),
            0,
            "a successful attempt must not sleep at all"
        );
        assert!(
            elapsed < crate::lifecycle::RECONNECT_ATTEMPT_WINDOW,
            "the outcome is decided by the event, never by the ceiling (elapsed={elapsed:?})",
        );
    }

    #[test]
    fn terminal_error_uses_reason_code_not_cyrillic() {
        // CLAUDE.md i18n rule + D-09/D-29: the give-up Error value is the STABLE ASCII
        // reason code — no Cyrillic, no user-facing display string, not interpolated
        // from config / sidecar text.
        let reason = RECONNECT_GAVE_UP_REASON;
        assert_eq!(reason, "reconnect-gave-up");
        assert!(reason.is_ascii(), "reason code must be ASCII");
        assert!(
            !reason
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "reason code must contain NO Cyrillic",
        );
    }

    /// The body of the production `respawn_and_wait`, cut from this very file. The needle is built
    /// at runtime because `include_str!` embeds this test too, and a literal needle would match
    /// itself (same trap as the terminal-arm guard above).
    fn respawn_and_wait_source() -> String {
        // Normalised so the guard reads the same on a CRLF checkout and on LF.
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "async fn", "respawn_and_wait");
        assert_eq!(
            source.matches(head.as_str()).count(),
            1,
            "cannot measure respawn_and_wait: renamed, removed or duplicated. This is a FAILURE, not a pass.",
        );
        let from_head = source.split(head.as_str()).nth(1).unwrap_or("");
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn respawn_and_wait_takes_the_step_protocol_and_the_first_answer_limit() {
        let body = respawn_and_wait_source();
        let signature = &body[..body.find(") -> bool").expect("return type")];
        assert!(
            signature.contains("protocol: crate::lifecycle::StepProtocol"),
            "{signature}"
        );
        assert!(signature.contains("limit: Option<Duration>"), "{signature}");
        assert!(
            !body.contains("StepProtocol::Profile"),
            "the step's protocol is forwarded, never a fixed Profile (36-08 left that for this plan)",
        );
    }

    #[test]
    fn the_five_second_verdict_runs_only_for_a_step_with_a_limit() {
        // D-06: a manual connect and the reconnect loop never use the 5 s rule; they reach
        // respawn_and_wait with `limit == None`.
        let body = respawn_and_wait_source();
        let call = format!("{}(", "first_answer_verdict");
        assert_eq!(
            body.matches(call.as_str()).count(),
            1,
            "exactly one verdict call"
        );
        let before_call = &body[..body.find(call.as_str()).unwrap()];
        let branch = before_call
            .rfind("if let Some(limit) = limit")
            .expect("a branch on the limit");
        assert!(
            !before_call[branch..].contains("\n        }\n"),
            "the verdict call must sit inside the branch on `limit` being Some",
        );
    }

    #[test]
    fn a_dead_child_sleeps_the_reconnect_interval_only_without_a_limit() {
        // FAIL-07: a walk step with a limit returns at once; the reconnect loop keeps the spacing
        // that lets a rebooting server come back (R2-5).
        let body = respawn_and_wait_source();
        let sleep = body
            .find("tokio::time::sleep(crate::lifecycle::RECONNECT_INTERVAL)")
            .expect("the dead-child spacing is still there");
        let guard = body[..sleep]
            .rfind("if limit.is_none()")
            .expect("the spacing is conditional");
        assert!(
            !body[guard..sleep].contains("return false"),
            "the sleep must sit directly under the `limit.is_none()` condition",
        );
    }

    // -- Walk plan consumption (plan 36-09, Task 2) --

    #[test]
    fn step_progress_names_the_steps_own_position_and_total() {
        use crate::lifecycle::StepLabel;
        assert_eq!(
            step_progress(
                &StepLabel::Candidate {
                    position: 2,
                    total: 5
                },
                1,
                1
            ),
            (2, 5, true)
        );
        assert_eq!(step_progress(&StepLabel::Origin, 3, 10), (3, 10, false));
        assert_eq!(step_progress(&StepLabel::Http2Origin, 1, 1), (1, 1, true));
        assert_eq!(
            step_progress(&StepLabel::AnsweringOrigin, 1, 1),
            (1, 1, true)
        );
    }

    #[test]
    fn only_a_profile_that_names_http3_makes_the_origin_an_http3_one() {
        use crate::session_override::{ProfileProtocol, SessionFacts};
        let facts = |protocol| SessionFacts {
            profile: crate::session_override::ProfileValues {
                killswitch: false,
                lan_allowed: false,
                protocol,
            },
            killswitch: false,
            protocol,
            lan_allowed: false,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: false,
        };
        assert!(origin_is_http3(Some(&facts(ProfileProtocol::Http3))));
        for other in [
            ProfileProtocol::Http2,
            ProfileProtocol::Auto,
            ProfileProtocol::Other,
        ] {
            assert!(!origin_is_http3(Some(&facts(other))), "{other:?}");
        }
        assert!(
            !origin_is_http3(None),
            "unknown facts never earn the HTTP/2 step"
        );
    }

    #[test]
    fn a_broken_profile_is_skipped_only_for_a_step_that_would_respawn_past_the_origin() {
        use crate::lifecycle::{walk_plan, WalkKind};
        let plan = walk_plan(WalkKind::ServerDrop, 3, false);
        let broken = || Err("profile-missing");
        assert_eq!(
            skip_code_for_step(1, &plan[1], broken),
            Some("profile-missing")
        );
        assert_eq!(
            skip_code_for_step(2, &plan[2], || Err("profile-invalid")),
            Some("profile-invalid")
        );
        // The origin is the live session's own profile: never prechecked.
        assert_eq!(skip_code_for_step(0, &plan[0], broken), None);
        // A step with no attempts never respawns, so there is nothing to protect.
        let mut idle = plan[1];
        idle.attempts = 0;
        assert_eq!(skip_code_for_step(1, &idle, broken), None);
        // A healthy profile is not skipped.
        assert_eq!(skip_code_for_step(1, &plan[1], || Ok(())), None);
    }

    #[tokio::test]
    async fn a_candidate_with_a_broken_profile_ends_gave_up_with_no_respawn_and_the_walk_advances()
    {
        use crate::lifecycle::{walk_plan, WalkKind};
        let plan = walk_plan(WalkKind::ServerDrop, 3, false);
        let respawns = Rc::new(RefCell::new(0u32));
        let counter = Rc::clone(&respawns);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |index| {
                let step = plan[index];
                let counter = Rc::clone(&counter);
                async move {
                    if step.attempts == 0
                        || skip_code_for_step(index, &step, || Err("profile-missing")).is_some()
                    {
                        return SupervisorOutcome::GaveUp;
                    }
                    *counter.borrow_mut() += 1;
                    SupervisorOutcome::Recovered
                }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;
        assert_eq!(
            *respawns.borrow(),
            0,
            "a skipped candidate spawns nothing and spends no time"
        );
        assert_eq!(result.outcome, SupervisorOutcome::GaveUp);
        assert!(
            result.queue_exhausted,
            "the walk advanced through every skipped candidate"
        );
    }

    #[test]
    fn the_supervisor_runs_on_the_walk_plan_and_the_precheck() {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub fn", "start_reconnect_supervisor");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("the supervisor exists");
        let body = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        for needle in [
            "crate::lifecycle::walk_plan(",
            "step_progress(",
            "skip_code_for_step(",
            "step.first_answer_limit",
            "attempt_protocol(",
        ] {
            assert!(body.contains(needle), "the supervisor must use `{needle}`");
        }
        let old_label = format!("{} {}", "let walking = queue.len() > 1", "&& index > 0");
        assert!(
            !body.contains(old_label.as_str()),
            "labels come from the plan now"
        );
    }

    // -- HTTP/2 recovery (plan 36-10, Task 1) --

    /// The body of the production supervisor, cut from this very file.
    fn supervisor_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub fn", "start_reconnect_supervisor");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("the supervisor exists");
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_supervisor_pins_http2_after_an_http2_recovery_and_says_why() {
        let body = supervisor_source();
        // The log sentence is split so this file holds it exactly once (the acceptance grep).
        let log_line = format!("{} {}", "reconnected over HTTP/2", "after HTTP/3 failed");
        assert!(
            body.contains("record_recovery_protocol("),
            "the supervisor applies the recovery pin after the walk"
        );
        let source = include_str!("./connectivity.rs")
            .lines()
            .collect::<Vec<_>>()
            .join("\n");
        let head = format!("{} {}(", "fn", "record_recovery_protocol");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("the pin helper exists");
        let helper = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        for needle in [
            "overrides_after_recovery(",
            "session_note_text(",
            log_line.as_str(),
            "get_locale(",
        ] {
            assert!(
                helper.contains(needle),
                "the pin helper must use `{needle}`"
            );
        }
    }

    #[test]
    fn the_progress_event_carries_the_http2_flag_of_the_attempt() {
        let body = supervisor_source();
        let call = body
            .find("set_vpn_status_reconnecting_attempt(")
            .expect("the per-attempt status write");
        let args = &body[call..call + body[call..].find(");").expect("end of the call")];
        assert!(
            args.contains("http2_retry"),
            "the call must pass the attempt's flag: {args}"
        );
    }

    // -- Protocol alternation (plan 36-10, Task 2) --

    fn alternating_step() -> crate::lifecycle::WalkStep {
        use crate::lifecycle::{walk_plan, WalkKind};
        walk_plan(WalkKind::ServerDrop, 1, true)[0]
    }

    #[test]
    fn a_single_server_step_alternates_starting_with_the_profile_protocol() {
        use crate::lifecycle::StepProtocol;
        let step = alternating_step();
        assert!(step.alternate_protocols);
        assert_eq!(attempt_protocol(&step, 1, false), StepProtocol::Profile);
        assert_eq!(attempt_protocol(&step, 2, false), StepProtocol::Http2);
        assert_eq!(attempt_protocol(&step, 3, false), StepProtocol::Profile);
    }

    #[test]
    fn a_pinned_server_stops_alternating() {
        let step = alternating_step();
        for attempt in 1..=4 {
            assert_eq!(
                attempt_protocol(&step, attempt, true),
                step.protocol,
                "attempt {attempt}"
            );
        }
    }

    #[test]
    fn a_step_that_does_not_alternate_keeps_its_own_protocol() {
        use crate::lifecycle::{walk_plan, StepProtocol, WalkKind};
        let plain = walk_plan(WalkKind::ServerDrop, 1, false)[0];
        let crash = walk_plan(WalkKind::LocalProcessDeath, 1, true)[0];
        let walk_origin = walk_plan(WalkKind::ServerDrop, 3, true)[0];
        for step in [plain, crash, walk_origin] {
            assert!(!step.alternate_protocols);
            for attempt in 1..=4 {
                assert_eq!(attempt_protocol(&step, attempt, false), step.protocol);
            }
        }
        assert_eq!(
            attempt_protocol(&walk_origin, 1, false),
            StepProtocol::Http2
        );
    }

    #[test]
    fn only_a_tunnel_loss_is_a_server_drop() {
        use crate::lifecycle::WalkKind;
        assert_eq!(kind_for_drop(TUNNEL_LOST_REASON), WalkKind::ServerDrop);
        assert_eq!(
            kind_for_drop(INTERNET_LOST_REASON),
            WalkKind::LocalProcessDeath
        );
    }

    #[test]
    fn only_a_real_answer_of_the_lost_server_turns_the_drop_into_a_session_loss() {
        use crate::commands::ping::PingResult;
        use crate::lifecycle::WalkKind;
        assert_eq!(
            kind_after_answer(WalkKind::ServerDrop, &PingResult::Ok { ms: 70 }),
            WalkKind::SessionLoss
        );
        for silent in [PingResult::Unreachable, PingResult::NoData] {
            assert_eq!(
                kind_after_answer(WalkKind::ServerDrop, &silent),
                WalkKind::ServerDrop,
                "{silent:?}"
            );
        }
        assert!(lost_server_answer_line(&PingResult::Ok { ms: 70 }).contains("(70 ms)"));
    }

    #[test]
    fn the_walk_asks_the_lost_server_before_it_is_planned_and_does_not_look_connected_meanwhile() {
        let body = supervisor_source();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` is in the supervisor"))
        };
        let hold = at("set_notify_hold(&app, true)");
        let status = at("VpnStatus::Reconnecting");
        let answer = at("kind_after_answer(");
        let plan = at("walk_plan(");
        assert!(hold < status, "the plate of this status is held");
        assert!(status < answer, "the status is written before the wait");
        assert!(answer < plan, "the plan follows the answer");
    }

    #[test]
    fn the_supervisor_counts_the_run_before_anything_and_waits_before_the_first_attempt() {
        let body = supervisor_source();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` is in the supervisor"))
        };
        let read = at("own_tunnel_in_octets(");
        let count = at("note_run_lost(");
        let answer = at("kind_after_answer(");
        let status = at("set_vpn_status_reconnect_pause(");
        let wait = at("wait_before_reconnect(");
        let walk = at("run_failover_walk(");
        assert!(
            read < count && count < answer,
            "the count decides who is asked"
        );
        assert!(
            answer < status && status < wait,
            "the user reads why nothing happens"
        );
        assert!(wait < walk, "no core is replaced during the pause");
        let mode = body[wait..].find("!crate::app_settings::get_failover_settings().enabled");
        let order = at("walk_order(kind, queue.len())");
        assert!(
            mode.is_some_and(|mode| wait + mode < order),
            "«Авто-режим» may go off during the pause"
        );
        let pause = &body[status..walk];
        for reason in [
            "gen_arc.load(Ordering::SeqCst) != generation",
            "user_disconnect_requested_arc.load(",
            "disc_arc",
            "sidecar_child",
            "physical_network()",
        ] {
            assert!(pause.contains(reason), "`{reason}` ends the pause");
        }
        let code = pause.lines().filter(|l| !l.trim_start().starts_with("//"));
        let kept: String = code.flat_map(str::split_whitespace).collect();
        assert!(
            kept.contains(
                "keep_self_recovered_core(&app);ifholds_core(&app){\
                 end_unstarted_walk(&app,generation);drop(guard);\
                 recover_unseen_core_end(&app,generation);return;}"
            ),
            "a core that is back is not replaced, unless it has died meanwhile"
        );
    }

    #[tokio::test]
    async fn a_pause_ends_as_soon_as_there_is_no_reason_for_it() {
        let started = Instant::now();
        let polls = std::cell::Cell::new(0);
        let gone = || {
            polls.set(polls.get() + 1);
            (polls.get() == 2).then_some("the lost core has exited")
        };
        let never = || async { panic!("nobody is asked about a core that is not back") };
        let end = wait_before_reconnect(Duration::from_secs(60), gone, || None, never).await;
        assert_eq!(end, PauseEnd::Cut("the lost core has exited"));
        assert!(started.elapsed() < Duration::from_secs(10));

        let short = PAUSE_POLL_INTERVAL + Duration::from_millis(100);
        let started = Instant::now();
        let end = wait_before_reconnect(short, || None, || None, never).await;
        assert_eq!(end, PauseEnd::Over);
        assert!(started.elapsed() >= short, "the whole pause");
    }

    #[test]
    fn a_core_whose_tunnel_broke_often_has_to_hold_longer() {
        for (pause, hold) in [(10, 10), (30, 10), (90, 30), (180, 60)] {
            let secs = Duration::from_secs;
            assert_eq!(core_back_hold(secs(pause)), secs(hold), "{pause}");
        }
    }

    #[tokio::test]
    async fn a_core_that_is_back_and_carries_traffic_ends_the_pause() {
        let long = Duration::from_secs(60);
        let short = PAUSE_POLL_INTERVAL * 3;
        let now = Instant::now();
        let held = now.checked_sub(core_back_hold(long)).expect("in the past");
        let asked = std::cell::Cell::new(0);
        let answer = |passes: bool| {
            let asked = &asked;
            move || {
                asked.set(asked.get() + 1);
                async move { passes }
            }
        };

        let end = wait_before_reconnect(long, || None, || Some(held), answer(true)).await;
        assert_eq!((end, asked.take()), (PauseEnd::CoreIsBack, 1));

        // Connected, and nothing comes through: asked once, and the pause goes on.
        let end = wait_before_reconnect(short, || None, || Some(held), answer(false)).await;
        assert_eq!((end, asked.take()), (PauseEnd::Over, 1));

        // Back for a moment only: asked at the end, when a new core would take its place.
        let started = Instant::now();
        let end = wait_before_reconnect(short, || None, || Some(now), answer(true)).await;
        assert_eq!((end, asked.take()), (PauseEnd::CoreIsBack, 1));
        assert!(started.elapsed() >= short);

        // The user disconnected while the question was on its way.
        let over = || (asked.get() == 1).then_some("the session is no longer ours");
        let end = wait_before_reconnect(long, over, || Some(held), answer(true)).await;
        assert_eq!(end, PauseEnd::Cut("the session is no longer ours"));
        asked.take();

        // It broke again while the question was on its way.
        let back = || (asked.get() == 0).then_some(held);
        let end = wait_before_reconnect(short, || None, back, answer(true)).await;
        assert_eq!((end, asked.take()), (PauseEnd::Over, 1));
    }

    #[test]
    fn the_handoff_classifies_the_drop_and_the_sidecar_exit_stays_a_local_death() {
        let source = include_str!("./connectivity.rs")
            .lines()
            .collect::<Vec<_>>()
            .join("\n");
        let head = format!("{} {}(", "fn", "declare_offline_and_handoff");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("the handoff exists");
        let body = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        assert!(
            body.contains("kind_for_drop(reason_code)"),
            "the drop reason decides the walk kind"
        );
        let fixed = format!("{}::{}", "WalkKind", "ServerDrop");
        assert!(
            !body.contains(fixed.as_str()),
            "no fixed ServerDrop any more"
        );

        let sidecar = include_str!("./sidecar.rs");
        let call = sidecar
            .find("start_reconnect_supervisor(")
            .expect("the Terminated arm hands off");
        let args = &sidecar[call..call + sidecar[call..].find(");").expect("end of the call")];
        assert!(args.contains("WalkKind::LocalProcessDeath"), "{args}");
    }

    // -- Kill Switch kept for the whole walk (plan 36-11, Task 1) --

    fn landed_facts(forced: bool) -> crate::session_override::SessionFacts {
        crate::session_override::SessionFacts {
            profile: crate::session_override::ProfileValues {
                killswitch: true,
                lan_allowed: false,
                protocol: crate::session_override::ProfileProtocol::Auto,
            },
            killswitch: true,
            protocol: crate::session_override::ProfileProtocol::Auto,
            lan_allowed: false,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: forced,
        }
    }

    #[test]
    fn only_a_landing_on_another_server_with_a_forced_kill_switch_is_announced() {
        assert!(landed_with_kept_killswitch(Some(&landed_facts(true)), 1));
        assert!(landed_with_kept_killswitch(Some(&landed_facts(true)), 3));
        assert!(
            !landed_with_kept_killswitch(Some(&landed_facts(true)), 0),
            "the lost server itself"
        );
        assert!(
            !landed_with_kept_killswitch(Some(&landed_facts(false)), 2),
            "its own setting was on"
        );
        assert!(
            !landed_with_kept_killswitch(None, 2),
            "unknown facts announce nothing"
        );
    }

    #[test]
    fn the_walk_start_records_the_lost_sessions_kill_switch_before_the_first_candidate() {
        let body = supervisor_source();
        let start = body
            .find("walk_start_overrides(")
            .expect("the walk start forces the lost Kill Switch");
        let first_candidate = body.find("run_failover_walk(").expect("the walk runs");
        assert!(
            start < first_candidate,
            "the force is recorded once, before any candidate (E-06)"
        );
        assert!(
            body.contains("lost_session_facts("),
            "the facts fall back to the origin profile"
        );
    }

    #[test]
    fn the_recovered_branch_announces_a_kept_kill_switch_in_both_logs() {
        let body = supervisor_source();
        let recovered = body
            .find("SupervisorOutcome::Recovered =>")
            .expect("the recovered branch");
        let branch = &body[recovered..];
        let branch = &branch[..branch
            .find("SupervisorOutcome::Aborted =>")
            .expect("the aborted branch")];
        for needle in [
            "landed_with_kept_killswitch(",
            "SessionNote::KillswitchKept",
            "session_note_text(",
            "\"vpn-log\"",
        ] {
            assert!(
                branch.contains(needle),
                "the recovered branch must use `{needle}`"
            );
        }
    }

    // -- One plate per walk and name-free walk logs (plan 36-11, Task 2) --

    #[test]
    fn only_an_exhausted_walk_leaves_the_all_failed_note() {
        use crate::notify::PlateNote;
        assert_eq!(
            terminal_plate_notes(true),
            vec![PlateNote::FailoverExhausted]
        );
        assert!(
            terminal_plate_notes(false).is_empty(),
            "a one-server give-up keeps its plate"
        );
    }

    #[test]
    fn the_supervisor_raises_the_hold_at_a_real_walk_and_drops_it_when_the_walk_ends() {
        let body = supervisor_source();
        let raise = body
            .find("set_notify_hold(&app, true)")
            .expect("the hold is raised");
        let first_candidate = body.find("run_failover_walk(").expect("the walk runs");
        assert!(
            raise < first_candidate,
            "the hold is up before the first candidate spawns"
        );
        let drop = body
            .find("set_notify_hold(&app, false)")
            .expect("the hold is dropped");
        let after_walk = body
            .find("let outcome = walk.outcome;")
            .expect("the walk result is read");
        let terminal = body
            .find(&format!("SupervisorOutcome::{}{} | ", "Gave", "Up"))
            .expect("the terminal arm");
        assert!(
            drop > first_candidate && drop < after_walk + 400,
            "the hold ends with the walk"
        );
        assert!(
            drop < terminal,
            "the hold is down before the terminal Error is written, so that plate is not held"
        );
        let walk_start = body
            .find("walk_start_overrides(")
            .expect("the walk start block");
        assert!(
            walk_start < raise && body[walk_start..raise].find("queue.len() > 1").is_none(),
            "the hold is raised in the same real-walk block that records the overrides"
        );
    }

    #[test]
    fn the_terminal_arm_leaves_the_all_failed_note_before_it_writes_the_error() {
        // Normalised and escaped: rustc reads a raw line break inside a literal as LF while
        // include_str! keeps a CRLF checkout's CRLF, so a raw-newline needle never matches there.
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let needle = format!(
            "SupervisorOutcome::{}{} | SupervisorOutcome::{}{} => {{",
            "Gave", "Up", "Terminal", "Failure"
        );
        let arm = source
            .split(needle.as_str())
            .nth(1)
            .expect("the terminal arm");
        let arm = &arm[..arm.find("\n            }\n").unwrap_or(arm.len())];
        let note = arm
            .find("terminal_plate_notes(")
            .expect("the arm leaves the note");
        let write = arm
            .find("VpnStatus::Error")
            .expect("the arm writes the Error");
        assert!(
            note < write,
            "the note is pending before the Error edge reads it"
        );
    }

    #[test]
    fn no_walk_log_line_or_marker_names_a_server() {
        // E-16 / D-29: the display name reaches the screen only through the progress event.
        let body = supervisor_source();
        for forbidden in ["{name}", "{candidate_name", "candidate_name.as_deref()"] {
            assert!(
                !body.contains(forbidden),
                "the supervisor must not interpolate a server name into a log line or marker: `{forbidden}`"
            );
        }
        let marker = body
            .find("failover candidate {shown}/{total}")
            .expect("the walk marker exists");
        let line = &body[marker..marker + body[marker..].find('\n').unwrap()];
        assert!(line.contains("\"") && !line.contains("->"), "{line}");
        assert!(
            body.contains("candidate_name.clone()"),
            "the name still reaches the progress event"
        );
    }

    // -- Walk report (plan 36-12, Task 1) --

    #[tokio::test]
    async fn a_server_that_broke_again_and_again_is_the_last_one_and_not_a_switch() {
        use crate::lifecycle::FailoverAdvance;
        let order = crate::lifecycle::walk_order(crate::lifecycle::WalkKind::RepeatedLoss, 3);
        let queue = ["a", "b", "c"].map(str::to_string);
        for (outcome, exhausted) in [
            (SupervisorOutcome::Recovered, false),
            (SupervisorOutcome::GaveUp, true),
        ] {
            let seen = RefCell::new(Vec::new());
            let asked = Cell::new(0);
            let walk = run_failover_walk(
                &order,
                |index| {
                    seen.borrow_mut().push(index);
                    let origin = index == 0;
                    async move {
                        if origin {
                            outcome
                        } else {
                            SupervisorOutcome::GaveUp
                        }
                    }
                },
                || {
                    asked.set(asked.get() + 1);
                    FailoverAdvance::Allowed
                },
            )
            .await;
            assert_eq!(*seen.borrow(), [1, 2, 0]);
            assert_eq!(asked.get(), 3, "the first step goes to another server too");
            assert_eq!((walk.outcome, walk.candidate_index), (outcome, 0));
            assert_eq!(walk.queue_exhausted, exhausted);
            assert_eq!(failover_switch_target(&walk, &queue), None);
        }
        // «Авто-режим» goes off during the walk: the server left out is not tried, the lost one is.
        let seen = RefCell::new(Vec::new());
        let walk = run_failover_walk(
            &order,
            |index| {
                seen.borrow_mut().push(index);
                async { SupervisorOutcome::GaveUp }
            },
            || match seen.borrow().len() {
                0 => FailoverAdvance::Allowed,
                _ => FailoverAdvance::SwitchedOff,
            },
        )
        .await;
        assert_eq!(*seen.borrow(), [1, 0]);
        assert_eq!(walk.outcome, SupervisorOutcome::GaveUp);
        assert!(!walk.queue_exhausted, "not all of them were tried");
        // Refused at once: nothing was started, so there is no stamp to take back.
        let walk = run_failover_walk(
            &order,
            |_| async { panic!("nobody is tried") },
            || FailoverAdvance::NotOurs,
        )
        .await;
        assert_eq!(walk.outcome, SupervisorOutcome::Aborted);
        assert_eq!(walk.candidate_index, 0);
    }

    #[tokio::test]
    async fn a_recovery_on_the_last_candidate_is_not_an_exhausted_queue() {
        // FAIL-05: «could not connect» only after the LAST planned step failed.
        let (script, seen) = scripted(&[
            SupervisorOutcome::GaveUp,
            SupervisorOutcome::GaveUp,
            SupervisorOutcome::Recovered,
        ]);
        let log = Rc::clone(&seen);
        let result = run_failover_walk(
            &[0, 1, 2],
            move |index| {
                log.borrow_mut().push(index);
                let outcome = script[index];
                async move { outcome }
            },
            || crate::lifecycle::FailoverAdvance::Allowed,
        )
        .await;
        assert_eq!(result.candidate_index, 2, "the walk reached its last step");
        assert_eq!(result.outcome, SupervisorOutcome::Recovered);
        assert!(
            !result.queue_exhausted,
            "a recovery on the last step is not an exhaustion"
        );
        assert_eq!(*seen.borrow(), vec![0, 1, 2]);
    }

    #[test]
    fn a_server_is_found_in_the_manifest_by_its_canonical_path_key() {
        let entries = [
            ("id-a", "C:\\Data\\configs\\A.toml"),
            ("id-b", "C:/Data/configs/b.toml"),
        ];
        assert_eq!(
            find_config_id(entries, "c:/data/configs/a.toml").as_deref(),
            Some("id-a")
        );
        assert_eq!(
            find_config_id(entries, "\\\\?\\C:\\Data\\configs\\B.toml").as_deref(),
            Some("id-b")
        );
        assert_eq!(find_config_id(entries, "C:/Data/configs/gone.toml"), None);
        assert_eq!(find_config_id([], "C:/Data/configs/a.toml"), None);
    }

    /// The body of one production function, cut from this very file.
    fn function_source(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn every_failed_attempt_records_why_and_each_attempt_starts_clean() {
        let body = function_source(&format!("{} {}(", "async fn", "respawn_and_wait"));
        let first_wait = body.find("let deadline").expect("the wait loop");
        let cleared = body
            .find("record_attempt_failure(app, None)")
            .expect("the attempt clears its failure slot");
        assert!(
            cleared < first_wait,
            "the slot is cleared on entry, before any outcome can be written"
        );
        for code in [
            "ATTEMPT_NO_ANSWER",
            "ATTEMPT_CORE_EXITED",
            "ATTEMPT_SPAWN_FAILED",
            "ATTEMPT_TERMINAL_STATUS",
            "ATTEMPT_NO_TRAFFIC",
        ] {
            assert!(body.contains(code), "respawn_and_wait must record `{code}`");
        }
    }

    #[test]
    fn the_supervisor_opens_fills_and_closes_the_report_before_the_terminal_write() {
        let body = supervisor_source();
        let begin = body
            .find("begin_walk_report(")
            .expect("the real walk opens a report");
        let first_candidate = body.find("run_failover_walk(").expect("the walk runs");
        assert!(
            begin < first_candidate,
            "the report exists before the first candidate runs"
        );
        let steps = body
            .find("record_walk_step(")
            .expect("each tried step is recorded");
        assert!(
            steps > first_candidate,
            "steps are recorded by the candidates of the walk"
        );
        assert!(
            body.contains("walk_step_reason("),
            "the reason code comes from the one mapper"
        );
        let close = body
            .find("close_walk_report(")
            .expect("the walk closes its report");
        let terminal = body
            .find(&format!("SupervisorOutcome::{}{} | ", "Gave", "Up"))
            .expect("the terminal arm");
        assert!(
            close > first_candidate && close < terminal,
            "the report is complete before the terminal Error tells the screen to ask for it"
        );
        assert!(
            body.contains("walk.queue_exhausted"),
            "exhaustion is the walk's own verdict, not a recount"
        );
    }

    #[test]
    fn a_skipped_profile_is_recorded_with_its_precheck_code() {
        let body = supervisor_source();
        let skip = body.find("skip_code_for_step(").expect("the E-07 precheck");
        let skipped_block = &body[skip..skip
            + body[skip..]
                .find("return SupervisorOutcome::GaveUp")
                .unwrap()];
        assert!(
            skipped_block.contains("record_walk_step(") && skipped_block.contains("Some(code)"),
            "a skip is a tried step with its precheck code: {skipped_block}"
        );
    }

    #[test]
    fn only_a_step_with_attempts_that_did_not_recover_is_recorded_by_the_candidate() {
        let body = supervisor_source();
        assert!(
            body.contains("step.attempts > 0"),
            "a step with no attempts tried nobody and is not reported"
        );
        // Whitespace removed, so the needle matches however rustfmt wraps the `matches!` call.
        let squashed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            squashed.contains("SupervisorOutcome::Recovered|SupervisorOutcome::Aborted)"),
            "a recovered or aborted step is not a failure of its server"
        );
    }

    #[test]
    fn the_report_command_and_its_log_line_carry_no_path_and_no_name() {
        let command = function_source(&format!("{} {}(", "pub fn", "get_failover_walk_report"));
        assert!(command.contains("walk_report"), "{command}");
        assert!(
            command.contains("WalkReportPayload"),
            "the payload type has no path field: {command}"
        );
        assert!(
            !command.contains("origin_path"),
            "the origin path stays inside Rust (E-16): {command}"
        );
        let finish = function_source(&format!("{} {}(", "fn", "log_walk_report"));
        assert!(
            finish.contains("walk report: {steps} step(s), exhausted={exhausted}"),
            "{finish}"
        );
        for forbidden in ["origin_path", "config_id", "reason"] {
            assert!(
                !finish.contains(forbidden),
                "the log line carries counts only: {finish}"
            );
        }
    }

    #[test]
    fn the_report_commands_are_registered_with_the_window() {
        let lib = include_str!("./lib.rs");
        assert!(lib.contains("connectivity::get_failover_walk_report"));
    }

    // -- Retry (plan 36-12, Task 2) --

    fn exhausted_report() -> crate::session_override::WalkReport {
        crate::session_override::WalkReport {
            exhausted: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_settled_session_with_an_exhausted_report_may_retry() {
        let report = exhausted_report();
        for status in [VpnStatus::Error, VpnStatus::Disconnected] {
            assert_eq!(
                retry_decision(status, false, Some(&report)),
                Ok(()),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_live_session_or_a_supervisor_refuses_the_retry() {
        let report = exhausted_report();
        for status in [
            VpnStatus::Connecting,
            VpnStatus::Connected,
            VpnStatus::Reconnecting,
            VpnStatus::Recovering,
            VpnStatus::Disconnecting,
        ] {
            assert_eq!(
                retry_decision(status, false, Some(&report)),
                Err(RETRY_SESSION_LIVE),
                "{status:?}"
            );
            assert_eq!(
                retry_decision(status, false, None),
                Err(RETRY_SESSION_LIVE),
                "a live session is refused before the report is asked about: {status:?}"
            );
        }
        for status in [VpnStatus::Error, VpnStatus::Disconnected] {
            assert_eq!(
                retry_decision(status, true, Some(&report)),
                Err(RETRY_SESSION_LIVE),
                "a supervisor owns recovery: {status:?}"
            );
        }
    }

    #[test]
    fn a_retry_needs_an_exhausted_report() {
        let not_exhausted = crate::session_override::WalkReport::default();
        for status in [VpnStatus::Error, VpnStatus::Disconnected] {
            assert_eq!(
                retry_decision(status, false, None),
                Err(RETRY_NOT_AVAILABLE)
            );
            assert_eq!(
                retry_decision(status, false, Some(&not_exhausted)),
                Err(RETRY_NOT_AVAILABLE)
            );
        }
    }

    #[test]
    fn the_retry_codes_are_the_wire_words_the_screen_matches() {
        assert_eq!(RETRY_SESSION_LIVE, "RETRY_SESSION_LIVE");
        assert_eq!(RETRY_NOT_AVAILABLE, "RETRY_NOT_AVAILABLE");
    }

    #[test]
    fn the_retry_is_a_new_session_started_under_the_lifecycle_lock() {
        let body = function_source(&format!("{} {}(", "pub async fn", "retry_failover_walk"));
        let lock = body
            .find("lifecycle_flow")
            .expect("the check and the start share the lifecycle lock");
        let decision = body
            .find("retry_decision(")
            .expect("the decision is the pure function");
        let bump = body
            .find("connection_generation.fetch_add(1")
            .expect("a retry is a new session");
        let start = body
            .find("start_reconnect_supervisor(")
            .expect("the retry starts a walk");
        assert!(
            lock < decision && decision < bump && bump < start,
            "lock, then decision, then bump, then start"
        );
        for needle in [
            "fetch_add(1",
            "WalkKind::Retry",
            "build_failover_queue(TUNNEL_LOST_REASON",
            "retry_overrides(",
            "user_disconnect_requested",
            "disconnecting",
            "walk_report",
        ] {
            assert!(body.contains(needle), "the retry must use `{needle}`");
        }
        assert!(
            body.contains("[failover] retry requested"),
            "the retry says so in the log, with counts only"
        );
        for forbidden in ["origin_path}", "{queue", "config_id"] {
            assert!(
                !body.contains(forbidden),
                "no path or name in the retry log: `{forbidden}`"
            );
        }
    }

    #[test]
    fn the_retried_walk_keeps_the_overrides_the_retry_set_from_its_report() {
        let body = supervisor_source();
        let guard = body
            .find("kind != crate::lifecycle::WalkKind::Retry")
            .expect("the walk start leaves a retry's overrides alone (D-10)");
        let start = body
            .find("walk_start_overrides(")
            .expect("a plain walk still forces the lost Kill Switch");
        assert!(
            guard < start,
            "the Retry guard wraps the walk-start overrides"
        );
        assert!(
            body.contains("begin_walk_report("),
            "a retried walk records its own report"
        );
        assert!(
            body.contains("set_notify_hold(&app, true)"),
            "a retried walk still holds its plates"
        );
    }

    #[test]
    fn the_walk_start_proves_the_session_is_still_ours_under_the_lock_that_it_writes_under() {
        // WR-04: the overrides and the report are written only after the ownership check was
        // repeated while holding `session_context`; a manual connect that landed between the
        // first check and the write must not receive the walk's forced values.
        let body = supervisor_source();
        let start = body
            .find("walk_start_overrides(")
            .expect("the walk start block");
        let before = &body[..start];
        let lock = before
            .rfind(".session_context")
            .expect("the walk start takes session_context");
        let recheck = before
            .rfind("let opened = still_ours();")
            .expect("the check is repeated");
        assert!(
            lock < recheck,
            "the check is made while the lock is held, not before it"
        );
        assert!(
            body[recheck..start].find("walk_start_overrides(").is_none()
                && body[recheck..start].find("if opened").is_some(),
            "the write is conditional on the repeated check"
        );
        let after = &body[start..];
        let write_end = after
            .find("drop(ctx);")
            .expect("the lock is released after the write");
        assert!(
            after[..write_end].contains("begin_walk_report("),
            "the report is opened under the same guard as the overrides"
        );
        // Nothing slow runs under the lock: the disk read and the id lookup come first.
        assert!(
            before[recheck..].find("read_text(").is_none()
                && before[recheck..].find("config_id_for_path(").is_none(),
            "no disk read or manifest lookup under session_context"
        );
    }

    #[test]
    fn the_retry_command_is_registered_with_the_window() {
        let lib = include_str!("./lib.rs");
        assert!(lib.contains("connectivity::retry_failover_walk"));
    }
}

#[cfg(test)]
mod fresh_http3_tests {
    use super::*;
    use crate::session_override::{ProfileProtocol, ProfileValues, SessionContext, SessionFacts};

    fn facts_on(protocol: ProfileProtocol) -> SessionFacts {
        SessionFacts {
            profile: ProfileValues {
                killswitch: false,
                lan_allowed: true,
                protocol,
            },
            killswitch: false,
            protocol,
            lan_allowed: true,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: false,
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn default_cadence() -> MonitorCadence {
        MonitorCadence {
            poll: secs(POLL_INTERVAL_SECS),
            probe_timeout: secs(TUNNEL_PROBE_TIMEOUT_SECS),
            max_failures: MAX_FAILURES,
            skip_first_cycle: true,
            armed_by_confirmation: false,
        }
    }

    fn fast_cadence() -> MonitorCadence {
        MonitorCadence {
            poll: Duration::from_millis(1000),
            probe_timeout: secs(2),
            max_failures: 2,
            skip_first_cycle: false,
            armed_by_confirmation: true,
        }
    }

    #[test]
    fn a_fresh_http3_session_gets_the_fast_check() {
        assert_eq!(monitor_cadence(true, true, Some(secs(2))), fast_cadence());
        assert_eq!(
            monitor_cadence(true, true, Some(Duration::ZERO)),
            fast_cadence()
        );
        assert_eq!(
            monitor_cadence(true, true, Some(Duration::from_millis(11_999))),
            fast_cadence()
        );
    }

    #[test]
    fn the_fast_check_ends_with_the_fresh_window() {
        assert_eq!(
            monitor_cadence(true, true, Some(secs(12))),
            default_cadence()
        );
        assert_eq!(
            monitor_cadence(true, true, Some(secs(30))),
            default_cadence()
        );
    }

    #[test]
    fn a_session_whose_traffic_was_never_confirmed_keeps_the_default_check() {
        // The gate fell back at its cap: FIX-D's warm-up rule still protects such a session.
        assert_eq!(monitor_cadence(true, true, None), default_cadence());
    }

    #[test]
    fn an_http3_connect_in_progress_is_noticed_within_a_second() {
        let cadence = monitor_cadence(true, false, None);
        assert_eq!(cadence.poll, Duration::from_millis(1000));
        assert_eq!(
            MonitorCadence {
                poll: default_cadence().poll,
                ..cadence
            },
            default_cadence(),
            "only the poll differs from the default"
        );
    }

    #[test]
    fn sessions_that_are_not_on_http3_keep_the_default_check() {
        for connected in [true, false] {
            for since in [None, Some(secs(0)), Some(secs(2)), Some(secs(30))] {
                assert_eq!(monitor_cadence(false, connected, since), default_cadence());
            }
        }
    }

    #[test]
    fn the_fast_check_declares_a_dead_session_within_six_seconds() {
        let poll = Duration::from_millis(FRESH_POLL_INTERVAL_MS);
        let probe = secs(FRESH_PROBE_TIMEOUT_SECS);
        // notice the Connected edge, fail every probe in full, sleep between the failures
        let worst = poll + probe * FRESH_MAX_FAILURES + poll * (FRESH_MAX_FAILURES - 1);
        assert!(worst <= secs(6), "worst case {worst:?}");
        const {
            assert!(
                FRESH_MAX_FAILURES >= 2,
                "one missed probe must never declare a loss"
            )
        };
        assert_eq!(HTTP3_FRESH_WINDOW_SECS, 12);
    }

    #[test]
    fn the_session_view_reads_protocol_and_confirmation_age() {
        let confirmed = Instant::now();
        let now = confirmed + secs(2);
        let mut ctx = SessionContext {
            facts: Some(facts_on(ProfileProtocol::Http3)),
            traffic_confirmed_at: Some(confirmed),
            ..SessionContext::default()
        };
        assert_eq!(http3_state_of(&ctx, now), (true, Some(secs(2))));

        ctx.facts = Some(facts_on(ProfileProtocol::Http2));
        assert!(
            !http3_state_of(&ctx, now).0,
            "an HTTP/2 session never gets the fast check"
        );

        ctx.facts = None;
        ctx.traffic_confirmed_at = None;
        assert_eq!(http3_state_of(&ctx, now), (false, None));
    }

    /// The body of one production function, cut from this very file. The head is built at runtime
    /// so the guard's own text never matches it.
    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_monitor_loop_runs_on_the_cadence_of_the_session() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        for needle in [
            "cadence.poll",
            "unless_core_stuck(core_down_for, probe)",
            "liveness_probe_for(&cadence)",
            "consecutive_failures >= cadence.max_failures",
            "cadence.armed_by_confirmation",
            "cadence.skip_first_cycle",
        ] {
            assert!(body.contains(needle), "the monitor must use `{needle}`");
        }
        // The gateway probe only colours a log line and costs up to its connect timeout: the
        // fast path leaves it out.
        let gateway = body
            .find("check_adapter_online().await")
            .expect("the gateway enrichment is still there for the default path");
        let before = &body[gateway.saturating_sub(160)..gateway];
        assert!(
            before.contains("skip_gateway"),
            "the fast path skips the gateway probe: {before}"
        );
    }

    #[test]
    fn the_fast_check_judges_with_the_lenient_gate_probe() {
        assert_eq!(
            liveness_probe_for(&fast_cadence()),
            LivenessProbe::Lenient(secs(FRESH_PROBE_TIMEOUT_SECS))
        );
    }

    #[test]
    fn every_other_cadence_keeps_the_strict_probe() {
        assert_eq!(
            liveness_probe_for(&default_cadence()),
            LivenessProbe::Strict(secs(TUNNEL_PROBE_TIMEOUT_SECS))
        );
        // the connect-in-progress cadence is not armed either
        let connecting = monitor_cadence(true, false, None);
        assert_eq!(
            liveness_probe_for(&connecting),
            LivenessProbe::Strict(secs(TUNNEL_PROBE_TIMEOUT_SECS))
        );
    }

    #[test]
    fn a_session_the_gate_proved_with_a_dns_free_exchange_is_not_failed_by_a_dns_probe() {
        // The lenient probe reaches only host names pinned to fixed addresses (research Q2: not IP
        // literals), so a DNS proxy that is still restarting cannot fail it; the strict probe's
        // other host names can.
        let head = format!("{} {}(", "async fn", "probe_traffic_once");
        let body = body_of(&head);
        assert!(body.contains("DNS_FREE_PROBES"));
        let client = body_of(&format!("{} {}(", "pub(crate) fn", "probe_client"));
        assert!(client.contains("resolve_to_addrs(p.host"));
        // and the first iteration of a fresh session runs on that probe, not on the strict one
        let loop_body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        assert!(loop_body.contains("liveness_probe_for(&cadence)"));
        assert!(!loop_body.contains("check_tunnel_alive_within(cadence.probe_timeout)"));
    }

    #[test]
    fn the_probes_share_one_table_and_the_monitor_reads_the_report() {
        let readiness = body_of(&format!("{} {}(", "async fn", "probe_traffic_once"));
        assert!(readiness.contains("DNS_FREE_PROBES"));
        let alive = body_of(&format!("{} {}(", "async fn", "check_tunnel_alive_within"));
        assert!(alive.contains("DNS_FREE_PROBES") || alive.contains("probe_client("));
        assert!(alive.contains("HOST_PROBES"));
        let monitor = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        assert!(monitor.contains("let probe = run_liveness_probe(probe);"));
        assert!(monitor.contains("report.alive()"));
        let source = include_str!("./connectivity.rs");
        assert!(source.contains("fn run_liveness_probe(probe: LivenessProbe) -> ProbeReport"));
        let client = body_of(&format!("{} {}(", "pub(crate) fn", "probe_client"));
        assert!(client.contains("redirect::Policy::none()"));
    }

    #[test]
    fn a_healthy_session_is_asked_for_one_ordinary_page_and_rarely() {
        let monitor = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = monitor.split_whitespace().collect();
        assert!(compact.contains(
            "lethealthy=was_online&&first_probe_success&&failed_run_since.is_none();ifhealthy&&"
        ));
        let gate = monitor.find("&& pause.holds()").expect("the pause");
        let probe = monitor
            .find("run_liveness_probe(probe)")
            .expect("the probe");
        assert!(gate < probe);
        // Without it the question waits for the next even step of the monitor.
        assert!(monitor[gate..probe].contains("let look = pause.next_look(cadence.poll);"));
        // The moment set for the end of a recovering core's grace is never put off.
        assert!(monitor[gate..probe].contains("sleep_cap.map_or(look, |cap| cap.min(look))"));
        // A report of Windows that gets no look of its own does not lose the moment either.
        let coalesced = monitor.find("links.note();").expect("the coalesced wake");
        assert!(monitor[coalesced..coalesced + 400]
            .contains("sleep_cap = cap.map(|cap| cap.saturating_sub(before_sleep.elapsed()));"));
        let passed = monitor
            .find("first_probe_success = true;")
            .expect("the pass");
        assert!(monitor[passed..].starts_with("first_probe_success = true; //"));
        assert!(monitor[passed..passed + 200].contains("pause.start();"));
        // One endpoint first, and only the whole table may fail.
        let ask = body_of(&format!("{} {}(", "async fn", "ask_healthy_tunnel"));
        assert_eq!(ask.matches("probe_endpoint(").count(), 1);
        assert!(!ask.contains("DNS_FREE_PROBES"));
        assert!(ask
            .trim_end()
            .ends_with("check_tunnel_alive_within(timeout).await"));
    }

    #[test]
    fn a_failed_probe_cycle_writes_the_fact_line_not_an_url() {
        let body = body_of(&format!("{} {}(", "async fn", "check_tunnel_alive_within"));
        assert!(!body.contains("Tunnel probe: all endpoints failed"));
        assert!(body.contains("probe_fact_line(&report)"));
        assert!(body.contains("\"INFO\""), "the fact line is an INFO line");
        let each = body_of(&format!("{} {}(", "async fn", "probe_endpoint"));
        assert!(!each.contains("{}\", url") && !each.contains("{url}"));
        assert!(each.contains("classify_probe_error("));
    }

    #[test]
    fn the_default_probe_delegates_to_the_timed_one() {
        let body = body_of(&format!("{} {}(", "async fn", "check_tunnel_alive"));
        assert!(body
            .contains("check_tunnel_alive_within(Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS))"));
    }

    #[test]
    fn the_delay_green_gate_confirms_traffic_before_it_emits_connected() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let confirm = format!("{}{}", "crate::session_override::confirm_traffic", "(");
        assert_eq!(
            source.matches(confirm.as_str()).count(),
            1,
            "exactly one call site: the gate"
        );
        let gate_start = source
            .find("let probe_ok = dns_probe(probe_budget).await;")
            .expect("the gate");
        let emit = gate_start
            + source[gate_start..]
                .find("emit_connected(&app_clone, &t);")
                .expect("the emit");
        let call = source.find(confirm.as_str()).expect("the call");
        let may_emit = gate_start
            + source[gate_start..]
                .find("if !may_emit {")
                .expect("the staleness bail");
        assert!(
            call > may_emit && call < emit,
            "confirmed after the staleness gate, before the emit"
        );
        let window = &source[may_emit..call];
        assert!(
            window.contains("if probe_ok"),
            "a cap fallback records nothing"
        );
    }

    // -- The core's own recovery (plan 36-20, Task 2) --

    #[test]
    fn a_recovering_http3_core_gets_two_seconds_then_the_loss_is_declared() {
        assert_eq!(core_recovery_verdict(true, None, None), CoreRecovery::Idle);
        assert_eq!(
            core_recovery_verdict(true, Some(Duration::from_millis(500)), None),
            CoreRecovery::Wait(Duration::from_millis(1500))
        );
        assert_eq!(
            core_recovery_verdict(true, Some(secs(2)), None),
            CoreRecovery::DeclareLoss
        );
        assert_eq!(
            core_recovery_verdict(true, Some(secs(10)), None),
            CoreRecovery::DeclareLoss
        );
        assert_eq!(CORE_RECOVERY_GRACE_SECS, 2);
    }

    #[test]
    fn a_core_that_is_not_on_http3_is_not_judged_by_the_http3_grace() {
        for recovering_for in [None, Some(Duration::ZERO), Some(secs(2)), Some(secs(10))] {
            assert_eq!(
                core_recovery_verdict(false, recovering_for, None),
                CoreRecovery::Idle
            );
        }
    }

    #[test]
    fn the_recovery_age_is_read_from_the_stamp() {
        let stamped = Instant::now();
        let now = stamped + secs(3);
        let mut ctx = SessionContext::default();
        assert_eq!(recovering_for_of(&ctx, now), None);
        ctx.core_recovering_since = Some(stamped);
        assert_eq!(recovering_for_of(&ctx, now), Some(secs(3)));
    }

    #[test]
    fn the_core_state_wake_does_not_count_as_an_adapter_event() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let arm_at = body
            .find("core_state_wake().notified()")
            .expect("the select has a core-state arm");
        let arm = &body[arm_at
            ..arm_at
                + body[arm_at..]
                    .find("\n                }\n")
                    .expect("end of the arm")];
        assert!(
            arm.contains("woke_via_core"),
            "the arm marks its own wake: {arm}"
        );
        assert!(
            !arm.contains("woke_via_event"),
            "the WR-01 debounce and the FIX-B failure reset belong to adapter events only: {arm}"
        );
    }

    #[test]
    fn a_declared_core_loss_skips_the_probes_and_takes_the_tunnel_lost_handoff() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        for needle in [
            "CoreRecovery::DeclareLoss",
            "CoreRecovery::Wait(",
            "let online = if core_mark",
            "core_mark_decision(alive, verdict)",
            "let core_is_down = core_loss || down_for.is_some();",
            "let skip_gateway = cadence.armed_by_confirmation || core_is_down;",
            "sleep_cap",
        ] {
            assert!(body.contains(needle), "the monitor must use `{needle}`");
        }
        // the handoff is the one canonical TunnelLost door, reached by the same code as a probe loss
        let handoff = body
            .find("declare_offline_and_handoff(")
            .expect("the handoff");
        let declare = body
            .find("if declare_now(")
            .expect("the declaration condition");
        assert!(declare < handoff);
        assert!(between(&body[declare..], "if declare_now(", ") {").contains("core_loss,"));
        // a pure wake of the core-state arm never runs a probe cycle of its own
        let wake_skip = body
            .find("if woke_via_core")
            .expect("a core-state wake without a verdict only paces");
        let first_probe = body.find("let online = if core_mark").expect("the probe");
        assert!(wake_skip < first_probe);
    }

    // -- A core that keeps recovering (owner check V1, 2026-11-14) --

    #[test]
    fn a_core_recovering_for_fifteen_seconds_is_a_lost_tunnel_on_any_protocol() {
        for http3 in [false, true] {
            assert_eq!(
                core_recovery_verdict(http3, None, Some(secs(CORE_DOWN_LOSS_SECS))),
                CoreRecovery::Stuck,
                "http3={http3}"
            );
            assert_eq!(
                core_recovery_verdict(http3, None, Some(secs(90))),
                CoreRecovery::Stuck,
                "http3={http3}"
            );
        }
        // An HTTP/3 grace in progress does not hide a long recovery either.
        assert_eq!(
            core_recovery_verdict(true, Some(Duration::from_millis(500)), Some(secs(20))),
            CoreRecovery::Stuck
        );
        assert_eq!(CORE_DOWN_LOSS_SECS, 15);
    }

    /// Until the loss is declared the card says «Подключено», so nothing may go past the VPN yet.
    #[test]
    fn nothing_goes_past_the_vpn_before_the_loss_is_declared() {
        // After the mark there may be a burst of adapter events, the settling after one and the look
        // whether the uplink is gone.
        let latest = CORE_DOWN_LOSS_SECS * 1000
            + EVENT_WAKE_MIN_INTERVAL_MS
            + crate::lifecycle::ADAPTER_EVENT_SETTLE_MS
            + u64::from(UPLINK_CONFIRM_CHECKS - 1) * UPLINK_CONFIRM_INTERVAL_MS;
        assert!(latest + 1000 < u64::from(crate::session_override::BREAK_WINDOW_MS));
        // Every question to the network ends at the mark, and the loop is awake for it.
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = body.split_whitespace().collect();
        for needle in [
            "core_down_for().and_then(until_core_stuck)",
            "unless_core_stuck(core_down_for,check_tunnel_alive()).await.unwrap_or(false)",
            "letprobe=probe_traffic_once(Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS));",
            "letSome(alive)=unless_core_stuck(core_down_for,probe).awaitelse{sleep_cap=Some(Duration::ZERO);continue;}",
            "letSome(report)=unless_core_stuck(core_down_for,probe).awaitelse{sleep_cap=Some(Duration::ZERO);continue;}",
            "letSome(result)=unless_core_stuck(core_down_for,question).awaitelse{sleep_cap=Some(Duration::ZERO);continue;}",
        ] {
            assert!(compact.contains(needle), "the monitor must use `{needle}`");
        }
    }

    #[test]
    fn the_time_left_until_the_mark_ends_with_it() {
        let mark = secs(CORE_DOWN_LOSS_SECS);
        assert_eq!(until_core_stuck(Duration::ZERO), Some(mark));
        assert_eq!(until_core_stuck(mark - secs(4)), Some(secs(4)));
        // Over: a loop that slept for it would never sleep at all.
        assert_eq!(until_core_stuck(mark), None);
        assert_eq!(until_core_stuck(mark + secs(4)), None);
    }

    #[tokio::test]
    async fn a_question_ends_when_the_core_counts_as_lost() {
        use std::future::pending;
        let mark = secs(CORE_DOWN_LOSS_SECS);
        let started = Instant::now();
        let nearly = mark - Duration::from_millis(50);
        assert_eq!(
            unless_core_stuck(|| Some(nearly + started.elapsed()), pending::<bool>()).await,
            None
        );
        assert!(
            started.elapsed() < secs(5),
            "it does not wait for the answer"
        );
        // An answer that is there counts, whatever the core does.
        assert_eq!(
            unless_core_stuck(|| Some(mark), async { true }).await,
            Some(true)
        );
        // A core that connects again in time ends nothing.
        let answer = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            true
        };
        let started = Instant::now();
        let back_in_time = || {
            (started.elapsed() < Duration::from_millis(20)).then_some(nearly + started.elapsed())
        };
        assert_eq!(unless_core_stuck(back_in_time, answer).await, Some(true));
    }

    #[test]
    fn a_short_recovery_on_http2_only_paces_the_monitor() {
        assert_eq!(
            core_recovery_verdict(false, None, Some(secs(5))),
            CoreRecovery::Wait(secs(10))
        );
        assert_eq!(core_recovery_verdict(false, None, None), CoreRecovery::Idle);
    }

    #[test]
    fn a_passing_probe_does_not_end_the_long_recovery_clock() {
        // The probe that keeps the session may pass outside the tunnel (the V1 outage): only the
        // core's CONNECTED line and a new core end the clock.
        let stamped = Instant::now();
        let mut ctx = SessionContext::default();
        assert!(crate::session_override::note_core_down(&mut ctx, stamped));
        assert!(!crate::session_override::note_core_down(
            &mut ctx,
            stamped + secs(5)
        ));
        crate::session_override::note_core_connected(&mut ctx);
        assert_eq!(down_for_of(&ctx, stamped + secs(16)), Some(secs(16)));
        crate::session_override::note_core_up(&mut ctx);
        assert_eq!(down_for_of(&ctx, stamped + secs(16)), None);
        crate::session_override::note_core_down(&mut ctx, stamped);
        crate::session_override::record_spawn(&mut ctx, None);
        assert_eq!(
            down_for_of(&ctx, stamped + secs(16)),
            None,
            "a new core starts clean"
        );
    }

    #[test]
    fn the_stuck_verdict_is_read_again_before_it_is_acted_on() {
        assert!(core_still_stuck(Some(secs(CORE_DOWN_LOSS_SECS))));
        assert!(core_still_stuck(Some(secs(40))));
        assert!(!core_still_stuck(Some(secs(CORE_DOWN_LOSS_SECS - 1))));
        // A CONNECTED line during the settle cleared the stamp: nothing is declared.
        assert!(!core_still_stuck(None));
    }

    #[test]
    fn a_resume_restarts_the_running_recovery_clocks_only() {
        let before_sleep = Instant::now();
        let resumed = before_sleep + secs(3600);
        let mut ctx = SessionContext::default();
        crate::session_override::note_core_down(&mut ctx, before_sleep);
        crate::session_override::restart_recovery_clocks(&mut ctx, resumed);
        assert_eq!(down_for_of(&ctx, resumed + secs(4)), Some(secs(4)));
        assert_eq!(
            core_recovery_verdict(false, None, down_for_of(&ctx, resumed + secs(4))),
            CoreRecovery::Wait(secs(CORE_DOWN_LOSS_SECS - 4)),
            "one recovery line before the lid closed is not a stuck core after resume"
        );
        assert_eq!(
            recovering_for_of(&ctx, resumed),
            None,
            "a stopped clock stays off"
        );
    }

    #[test]
    fn a_sleep_in_the_middle_of_a_look_is_a_resume_for_the_next_one() {
        let began = Instant::now();
        let mut looks = SleepWatch::new(began);
        // The longest look there is, and the wait after it.
        assert!(!looks.slept(began + secs(24)));
        assert!(!looks.end(began + secs(24)));
        assert!(!looks.resumed(secs(POLL_INTERVAL_SECS)));

        // The lid is closed while the look waits for an answer.
        looks.begin(began);
        let awake = began + secs(3600);
        assert!(looks.slept(awake), "nothing is declared from this look");
        assert!(looks.end(awake), "the next one comes at once");
        // A burst of adapter events ends that one early; the sleep is not forgotten over it.
        looks.begin(awake);
        assert!(looks.end(awake + secs(1)));
        looks.begin(awake + secs(1));
        assert!(looks.resumed(Duration::ZERO));
        assert!(!looks.resumed(Duration::ZERO), "one start anew is enough");
        // A sleep in the wait, as ever.
        assert!(looks.resumed(secs(3600)));
    }

    #[test]
    fn no_look_that_was_awake_is_taken_for_a_sleep() {
        let settling = Duration::from_millis(
            crate::lifecycle::ADAPTER_EVENT_SETTLE_MS
                + u64::from(UPLINK_CONFIRM_CHECKS - 1) * UPLINK_CONFIRM_INTERVAL_MS,
        );
        let questions = secs(TUNNEL_PROBE_TIMEOUT_SECS)
            + BUSY_RUN_PROBE_TIMEOUT
            + crate::tunnel_dns::DNS_CHECK_TIMEOUT;
        assert!(settling + questions + secs(5) < secs(RESUME_GAP_THRESHOLD_SECS));
        // What has no bound of its own is not counted into the look.
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = body.split_whitespace().collect();
        let rebegun = "looks.begin(Instant::now());";
        for (unbounded, times) in [
            ("run_recovery_flow(&app,&vpn_status).await;", 2),
            ("await_adapter_recovery(&app,&vpn_status).await;", 1),
        ] {
            assert_eq!(compact.matches(unbounded).count(), times);
            assert_eq!(
                compact.matches(&format!("{unbounded}{rebegun}")).count(),
                times,
                "`{unbounded}`"
            );
        }
        let held = compact.find("held_monitor_tick(&app,resumed).await;");
        assert!(compact[held.expect("the held step")..].find(rebegun) < Some(150));
    }

    #[test]
    fn nothing_is_declared_from_a_look_the_pc_slept_over() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = body.split_whitespace().collect();
        let guard = "iflooks.slept(Instant::now()){continue;}";
        for (question, verdict) in [
            (
                "unless_core_stuck(core_down_for,check_tunnel_alive())",
                "should_declare_offline_after_corroboration(true,tunnel_alive)",
            ),
            ("letonline=ifcore_mark", "ifdeclare_now("),
        ] {
            let asked = compact.find(question).expect("the question");
            let judged = asked + compact[asked..].find(verdict).expect("the verdict");
            assert!(compact[asked..judged].contains(guard), "`{question}`");
        }
        // A line of the core that comes right at the wake does not hide the sleep either.
        assert!(compact.contains("ifwoke_via_core&&!resumed&&"));
    }

    #[test]
    fn a_stuck_core_is_declared_without_a_probe_through_the_tunnel_lost_door() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        for needle in [
            "core_recovery_verdict(http3_spawn, recovering_for, down_for)",
            "CoreRecovery::DeclareLoss | CoreRecovery::Stuck",
            "matches!(recovery, CoreRecovery::Stuck)",
            "core_still_stuck(read_session_view(&app).down_for)",
            "restart_core_recovery_clocks(&app);",
            // A stuck core is filed as a tunnel that stopped passing traffic, not a self-recovery.
            "if core_loss && !core_stuck {",
            "end_core_down_episode(&app);",
        ] {
            assert!(body.contains(needle), "the monitor must use `{needle}`");
        }
        let stuck_arm = between(&body, "} else if core_stuck {", "} else {");
        assert!(stuck_arm.contains("core_loss = true;"), "{stuck_arm}");
        assert!(
            !stuck_arm.contains("probe_traffic_once(")
                && !stuck_arm.contains("run_liveness_probe("),
            "a stuck core asks no probe: {stuck_arm}"
        );
        let mark = body
            .find("let online = if core_mark")
            .expect("the mark probe");
        let stuck = body.find("} else if core_stuck {").expect("the stuck arm");
        let handoff = body
            .find("declare_offline_and_handoff(")
            .expect("the handoff");
        assert!(mark < stuck && stuck < handoff);
    }

    // -- The corroborating probe at the end of the grace (review round 2, CR-01) --

    #[test]
    fn a_passing_probe_at_the_mark_keeps_the_session() {
        assert_eq!(core_mark_outcome(true), CoreMarkOutcome::KeepSession);
    }

    #[test]
    fn a_failing_probe_at_the_mark_declares_the_loss() {
        assert_eq!(core_mark_outcome(false), CoreMarkOutcome::DeclareLoss);
    }

    #[test]
    fn a_core_that_recovered_before_the_mark_is_never_judged() {
        // CONNECTED again before the 2 s mark clears the stamp: nothing to decide at all.
        let stamped = Instant::now();
        let mut ctx = SessionContext {
            facts: Some(facts_on(ProfileProtocol::Http3)),
            ..SessionContext::default()
        };
        crate::session_override::note_core_recovering(&mut ctx, stamped);
        let at_mark = stamped + secs(CORE_RECOVERY_GRACE_SECS);
        assert_eq!(
            core_recovery_verdict(true, recovering_for_of(&ctx, at_mark), None),
            CoreRecovery::DeclareLoss
        );
        crate::session_override::note_core_connected(&mut ctx);
        assert_eq!(
            core_recovery_verdict(true, recovering_for_of(&ctx, at_mark), None),
            CoreRecovery::Idle
        );
    }

    /// The text of `body` from the first `from` up to the next `to` after it.
    fn between(body: &str, from: &str, to: &str) -> String {
        let start = body.find(from).expect(from);
        let len = body[start..].find(to).expect(to);
        body[start..start + len].to_string()
    }

    #[test]
    fn the_mark_probe_is_the_lenient_gate_probe_with_the_fast_budget() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let branch = between(&body, "let online = if core_mark", "} else {");
        assert!(
            branch.contains("probe_traffic_once(Duration::from_secs(FRESH_PROBE_TIMEOUT_SECS))"),
            "the corroborating probe is the gate's lenient one with the short budget: {branch}"
        );
        assert!(
            branch.contains("end_core_recovery_episode(&app)"),
            "a passing probe clears the recovery stamp: {branch}"
        );
        // the budget keeps the stuck-core path short: grace + probe is still under 6 s
        assert!(secs(CORE_RECOVERY_GRACE_SECS + FRESH_PROBE_TIMEOUT_SECS) <= secs(6));
    }

    #[test]
    fn a_change_waits_for_a_look_that_can_act_on_it() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        assert!(
            body.contains("!woke_via_core && links.changed("),
            "a look the core asked for turns back early, so it takes no change"
        );
        // The looks during a connect take the changes of that time, so the first one after it scans.
        let first_look = between(&body, "if !was_connected {", "continue;");
        assert!(
            first_look.contains("look_for_another_vpn(&app)"),
            "{first_look}"
        );
    }

    #[test]
    fn a_change_of_the_links_ends_the_recovery_episode_and_a_mere_report_does_not() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let change = between(
            &body,
            "if links_changed {",
            "
            }
",
        );
        assert!(
            change.contains("end_core_recovery_episode(&app)"),
            "FIX-B owns network changes: a change clears the stamp: {change}"
        );
        let report = between(&body, "if woke_via_event {", "let links_changed");
        assert!(!report.contains("end_core_recovery_episode"), "{report}");
        // What is asked and reset below goes by the change, never by the report.
        let below = &body[body.find("let links_changed").expect("the comparison")..];
        assert_eq!(
            below.matches("woke_via_event").count(),
            1,
            "the comparison alone"
        );
        assert!(
            below.contains("&& !links_changed"),
            "the pause ends at a change"
        );
        // a core-state wake is not an adapter event: it never clears the stamp it just set
        let arm_end = "
                }
";
        let arm = between(&body, "core_state_wake().notified()", arm_end);
        assert!(!arm.contains("end_core_recovery_episode"), "{arm}");
    }

    #[test]
    fn the_sidecar_reader_stamps_the_recovery_for_the_current_session_only() {
        let sidecar = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "fn", "observe_core_state");
        let from_head = sidecar
            .split(head.as_str())
            .nth(1)
            .expect("the core-state observer exists");
        let observer = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        for needle in [
            "is_current_generation(",
            "note_core_recovering(",
            "note_core_connected(",
            "wake_monitor_for_core_state(",
        ] {
            assert!(
                observer.contains(needle),
                "the observer must use `{needle}`"
            );
        }
        let generation = observer
            .find("is_current_generation(")
            .expect("generation check");
        let stamp = observer.find("note_core_recovering(").expect("stamp");
        assert!(
            generation < stamp,
            "the generation is checked before anything is stamped"
        );
        let markers = format!("{} {}(", "async fn", "check_sidecar_markers");
        let from_markers = sidecar
            .split(markers.as_str())
            .nth(1)
            .expect("the marker reader exists");
        let markers_body =
            &from_markers[..from_markers.find("\n}\n").unwrap_or(from_markers.len())];
        assert!(
            markers_body.contains("core_state_of(line)"),
            "every core line is classified"
        );
    }
}

#[cfg(test)]
mod busy_tunnel_tests {
    use super::*;

    const FLOOR: u64 = BUSY_IN_BYTES_FLOOR;

    #[test]
    fn the_floor_is_sixteen_kibibytes() {
        assert_eq!(BUSY_IN_BYTES_FLOOR, 16 * 1024);
    }

    #[test]
    fn a_failed_probe_with_the_floor_of_inbound_data_is_not_counted() {
        assert!(!probe_failure_counts(Some(1000), Some(1000 + 16384), FLOOR));
        assert!(!probe_failure_counts(Some(0), Some(50_000_000), FLOOR));
    }

    #[test]
    fn one_byte_under_the_floor_still_counts() {
        assert!(probe_failure_counts(Some(1000), Some(1000 + 16383), FLOOR));
    }

    #[test]
    fn the_bytes_of_a_failed_probe_itself_do_not_hide_a_dead_tunnel() {
        assert!(probe_failure_counts(Some(1000), Some(1000 + 2048), FLOOR));
        assert!(probe_failure_counts(Some(1000), Some(1000), FLOOR));
    }

    #[test]
    fn a_counter_that_went_backwards_counts() {
        assert!(probe_failure_counts(Some(5000), Some(100), FLOOR));
    }

    #[test]
    fn an_unknown_counter_counts_as_before() {
        assert!(probe_failure_counts(None, Some(1_000_000), FLOOR));
        assert!(probe_failure_counts(Some(1_000_000), None, FLOOR));
        assert!(probe_failure_counts(None, None, FLOOR));
    }

    #[test]
    fn the_gate_ignores_failures_for_as_long_as_every_interval_is_busy() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        let mut counter = 0u64;
        for _ in 0..1000 {
            counter += 1_000_000;
            assert!(matches!(
                gate.on_failed_probe(Some(counter)),
                BusyVerdict::Ignore { .. }
            ));
        }
    }

    #[test]
    fn the_gate_counts_the_first_interval_under_the_floor_even_after_a_long_busy_run() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        let mut counter = 0u64;
        for _ in 0..100 {
            counter += 1_000_000;
            gate.on_failed_probe(Some(counter));
        }
        assert_eq!(gate.on_failed_probe(Some(counter)), BusyVerdict::Count);
    }

    #[test]
    fn the_gate_counts_when_nothing_was_sampled_before() {
        let mut gate = BusyGate::default();
        assert_eq!(gate.on_failed_probe(Some(10_000_000)), BusyVerdict::Count);
        // the sample just taken is the next baseline
        assert_eq!(
            gate.on_failed_probe(Some(10_000_000 + 20_000)),
            BusyVerdict::Ignore { log: true }
        );
    }

    #[test]
    fn the_gate_counts_and_rebaselines_when_the_counter_cannot_be_read() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        assert_eq!(gate.on_failed_probe(None), BusyVerdict::Count);
        assert_eq!(gate.on_failed_probe(Some(50_000)), BusyVerdict::Count);
        assert!(matches!(
            gate.on_failed_probe(Some(100_000)),
            BusyVerdict::Ignore { .. }
        ));
    }

    #[test]
    fn the_first_ignore_of_an_episode_asks_for_one_log_line() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        assert_eq!(
            gate.on_failed_probe(Some(100_000)),
            BusyVerdict::Ignore { log: true }
        );
        assert_eq!(
            gate.on_failed_probe(Some(200_000)),
            BusyVerdict::Ignore { log: false }
        );
        assert_eq!(
            gate.on_failed_probe(Some(300_000)),
            BusyVerdict::Ignore { log: false }
        );
    }

    #[test]
    fn a_counted_failure_ends_the_episode_and_the_next_one_logs_again() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        assert_eq!(
            gate.on_failed_probe(Some(100_000)),
            BusyVerdict::Ignore { log: true }
        );
        assert_eq!(gate.on_failed_probe(Some(100_000)), BusyVerdict::Count);
        assert_eq!(
            gate.on_failed_probe(Some(300_000)),
            BusyVerdict::Ignore { log: true }
        );
    }

    #[test]
    fn a_passing_probe_ends_the_episode() {
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        assert_eq!(
            gate.on_failed_probe(Some(100_000)),
            BusyVerdict::Ignore { log: true }
        );
        gate.on_passed_probe(Some(200_000));
        assert_eq!(
            gate.on_failed_probe(Some(400_000)),
            BusyVerdict::Ignore { log: true }
        );
    }

    #[test]
    fn a_failure_the_dns_check_counts_does_not_consume_the_episodes_not_counted_line() {
        // IN-01: the first ignored failure of an episode owns the «not counted» line. When the DNS
        // check then counts that very probe, the line was never written, so the next ignored
        // failure of the episode must still get it.
        let mut gate = BusyGate::default();
        gate.on_passed_probe(Some(0));
        assert_eq!(
            gate.on_failed_probe(Some(1_000_000)),
            BusyVerdict::Ignore { log: true }
        );
        gate.on_dns_counted();
        assert_eq!(
            gate.on_failed_probe(Some(2_000_000)),
            BusyVerdict::Ignore { log: true }
        );
        // A line that was written stays once per episode.
        assert_eq!(
            gate.on_failed_probe(Some(3_000_000)),
            BusyVerdict::Ignore { log: false }
        );
    }

    #[test]
    fn the_not_counted_line_follows_the_dns_check() {
        // IN-01: the monitor writes the «not counted» line only after the DNS check left the
        // failure ignored, and hands a counted failure back to the gate.
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let from = body
            .find("let probe = run_liveness_probe(probe);")
            .expect("the strict probe branch");
        let branch = &body[from..];
        let check = branch
            .find("crate::tunnel_dns::check()")
            .expect("the DNS check");
        let line = branch
            .find("not counted (D-16)")
            .expect("the not-counted line");
        assert!(check < line, "the check runs before the line is written");
        let compact: String = branch.split_whitespace().collect();
        assert!(
            compact.contains("busy_ignored=false;busy.on_dns_counted();"),
            "a counted failure is handed back to the gate"
        );
        assert!(
            compact.contains("ifbusy_ignored&&log{log_app("),
            "the line is written only for a failure that stays ignored"
        );
    }

    #[test]
    fn the_gate_holds_no_clock() {
        // D-16 clarification (2026-10-28): elapsed time never changes a verdict.
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let head = format!("{} {}", "pub(crate) struct", "BusyGate");
        let from_head = source.split(head.as_str()).nth(1).expect("the gate exists");
        let declaration = &from_head[..from_head.find("\n}\n").expect("end of the struct")];
        assert!(!declaration.contains("Instant"), "{declaration}");
        assert!(!declaration.contains("Duration"), "{declaration}");
    }

    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_monitor_samples_every_probe_and_counts_only_what_the_gate_counts() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        for needle in [
            "let mut busy = BusyGate::default();",
            "busy.sample()",
            "busy.on_probe(",
            "next_failure_count(consecutive_failures, busy_ignored)",
        ] {
            assert!(body.contains(needle), "the monitor must use `{needle}`");
        }
        assert_eq!(
            body.matches("next_failure_count(").count(),
            1,
            "one counting site"
        );
        assert!(
            !body.contains("consecutive_failures += 1"),
            "the streak is counted only through the gate's rule"
        );
        let compact: String = body.split_whitespace().collect();
        assert!(
            !compact.contains("ifbusy_ignored{consecutive_failures=0;"),
            "an ignored failure must not reset the streak (LC-10)"
        );
        assert!(
            body.contains("probe failed but the tunnel is receiving data - not counted (D-16)"),
            "the fixed log phrase"
        );
    }

    #[test]
    fn an_ignored_failure_keeps_the_streak_and_only_a_counted_one_grows_it() {
        // LC-10: quiet and busy intervals alternate on a throttled HTTP/3 that passes bursts.
        let mut count = 0;
        for busy in [false, true, false, true, false] {
            count = next_failure_count(count, busy);
        }
        assert_eq!(count, 3, "three counted failures reach the limit");
        assert_eq!(next_failure_count(2, true), 2);
        assert_eq!(next_failure_count(u32::MAX, false), u32::MAX);
    }

    // -- The core-recovery mark follows the same rule (Task 2) --

    #[test]
    fn a_failed_mark_probe_on_a_tunnel_that_receives_data_keeps_the_session() {
        // DD-02: the session is still kept, but the failure is reported as an ignored one (online
        // false, busy_ignored true), so the run anchor and the cap keep running through the mark.
        for log in [true, false] {
            assert_eq!(
                core_mark_decision(false, BusyVerdict::Ignore { log }),
                CoreMarkOutcome::KeepSession
            );
        }
        assert_eq!(mark_keep_result(false), (false, true));
        assert_eq!(mark_keep_result(true), (true, false));
    }

    #[test]
    fn a_failed_mark_probe_on_a_quiet_tunnel_declares_the_loss() {
        assert_eq!(
            core_mark_decision(false, BusyVerdict::Count),
            CoreMarkOutcome::DeclareLoss
        );
    }

    #[test]
    fn a_passing_mark_probe_keeps_the_session_whatever_the_gate_says() {
        for busy in [
            BusyVerdict::Count,
            BusyVerdict::Ignore { log: true },
            BusyVerdict::Ignore { log: false },
        ] {
            assert_eq!(core_mark_decision(true, busy), CoreMarkOutcome::KeepSession);
        }
    }

    #[test]
    fn the_mark_branch_samples_around_its_probe_and_asks_the_gate() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let start = body
            .find("let online = if core_mark")
            .expect("the mark branch");
        let end = start
            + body[start..]
                .find("} else {\n                // D-20: every probe")
                .expect("its end");
        let branch = &body[start..end];
        assert_eq!(
            branch.matches("busy.sample()").count(),
            2,
            "one sample before the lenient probe and one after: {branch}"
        );
        let before = branch.find("busy.sample()").expect("before");
        let probe = branch.find("probe_traffic_once(").expect("the probe");
        let after = branch.rfind("busy.sample()").expect("after");
        assert!(before < probe && probe < after, "samples bracket the probe");
        for needle in [
            "busy.set_baseline(",
            "busy.on_probe(alive, after)",
            "core_mark_decision(alive, verdict)",
            "probe failed but the tunnel is receiving data - not counted (D-16)",
            "end_core_recovery_episode(&app)",
        ] {
            assert!(
                branch.contains(needle),
                "the mark branch must use `{needle}`: {branch}"
            );
        }
    }

    // -- Replays: (probe passed, inbound bytes of the interval), no clock --

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A probe that never answers within any budget.
    const NEVER: u64 = u64::MAX;

    /// The verdict loop of the monitor without I/O, on a simulated clock: the poll wait, the probe
    /// budget (D-20), the gate, the counting rule, the run anchor and the declaration condition.
    /// A step is (answer latency in seconds, inbound bytes of the interval); a probe passes when its
    /// latency fits the budget of that step, and a failed one takes the whole budget. `fixb_every`
    /// zeroes the counted streak (and nothing else) every N cycles, like the FIX-B adapter-wake
    /// reset. `mark_at` makes that step the G-36-2 mark probe (2 s budget, the run goes on after a
    /// failure, DD-02). Returns the index of the probe that declares the loss and the length of the
    /// run in seconds at that moment, if any.
    fn replay_timed(
        cadence: &MonitorCadence,
        steps: &[(u64, u64)],
        fixb_every: Option<usize>,
        mark_at: Option<usize>,
    ) -> Option<(usize, u64)> {
        replay_timed_dns(cadence, steps, fixb_every, mark_at, None)
    }

    /// `replay_timed` with the D-02 DNS check: every failed busy probe outside the mark branch and
    /// the fresh cadence runs a check that gives `dns`, and `dns_decision` decides if the failure
    /// counts. A timed-out check takes its whole time limit. `None` is a check that never runs.
    fn replay_timed_dns(
        cadence: &MonitorCadence,
        steps: &[(u64, u64)],
        fixb_every: Option<usize>,
        mark_at: Option<usize>,
        dns: Option<crate::tunnel_dns::DnsCheck>,
    ) -> Option<(usize, u64)> {
        let mut gate = BusyGate::default();
        gate.set_baseline(Some(0));
        let t0 = Instant::now();
        let mut now = 0u64;
        let mut counter = 0u64;
        let mut failures = 0u32;
        let mut run_anchor: Option<Instant> = None;
        let mut run_ignored = 0u32;
        for (index, (latency, inbound)) in steps.iter().enumerate() {
            now += cadence.poll.as_secs();
            let started = t0 + secs(now);
            if let Some(every) = fixb_every {
                if index > 0 && index % every == 0 {
                    failures = 0;
                }
            }
            let budget = if mark_at == Some(index) {
                secs(FRESH_PROBE_TIMEOUT_SECS)
            } else if cadence.armed_by_confirmation {
                cadence.probe_timeout
            } else {
                busy_probe_budget(cadence.probe_timeout, run_ignored > 0)
            };
            let passed = secs(*latency) <= budget;
            now += if passed { *latency } else { budget.as_secs() };
            counter += inbound;
            let mut ignored = matches!(
                gate.on_probe(passed, Some(counter)),
                BusyVerdict::Ignore { .. }
            );
            if ignored {
                let eligible = mark_at != Some(index)
                    && dns_check_eligible(cadence.armed_by_confirmation, true, false);
                if eligible && dns.is_some() {
                    if dns == Some(crate::tunnel_dns::DnsCheck::Timeout) {
                        now += crate::tunnel_dns::DNS_CHECK_TIMEOUT.as_secs();
                    }
                    if dns_decision(eligible, dns) == DnsDecision::Count {
                        ignored = false;
                        gate.on_dns_counted();
                    }
                }
            }
            let ended = t0 + secs(now);
            run_anchor = run_since_after(run_anchor, passed, started);
            if passed {
                failures = 0;
                run_ignored = 0;
                continue;
            }
            failures = next_failure_count(failures, ignored);
            if ignored {
                run_ignored += 1;
            }
            if declare_now(
                failures >= cadence.max_failures,
                busy_cap_reached(run_anchor, ended) && cap_probe_qualifies(ignored, budget),
                true,
                true,
                false,
                false,
            ) {
                let age = ended.duration_since(run_anchor.expect("a failed probe opens a run"));
                return Some((index, age.as_secs()));
            }
        }
        None
    }

    /// The same loop for steps that only say whether the probe passed: a pass answers at once, a
    /// failure never answers.
    fn replay_with(
        cadence: &MonitorCadence,
        steps: &[(bool, u64)],
        fixb_every: Option<usize>,
    ) -> Option<usize> {
        let timed: Vec<(u64, u64)> = steps
            .iter()
            .map(|(passed, inbound)| (if *passed { 0 } else { NEVER }, *inbound))
            .collect();
        replay_timed(cadence, &timed, fixb_every, None).map(|(index, _)| index)
    }

    fn replay(cadence: &MonitorCadence, steps: &[(bool, u64)]) -> Option<usize> {
        replay_with(cadence, steps, None)
    }

    fn default_cad() -> MonitorCadence {
        monitor_cadence(false, true, None)
    }

    fn fresh_cad() -> MonitorCadence {
        monitor_cadence(true, true, Some(secs(2)))
    }

    fn both_cadences() -> [MonitorCadence; 2] {
        [default_cad(), fresh_cad()]
    }

    #[test]
    fn replay_a_sustained_busy_failure_is_declared_at_the_cap() {
        // 37.2 D-01 replaces the 37.1 D-16 clarification: a field outage (hundreds of failed
        // probes that all brought 16 KiB) must be declared within about a minute. D-20: the opening
        // probe is judged with 3 s, every later one with the full 10 s, so the declaration comes at
        // the first failed full-budget probe past 60 s: index 5, 73 s into the run.
        let steps = vec![(NEVER, 1_000_000u64); 300];
        let (index, age) = replay_timed(&default_cad(), &steps, None, None).expect("declared");
        assert_eq!(index, 5);
        let late_by = default_cad().poll + BUSY_RUN_PROBE_TIMEOUT;
        assert!(
            age >= BUSY_RUN_CAP.as_secs() && age <= (BUSY_RUN_CAP + late_by).as_secs(),
            "declared {age} s into the run: at most one probe cycle past the cap"
        );
        // D-20: the fresh HTTP/3 cadence judges with its own short lenient probe; ignored failures
        // judged that way never trigger the cap (its 12 s window ends long before a run reaches
        // 60 s, and the next cadence is the default one).
        assert_eq!(replay_timed(&fresh_cad(), &steps, None, None), None);
    }

    #[test]
    fn replay_a_working_download_with_a_pass_every_50_s_is_never_declared() {
        // One pass ends the run, so a slow line that still answers now and then is never capped.
        let steps: Vec<(bool, u64)> = (0..300).map(|i| (i % 5 == 4, 1_000_000u64)).collect();
        for cadence in both_cadences() {
            assert_eq!(replay(&cadence, &steps), None);
        }
    }

    #[test]
    fn replay_a_busy_failing_line_with_a_fixb_reset_every_20_s_is_still_declared_at_the_cap() {
        // DD-01 / Pitfall 3: the FIX-B reset clears the counted streak, never the run anchor.
        let busy = vec![(false, 1_000_000u64); 40];
        let quiet = vec![(false, 0u64); 40];
        assert_eq!(replay_with(&default_cad(), &busy, Some(3)), Some(5));
        assert_eq!(replay_with(&fresh_cad(), &busy, Some(3)), None, "D-20");
        // Without the cap this line would never reach the streak: the reset comes first. A counted
        // failure needs no longer probe (D-04), so the cap declares it as soon as a failed probe
        // ends past 60 s.
        assert_eq!(replay_with(&default_cad(), &quiet, Some(1)), Some(9));
        assert_eq!(replay_with(&fresh_cad(), &quiet, Some(1)), Some(20));
    }

    #[test]
    fn replay_a_probe_that_answers_in_9_s_late_in_a_busy_run_ends_the_run() {
        // D-20: a late probe still gets the full 10 s, and a pass ends the run before any cap
        // check. Five failed probes end at 59 s of run age, so none declares.
        let mut steps = vec![(NEVER, 1_000_000u64); 5];
        steps.push((9, 1_000_000));
        assert_eq!(replay_timed(&default_cad(), &steps, None, None), None);
        // With the answer one second past the budget the same line is dead and is declared there.
        steps[5].0 = 11;
        assert_eq!(
            replay_timed(&default_cad(), &steps, None, None).map(|(i, _)| i),
            Some(5)
        );
    }

    #[test]
    fn replay_a_line_that_answers_in_8_s_for_ten_minutes_is_never_declared() {
        // The opening probe (3 s) misses, the next one (10 s) passes and ends the run: a run never
        // grows, whatever the age of the session.
        let steps = vec![(8, 1_000_000u64); 60];
        assert_eq!(replay_timed(&default_cad(), &steps, None, None), None);
    }

    #[test]
    fn replay_a_short_busy_probe_past_the_cap_does_not_decide_the_next_full_one_does() {
        // Nine counted failures (the FIX-B reset keeps the streak at zero) bring the run past the
        // cap. The next failure is the first ignored one of the run: judged with 3 s, it cannot
        // trigger the cap. The one after it has the full 10 s and does (D-20).
        let mut steps = vec![(NEVER, 0u64); 9];
        steps.extend(vec![(NEVER, 1_000_000u64); 3]);
        let (index, _) = replay_timed(&default_cad(), &steps, Some(1), None).expect("declared");
        assert_eq!(index, 10);
    }

    #[test]
    fn replay_a_g36_2_mark_in_the_middle_of_a_busy_run_does_not_restart_the_cap() {
        // DD-02: the mark probe (2 s) fails on a busy line, the session is kept, the run goes on.
        let steps = vec![(NEVER, 1_000_000u64); 12];
        assert_eq!(
            replay_timed(&default_cad(), &steps, None, Some(2)),
            Some((5, 65))
        );
    }

    #[test]
    fn the_busy_probe_budget_is_the_full_ten_seconds_for_an_open_run_and_takes_no_clock() {
        assert_eq!(BUSY_RUN_PROBE_TIMEOUT, secs(10));
        assert_eq!(busy_probe_budget(secs(3), false), secs(3));
        assert_eq!(busy_probe_budget(secs(3), true), secs(10));
        assert_eq!(
            busy_probe_budget(secs(12), true),
            secs(12),
            "never below base"
        );
        let source = include_str!("./connectivity.rs");
        let signature = format!(
            "{} {}",
            "fn busy_probe_budget(base: Duration, run_has_ignored: bool)", "-> Duration"
        );
        assert!(
            source.contains(&signature),
            "no clock and no run age in the signature"
        );
    }

    #[test]
    fn only_a_counted_failure_or_a_full_budget_probe_can_trigger_the_cap() {
        assert!(!cap_probe_qualifies(true, secs(3)));
        assert!(!cap_probe_qualifies(true, secs(FRESH_PROBE_TIMEOUT_SECS)));
        assert!(cap_probe_qualifies(true, BUSY_RUN_PROBE_TIMEOUT));
        assert!(cap_probe_qualifies(false, secs(3)));
    }

    #[test]
    fn the_monitor_gives_an_open_busy_run_the_full_probe_and_asks_before_declaring() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = body.split_whitespace().collect();
        for needle in [
            "busy_probe_budget(cadence.probe_timeout,run_ignored>0)",
            "LivenessProbe::Strict(probe_budget)",
            "liveness_probe_for(&cadence)",
            "cap_probe_qualifies(busy_ignored,probe_budget)",
        ] {
            assert!(compact.contains(needle), "the monitor must use `{needle}`");
        }
    }

    #[test]
    fn replay_zero_traffic_is_declared_at_the_same_probe_as_before() {
        let steps = vec![(false, 0u64); 10];
        for cadence in both_cadences() {
            let expected = cadence.max_failures as usize - 1;
            assert_eq!(replay(&cadence, &steps), Some(expected));
        }
    }

    #[test]
    fn replay_a_dead_tunnel_with_probe_noise_is_declared_as_before() {
        let steps = vec![(false, 1024u64); 10];
        for cadence in both_cadences() {
            let expected = cadence.max_failures as usize - 1;
            assert_eq!(replay(&cadence, &steps), Some(expected));
        }
    }

    #[test]
    fn replay_a_throttled_http3_trickle_still_falls_back() {
        // D-01: 8 KiB per interval is under the floor, so every failed probe counts.
        let steps = vec![(false, 8 * 1024u64); 10];
        for cadence in both_cadences() {
            let expected = cadence.max_failures as usize - 1;
            assert_eq!(replay(&cadence, &steps), Some(expected));
        }
    }

    #[test]
    fn replay_busy_then_stopped_is_declared_max_failures_probes_after_the_stop() {
        // A short busy stretch under the cap: the stop is still caught by the streak.
        for cadence in both_cadences() {
            let mut timed = vec![(NEVER, 1_000_000u64); 1];
            timed.extend(vec![(NEVER, 0u64); 10]);
            let expected = 1 + cadence.max_failures as usize - 1;
            let (index, age) = replay_timed(&cadence, &timed, None, None).expect("declared");
            assert_eq!(index, expected);
            assert!(
                age < BUSY_RUN_CAP.as_secs(),
                "the streak decided, not the cap"
            );
        }
    }

    #[test]
    fn the_gate_reports_the_bytes_of_a_passed_interval_too() {
        let mut gate = BusyGate::default();
        gate.set_baseline(Some(1_000));
        gate.on_passed_probe(Some(5_000));
        assert_eq!(gate.last_interval_bytes(), Some(4_000));
        gate.on_passed_probe(None);
        assert_eq!(gate.last_interval_bytes(), None);
    }

    #[test]
    fn the_counted_failure_line_is_a_fact_line_with_numbers_only() {
        assert_eq!(
            counted_failure_line(2, 3, Some(1_024)),
            "[connectivity] probe failed (2/3), interval bytes 1024"
        );
        assert_eq!(
            counted_failure_line(1, 2, None),
            "[connectivity] probe failed (1/2), interval bytes unknown"
        );
        assert_eq!(interval_bytes_text(Some(0)), "0");
        assert_eq!(interval_bytes_text(None), "unknown");
    }

    #[test]
    fn the_counted_streak_goes_to_the_log_at_info_and_not_to_stderr_only() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let compact: String = body.split_whitespace().collect();
        assert!(
            compact.contains("log_app(\"INFO\",&counted_failure_line("),
            "every counted failure writes an INFO line"
        );
        let old_stderr = format!("{}{}", "Tunnel probe", " failed (");
        assert!(
            !body.contains(&old_stderr),
            "no eprintln! names the streak any more"
        );
        // DIAG-02: the first ignored failure of an episode keeps its D-16 line, now with the bytes.
        assert!(compact.contains("notcounted(D-16),intervalbytes{}"));
    }

    #[test]
    fn the_mark_branch_keeps_the_run_through_the_mark() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let start = body.find("let online = if core_mark").expect("mark branch");
        let end = start
            + body[start..]
                .find("CoreMarkOutcome::DeclareLoss")
                .expect("end");
        let branch: String = body[start..end].split_whitespace().collect();
        assert!(
            branch.contains("mark_keep_result(alive)"),
            "the kept session reports its failure on the run: {branch}"
        );
        assert!(branch.contains("busy_ignored=ignored;"));
    }

    #[test]
    fn the_gate_reports_the_bytes_of_the_interval_it_judged() {
        let mut gate = BusyGate::default();
        gate.set_baseline(Some(1_000));
        let _ = gate.on_failed_probe(Some(51_000));
        assert_eq!(gate.last_interval_bytes(), Some(50_000));
        let _ = gate.on_failed_probe(None);
        assert_eq!(gate.last_interval_bytes(), None);
        gate.set_baseline(Some(900));
        let _ = gate.on_failed_probe(Some(100));
        assert_eq!(
            gate.last_interval_bytes(),
            None,
            "a counter that went backwards"
        );
    }

    #[test]
    fn the_run_anchor_follows_the_first_failed_probe_and_only_a_pass_clears_it() {
        let t = Instant::now();
        let later = t + secs(9);
        assert_eq!(run_since_after(None, false, t), Some(t));
        assert_eq!(run_since_after(Some(t), false, later), Some(t));
        assert_eq!(run_since_after(Some(t), true, later), None);
        assert_eq!(run_since_after(None, true, later), None);
    }

    #[test]
    fn the_cap_is_reached_at_sixty_seconds_and_not_before() {
        let t = Instant::now();
        assert!(!busy_cap_reached(None, t + secs(600)));
        assert!(!busy_cap_reached(Some(t), t + secs(59)));
        assert!(busy_cap_reached(Some(t), t + secs(60)));
        assert!(busy_cap_reached(Some(t), t + secs(61)));
    }

    #[test]
    fn the_cap_declares_only_behind_the_online_and_warm_up_gates() {
        // The streak and the cap are equals behind the same gates (FIX-D, was_online).
        assert!(declare_now(true, false, true, true, false, false));
        assert!(declare_now(false, true, true, true, false, false));
        assert!(declare_now(false, true, true, false, true, false));
        assert!(
            !declare_now(false, true, false, true, true, false),
            "was_online"
        );
        assert!(
            !declare_now(false, true, true, false, false, false),
            "the Kill Switch warm-up gate"
        );
        assert!(!declare_now(false, false, true, true, true, false));
        assert!(
            declare_now(false, false, false, false, false, true),
            "core loss"
        );
    }

    #[test]
    fn the_cap_line_carries_its_facts_and_never_the_streak_phrase() {
        let line = cap_declaration_line(secs(61), 1, 7, Some(2_000_000), None);
        assert_eq!(
            line,
            "[connectivity] Declaring offline: probes failed for 61 s while data still arrived (D-01): counted 1, ignored 7, interval bytes 2000000, dns not run"
        );
        assert!(!line.contains("failed tunnel probes"));
        assert!(cap_declaration_line(secs(60), 0, 3, None, None)
            .ends_with("interval bytes unknown, dns not run"));
        // D-20: the last class of the run's DNS checks rides on the line.
        assert!(cap_declaration_line(
            secs(60),
            0,
            3,
            None,
            Some(crate::tunnel_dns::DnsCheck::Answer)
        )
        .ends_with("interval bytes unknown, dns answer"));
    }

    #[test]
    fn the_fixb_reset_never_touches_the_run_anchor() {
        // DD-01 / Pitfall 3: the adapter-wake reset clears the counted streak only. If it cleared
        // the run, churn on the adapters would restart the cap and a dead busy line would stay green.
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let start = body
            .find("if crate::lifecycle::fixb_reset_allowed(")
            .expect("the FIX-B block");
        let end_marker = "keeping the failure streak (AUDIT #13)";
        let end = start
            + body[start..]
                .find(end_marker)
                .expect("its rate-limited else")
            + end_marker.len();
        let block = &body[start..end];
        assert!(
            block.contains("consecutive_failures = 0;"),
            "this is the FIX-B reset: {block}"
        );
        for name in ["failed_run_since", "run_counted", "run_ignored"] {
            assert!(
                !block.contains(name),
                "the FIX-B block must not touch `{name}`: {block}"
            );
        }
    }

    #[test]
    fn the_monitor_declares_through_the_cap_with_its_own_line() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        // The cap call is built at runtime so the guard's own text is not the match.
        let cap_call = format!("{}({}", "busy_cap_reached", "failed_run_since");
        for needle in [
            cap_call.as_str(),
            "declare_now(",
            "cap_declaration_line(",
            "run_since_after(failed_run_since, false, probe_started)",
            "probes failed for {} s (cap)",
        ] {
            assert!(body.contains(needle), "the monitor must use `{needle}`");
        }
        assert_eq!(
            body.matches("cap_declaration_line(").count(),
            1,
            "one cap line"
        );
    }

    #[test]
    fn the_dns_decision_counts_only_a_failed_check() {
        use crate::tunnel_dns::DnsCheck;
        for check in [
            None,
            Some(DnsCheck::Answer),
            Some(DnsCheck::Timeout),
            Some(DnsCheck::NoTunnelDns),
        ] {
            assert_eq!(dns_decision(false, check), DnsDecision::KeepIgnored);
        }
        assert_eq!(
            dns_decision(true, Some(DnsCheck::Answer)),
            DnsDecision::KeepIgnored
        );
        assert_eq!(
            dns_decision(true, Some(DnsCheck::NxDomain)),
            DnsDecision::KeepIgnored
        );
        assert_eq!(
            dns_decision(true, Some(DnsCheck::Timeout)),
            DnsDecision::Count
        );
        assert_eq!(
            dns_decision(true, Some(DnsCheck::NoTunnelDns)),
            DnsDecision::Count
        );
        assert_eq!(dns_decision(true, None), DnsDecision::KeepIgnored);
    }

    #[test]
    fn the_dns_line_holds_only_the_class_word() {
        use crate::tunnel_dns::DnsCheck;
        assert_eq!(
            dns_line(DnsCheck::Timeout),
            "[connectivity] busy-line DNS check: timeout (D-02)"
        );
        assert_eq!(
            dns_line(DnsCheck::NoTunnelDns),
            "[connectivity] busy-line DNS check: no-tunnel-dns (D-02)"
        );
    }

    #[test]
    fn the_dns_check_runs_only_where_its_answer_means_something() {
        // DD-05: the fresh HTTP/3 window judges with a DNS-free probe while the DNS proxy restarts.
        assert!(!dns_check_eligible(true, true, false));
        // The warm-up before the first passed probe of the session.
        assert!(!dns_check_eligible(false, false, false));
        // Pitfall 1: during core recovery the handler answers from the system DNS proxy.
        assert!(!dns_check_eligible(false, true, true));
        assert!(dns_check_eligible(false, true, false));
    }

    #[test]
    fn the_dns_check_never_runs_in_the_mark_branch_and_is_guarded_at_its_call_site() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        let start = body.find("let online = if core_mark").expect("mark branch");
        let end = start
            + body[start..]
                .find("} else {\n                // D-20: every probe")
                .expect("its end");
        assert!(
            !body[start..end].contains("tunnel_dns"),
            "the G-36-2 mark branch must not run the DNS check"
        );
        let compact: String = body.split_whitespace().collect();
        assert_eq!(compact.matches("tunnel_dns::check(").count(), 1);
        let guard = compact.find("dns_check_eligible(").expect("guard");
        let call = compact.find("tunnel_dns::check(").expect("call");
        assert!(guard < call, "the guard comes before the check");
        assert!(compact.contains("recovering_for.is_some()||down_for.is_some()"));
    }

    #[test]
    fn replay_a_busy_line_whose_dns_fails_is_counted_and_declared_early() {
        let steps = vec![(NEVER, 1_000_000u64); 300];
        for failed in [
            crate::tunnel_dns::DnsCheck::Timeout,
            crate::tunnel_dns::DnsCheck::NoTunnelDns,
            crate::tunnel_dns::DnsCheck::ServFail,
        ] {
            let (index, age) = replay_timed_dns(&default_cad(), &steps, None, None, Some(failed))
                .expect("declared");
            assert_eq!(index, 2, "the third counted failure, {failed:?}");
            assert!(age < 60, "well before the cap: {age} s");
        }
    }

    #[test]
    fn replay_a_busy_line_whose_dns_answers_waits_for_the_cap() {
        let steps = vec![(NEVER, 1_000_000u64); 300];
        let plain = replay_timed(&default_cad(), &steps, None, None).expect("declared");
        for passed in [
            crate::tunnel_dns::DnsCheck::Answer,
            crate::tunnel_dns::DnsCheck::NxDomain,
        ] {
            let with_dns = replay_timed_dns(&default_cad(), &steps, None, None, Some(passed))
                .expect("declared");
            assert_eq!(
                with_dns, plain,
                "a passed check changes nothing, {passed:?}"
            );
            assert!(with_dns.1 >= 60, "declared at the cap");
        }
    }

    #[test]
    fn replay_a_passing_dns_free_probe_ends_the_run_whatever_the_dns_says() {
        // DD-04: a DNS stall beside a passing DNS-free probe is never counted; the check runs only
        // after a failed probe.
        let steps = [
            (NEVER, 1_000_000u64),
            (NEVER, 1_000_000),
            (0, 1_000_000),
            (NEVER, 1_000_000),
            (NEVER, 1_000_000),
        ];
        assert_eq!(
            replay_timed_dns(
                &default_cad(),
                &steps,
                None,
                None,
                Some(crate::tunnel_dns::DnsCheck::Timeout)
            ),
            None
        );
    }

    #[test]
    fn the_fresh_cadence_and_the_mark_probe_skip_the_dns_check() {
        let steps = vec![(NEVER, 1_000_000u64); 300];
        let timeout = Some(crate::tunnel_dns::DnsCheck::Timeout);
        assert_eq!(
            replay_timed_dns(&fresh_cad(), &steps, None, None, timeout),
            replay_timed(&fresh_cad(), &steps, None, None)
        );
        // The mark step keeps the run ignored even when the check would fail.
        let mark = replay_timed_dns(&default_cad(), &steps[..1], None, Some(0), timeout);
        assert_eq!(mark, None);
    }

    #[test]
    fn replay_a_passing_probe_resets_the_streak_as_before() {
        let cadence = monitor_cadence(false, true, None);
        let steps = [(false, 0u64), (false, 0), (true, 0), (false, 0), (false, 0)];
        assert_eq!(replay(&cadence, &steps), None);
    }
}

// -- 37.1-11 D-07: the one-line drop summary is opened at the drop and closed once --

#[cfg(test)]
mod drop_summary_tests {
    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_monitor_times_both_declarations_from_the_first_symptom() {
        let body: String = body_of(&format!("{} {}(", "pub fn", "start_monitor"))
            .split_whitespace()
            .collect();
        assert!(body.contains("letmutfirst_failure_at:Option<Instant>=None;"));
        assert!(body.contains(
            "first_failure_at=first_failure_after(first_failure_at,false,!busy_ignored,probe_started);"
        ));
        // DET-03: the monitor's declarations date the draft from the first failed probe of the
        // run, counted or ignored, before the first counted failure.
        assert!(body
            .contains("first_symptom(&[failed_run_since,first_failure_at,Some(uplink_gone_at),])"));
        assert!(body.contains("first_symptom(&[failed_run_since,first_failure_at,core_since]),"));
        // Every reset of the streak forgets its first failure too, and every reset but the FIX-B
        // one forgets the run (DD-01: the adapter wake never touches the run anchor).
        assert_eq!(
            body.matches("consecutive_failures=0;").count(),
            body.matches("consecutive_failures=0;first_failure_at=None;")
                .count(),
            "a streak reset that keeps an old first failure"
        );
        assert_eq!(
            body.matches(
                "consecutive_failures=0;first_failure_at=None;failed_run_since=None;run_counted=0;run_ignored=0;"
            )
            .count()
                + 1,
            body.matches("consecutive_failures=0;first_failure_at=None;")
                .count(),
            "every streak reset but the FIX-B one also ends the run"
        );
    }

    #[test]
    fn the_streak_stamp_follows_the_count() {
        let t = std::time::Instant::now();
        let later = t + std::time::Duration::from_secs(7);
        let first = super::first_failure_after(None, false, true, t);
        assert_eq!(first, Some(t), "the first counted failure stamps its probe");
        assert_eq!(
            super::first_failure_after(first, false, true, later),
            Some(t)
        );
        assert_eq!(
            super::first_failure_after(first, false, false, later),
            Some(t)
        );
        assert_eq!(super::first_failure_after(None, false, false, later), None);
        assert_eq!(super::first_failure_after(first, true, false, later), None);
        assert_eq!(super::first_symptom(&[None, Some(later), Some(t)]), Some(t));
        assert_eq!(super::first_symptom(&[None, None]), None);
    }

    #[test]
    fn the_monitor_opens_the_draft_before_it_declares_the_drop() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        // The fast path opens before its recovery flow; the slow path's one open covers both the
        // internet-lost recovery and the tunnel-lost handoff.
        let first_open = body
            .find("open_drop_draft_at(")
            .expect("the monitor opens a draft");
        let first_recovery = body
            .find("run_recovery_flow(")
            .expect("the fast-path recovery");
        assert!(
            first_open < first_recovery,
            "the fast path opens before its recovery flow"
        );
        let slow_open = body
            .rfind("open_drop_draft_at(")
            .expect("the slow-path open");
        let slow_recovery = body
            .rfind("run_recovery_flow(")
            .expect("the slow-path recovery");
        let handoff = body
            .find("declare_offline_and_handoff(")
            .expect("the handoff");
        assert!(
            slow_open < slow_recovery && slow_open < handoff,
            "the draft opens before either slow-path branch runs"
        );
        assert!(
            body.contains("DropCause::CoreRecovery"),
            "a loss the core's own recovery mark declared reads as core recovery"
        );
        // The fast path: a confirmed uplink loss is an internet-lost drop.
        assert!(
            body.matches("open_drop_draft_at(").count() >= 2,
            "the uplink-loss fast path opens a draft too"
        );
        assert!(body.contains("DropCause::InternetLost"));
    }

    #[test]
    fn the_landing_closes_the_draft_with_the_action_it_derives() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_reconnect_supervisor"));
        let recovered = body
            .find("SupervisorOutcome::Recovered => {")
            .expect("the Recovered arm");
        let arm = &body[recovered..];
        assert!(
            arm.contains("landing_action("),
            "the action comes from the landing"
        );
        assert!(
            arm.contains("close_drop_draft("),
            "the landing closes the draft"
        );
    }

    #[test]
    fn closing_a_draft_builds_the_entry_and_records_it() {
        let body = body_of(&format!("{} {}(", "pub(crate) fn", "close_drop_draft"));
        assert!(
            body.contains("take_drop("),
            "closing goes through take_drop"
        );
        let record = body_of(&format!("{} {}(", "pub(crate) fn", "record_drop_draft"));
        assert!(
            record.contains("drop_journal::record_noting_http2("),
            "the entry is recorded"
        );
        assert!(
            record.contains("Some(app)"),
            "the window gets the drop-recorded event"
        );
    }
}

#[cfg(test)]
mod drop_summary_close_tests {
    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_give_up_closes_the_draft_before_the_terminal_error_is_written() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_reconnect_supervisor"));
        // Built at runtime: another guard counts the literal arm head in this very file.
        let head = format!(
            "SupervisorOutcome::{}{} | SupervisorOutcome::{}{} => {{",
            "Gave", "Up", "Terminal", "Failure"
        );
        let arm_at = body.find(head.as_str()).expect("the give-up arm");
        let arm = &body[arm_at..];
        let close = arm
            .find("close_drop_draft(&app, crate::drop_journal::DropAction::GaveUp, None)")
            .expect("the give-up closes the draft");
        let error = arm
            .find("VpnStatus::Error")
            .expect("the terminal Error write");
        assert!(
            close < error,
            "the summary closes before the terminal status write"
        );
    }

    #[test]
    fn the_recovery_timeout_closes_the_draft_too() {
        let body = body_of(&format!("{} {}(", "async fn", "run_recovery_flow"));
        let close = body
            .find("close_drop_draft(app, crate::drop_journal::DropAction::GaveUp, None)")
            .expect("the recovery timeout closes the draft");
        let timeout = body
            .find("RECOVERY_TIMEOUT_REASON.to_string()")
            .expect("the recovery-timeout write");
        assert!(close < timeout);
    }
}

#[cfg(test)]
mod planned_restart_tests {
    use super::*;

    fn q(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn a_planned_walk_keeps_only_the_origin() {
        let queue = q(&["c:/cfg/a.toml", "c:/cfg/b.toml", "c:/cfg/c.toml"]);
        assert_eq!(
            planned_queue(queue, "c:/cfg/a.toml", true),
            q(&["c:/cfg/a.toml"])
        );
    }

    #[test]
    fn a_planned_walk_matches_the_origin_by_its_canonical_key() {
        let queue = q(&["//?/C:/CFG/A.toml", "c:/cfg/b.toml"]);
        assert_eq!(
            planned_queue(queue, "c:/cfg/a.toml", true),
            q(&["//?/C:/CFG/A.toml"])
        );
    }

    #[test]
    fn a_walk_that_is_not_planned_is_left_alone() {
        let queue = q(&["c:/cfg/a.toml", "c:/cfg/b.toml"]);
        assert_eq!(planned_queue(queue.clone(), "c:/cfg/a.toml", false), queue);
    }

    #[test]
    fn a_planned_walk_without_the_origin_in_the_queue_still_tries_the_origin() {
        let queue = q(&["c:/cfg/b.toml", "c:/cfg/c.toml"]);
        assert_eq!(
            planned_queue(queue, "c:/cfg/a.toml", true),
            q(&["c:/cfg/a.toml"])
        );
    }

    #[test]
    fn every_automatic_reaction_consults_the_window() {
        let draft = body_of(&format!("{} {}(", "pub(crate) fn", "open_drop_draft_at"));
        assert!(
            draft.contains("in_planned_restart("),
            "no draft inside the window"
        );
        assert!(
            draft.contains("PLANNED_SUPPRESSED"),
            "the suppression says so once"
        );
        let handoff = body_of(&format!("{} {}(", "fn", "declare_offline_and_handoff"));
        assert!(
            handoff.contains("failover_queue_for_drop("),
            "the walk is cut to the origin"
        );
        let sidecar = include_str!("./sidecar.rs");
        assert!(
            sidecar.contains("connectivity::failover_queue_for_drop("),
            "the core-exit walk is cut to the origin too"
        );
    }

    #[test]
    fn the_suppression_phrase_is_fixed_and_carries_no_name() {
        assert_eq!(
            PLANNED_SUPPRESSED,
            "[connectivity] planned restart in progress - no failover and no drop summary (E-01)"
        );
    }
}

// -- 37.1-19 D-07: a core that recovers by itself, and the takeover that must not double it --

#[cfg(test)]
mod self_recovery_tests {
    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn a_declaration_adopts_an_open_self_recovery_draft_before_it_opens_one() {
        let body = body_of(&format!("{} {}(", "pub(crate) fn", "open_drop_draft_at"));
        let adopt = body
            .find("adopt_drop(")
            .expect("open_drop_draft adopts an open draft");
        let open = body
            .find("session_override::open_or_adopt_drop(")
            .expect("open_drop_draft opens or adopts in its final lock");
        assert!(
            adopt < open,
            "adoption comes first, so one interruption is one draft"
        );
        assert!(
            !body.contains("session_override::open_drop("),
            "the final lock never drops a declaration on the floor (LC-08)"
        );
    }

    #[test]
    fn the_self_recovery_open_checks_cheaply_before_it_reads_the_manifest() {
        let body = body_of(&format!(
            "{} {}(",
            "pub(crate) fn", "open_self_recovery_draft"
        ));
        let planned = body
            .find("in_planned_restart(")
            .expect("the planned window is checked");
        let build = body
            .find("drop_draft_at(")
            .expect("the draft is built by the shared builder");
        let open = body
            .find("session_override::open_self_recovery(")
            .expect("the draft is stored through the pure helper");
        assert!(planned < build, "repeated recovery lines read no manifest");
        assert!(
            build < open,
            "the lock is taken again only to store the built draft"
        );
        assert!(body.contains("DropCause::CoreRecovery"));
        // A restart that the panel asked for is no riddle.
        assert!(body.contains("if crate::ssh::restart::is_cutting() {"));
    }

    #[test]
    fn a_give_up_ends_the_session_stamp_under_the_same_lock_that_takes_the_draft() {
        let body = body_of(&format!("{} {}(", "pub(crate) fn", "close_drop_draft"));
        let gave_up = body
            .find("DropAction::GaveUp")
            .expect("the give-up is told apart");
        let ended = body
            .find("note_session_ended(")
            .expect("a give-up forgets the session start");
        let take = body.find("take_drop(").expect("the draft is taken");
        assert!(
            gave_up < ended && ended < take,
            "stamp cleared before the draft is taken"
        );
    }

    #[test]
    fn recording_a_taken_draft_is_its_own_function_and_closing_uses_it() {
        let record = body_of(&format!("{} {}(", "pub(crate) fn", "record_drop_draft"));
        assert!(
            record.contains("drop_journal::record_noting_http2("),
            "the entry is recorded"
        );
        assert!(
            record.contains("Some(app)"),
            "the window gets the drop-recorded event"
        );
        let close = body_of(&format!("{} {}(", "pub(crate) fn", "close_drop_draft"));
        assert!(
            close.contains("take_drop("),
            "closing goes through take_drop"
        );
        assert!(
            close.contains("record_drop_draft("),
            "closing records through the shared function"
        );
    }
}

/// DIAG-02: app.log keeps the decisions, not the routine.
#[cfg(test)]
mod probe_summary_tests {
    use super::*;

    fn body_of(head: &str) -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    /// The part of the file before its first test module: what ships.
    fn production_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        source[..end].to_string()
    }

    fn report(cycle: u32, fails: [u32; 6]) -> ProbeReport {
        let ids = [
            "dnsfree-1",
            "dnsfree-2",
            "dnsfree-3",
            "host-1",
            "host-2",
            "host-3",
        ];
        ProbeReport {
            results: ids
                .iter()
                .zip(fails)
                .map(|(&id, failing_cycles)| {
                    let passed = cycle >= failing_cycles;
                    EndpointResult {
                        id,
                        passed,
                        fail: (!passed).then_some(ProbeFail::Timeout),
                        direct: false,
                    }
                })
                .collect(),
        }
    }

    #[test]
    fn a_window_of_cycles_becomes_one_summary_line_and_resets() {
        let start = Instant::now();
        let mut stats = ProbeStats::new(start);
        // Endpoint k fails in its first N cycles; cycles 0 and 1 fail everywhere.
        let fails = [2, 3, 2, 4, 2, 5];
        for cycle in 0..80 {
            stats.record(&report(cycle, fails));
        }
        for _ in 0..3 {
            stats.note_link_event();
        }
        let line = stats.take_summary(start + PROBE_SUMMARY_INTERVAL);
        assert_eq!(
            line,
            "[connectivity] probes in the last 10 min: 78 cycles ok, 2 failed; dnsfree-1 ok 78/80 (timeout 2), dnsfree-2 ok 77/80 (timeout 3), dnsfree-3 ok 78/80 (timeout 2), host-1 ok 76/80 (timeout 4), host-2 ok 78/80 (timeout 2), host-3 ok 75/80 (timeout 5); link events 3"
        );
        // The window starts again from zero.
        let next = stats.take_summary(start + PROBE_SUMMARY_INTERVAL * 2);
        assert!(
            next.contains("0 cycles ok, 0 failed"),
            "counts were reset: {next}"
        );
        assert!(next.ends_with("link events 0"), "{next}");
    }

    #[test]
    fn the_summary_says_what_the_reports_of_windows_were_about() {
        assert_eq!(link_event_details(0, ""), "");
        assert_eq!(link_event_details(0, "virtual 298"), " (virtual 298)");
        assert_eq!(
            link_event_details(2, "virtual 298, Wi-Fi 3"),
            ", real changes 2 (virtual 298, Wi-Fi 3)"
        );
    }

    #[test]
    fn the_summary_is_due_at_ten_minutes_and_not_before() {
        let start = Instant::now();
        let stats = ProbeStats::new(start);
        assert!(!stats.due_summary(start));
        assert!(!stats.due_summary(start + Duration::from_secs(599)));
        assert!(stats.due_summary(start + PROBE_SUMMARY_INTERVAL));
        assert_eq!(PROBE_SUMMARY_INTERVAL, Duration::from_secs(600));
    }

    #[test]
    fn the_gate_cycle_counts_as_one_gate_endpoint() {
        let start = Instant::now();
        let mut stats = ProbeStats::new(start);
        stats.record(&ProbeReport::lenient(true));
        stats.record(&ProbeReport::lenient(false));
        let line = stats.take_summary(start + PROBE_SUMMARY_INTERVAL);
        assert!(
            line.contains("1 cycles ok, 1 failed; gate ok 1/2 (other 1); link events 0"),
            "{line}"
        );
    }

    #[test]
    fn the_summary_says_why_an_endpoint_failed_and_what_came_past_the_vpn() {
        let start = Instant::now();
        let mut stats = ProbeStats::new(start);
        let cycle = |passed: bool, direct: bool, fail: Option<ProbeFail>| ProbeReport {
            results: vec![
                EndpointResult {
                    id: "dnsfree-1",
                    passed: true,
                    fail: None,
                    direct: true,
                },
                EndpointResult {
                    id: "host-1",
                    passed,
                    fail,
                    direct,
                },
            ],
        };
        stats.record(&cycle(true, false, None));
        stats.record(&cycle(false, false, Some(ProbeFail::Timeout)));
        stats.record(&cycle(false, false, Some(ProbeFail::Reset)));
        stats.record(&cycle(false, false, Some(ProbeFail::Reset)));
        stats.record(&cycle(true, true, None));
        let line = stats.take_summary(start + PROBE_SUMMARY_INTERVAL);
        assert_eq!(
            line,
            "[connectivity] probes in the last 10 min: 5 cycles ok, 0 failed, 4 ok past the VPN only; dnsfree-1 ok 5/5, host-1 ok 2/5 (reset 2, timeout 1); link events 0"
        );
    }

    #[test]
    fn a_partial_window_is_flushed_with_its_real_length_and_an_empty_one_is_not() {
        let start = Instant::now();
        let mut stats = ProbeStats::new(start);
        assert_eq!(stats.flush(start + Duration::from_secs(300)), None);
        stats.record(&ProbeReport::lenient(true));
        let line = stats
            .flush(start + Duration::from_secs(300 + 900))
            .expect("a window with cycles is flushed");
        assert!(line.starts_with("[connectivity] probes in the last 15 min: "));
        assert_eq!(stats.flush(start + Duration::from_secs(2100)), None);
    }

    #[test]
    fn the_run_end_line_states_duration_and_counts() {
        assert_eq!(
            run_end_line(Duration::from_secs(31), 1, 3),
            "[connectivity] probes pass again after 31 s of failures: counted 1, ignored 3"
        );
    }

    #[test]
    fn the_summary_and_run_lines_carry_ids_and_counts_only() {
        // L-20 / T-37.2-31: no URL, host or address can reach these lines.
        let start = Instant::now();
        let mut stats = ProbeStats::new(start);
        stats.record(&report(5, [2, 3, 2, 4, 2, 5]));
        let line = stats.take_summary(start + PROBE_SUMMARY_INTERVAL);
        for forbidden in ["http", "://", ".com", ".net", ".ru"] {
            assert!(!line.contains(forbidden), "{forbidden} in {line}");
        }
    }

    #[test]
    fn a_passing_endpoint_writes_no_line_of_its_own() {
        let shipped = production_source();
        let body = shipped
            .split(&format!("{} {}(", "async fn", "probe_endpoint"))
            .nth(1)
            .expect("probe_endpoint exists");
        let body = &body[..body.find("\n}\n").expect("end of probe_endpoint")];
        assert!(
            !body.contains("log_app"),
            "the summary replaces the per-endpoint OK line"
        );
        let non_comment: Vec<&str> = shipped
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("Tunnel probe") && l.contains("=> OK"))
            .collect();
        assert!(non_comment.is_empty(), "{non_comment:?}");
    }

    #[test]
    fn the_monitor_feeds_the_stats_and_writes_the_run_end_on_the_first_pass() {
        let body = body_of(&format!("{} {}(", "pub fn", "start_monitor"));
        assert!(body.contains("probe_stats.record(&report)"));
        assert!(body.contains("probe_stats.record(&ProbeReport::lenient(alive))"));
        assert!(body.contains("probe_stats.note_link_event()"));
        assert!(body.contains("probe_stats.due_summary("));
        let pass = body
            .find("if online {")
            .expect("the pass path of the monitor");
        let run_end = body.find("run_end_line(").expect("the run end line");
        let cleared = body[pass..]
            .find("failed_run_since = None;")
            .expect("the pass path clears the anchor")
            + pass;
        assert!(
            pass < run_end && run_end < cleared,
            "the run end is written before the anchor is cleared"
        );
    }
}

/// DIAG-02 / FINDINGS «Misleading lines»: the adapter line and the two lines that contradicted the
/// next thing the app did.
#[cfg(test)]
mod log_wording_tests {
    use super::*;
    use crate::lifecycle::WalkKind;

    fn production_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        source[..end].to_string()
    }

    fn pair(ip: &str, gateway: &str) -> (String, String) {
        (ip.to_string(), gateway.to_string())
    }

    #[test]
    fn the_adapter_line_is_written_only_when_the_address_or_gateway_changed() {
        let a = pair("192.0.2.10", "192.0.2.1");
        assert!(adapter_changed(None, &a), "the first adapter is a change");
        assert!(!adapter_changed(Some(&a), &a));
        assert!(adapter_changed(Some(&a), &pair("192.0.2.11", "192.0.2.1")));
        assert!(adapter_changed(
            Some(&a),
            &pair("192.0.2.10", "192.0.2.254")
        ));
        assert_eq!(
            ADAPTER_CHANGED_LINE,
            "[connectivity] physical adapter changed"
        );
        assert!(!ADAPTER_CHANGED_LINE.contains("ip="), "never the values");
    }

    #[test]
    fn the_masked_adapter_line_is_gone_and_the_finder_uses_the_change_check() {
        let shipped = production_source();
        assert_eq!(
            shipped.matches("Physical adapter: ip=").count(),
            0,
            "the fully masked line says nothing"
        );
        let body = shipped
            .split(&format!("{} {}(", "fn", "find_physical_adapter"))
            .nth(1)
            .expect("find_physical_adapter exists");
        let body = &body[..body.find("\n}\n").expect("end of the finder")];
        assert!(body.contains("adapter_changed("));
        assert!(body.contains("ADAPTER_CHANGED_LINE"));
        assert!(
            !body.contains("{}, gateway"),
            "no address or gateway in a line"
        );
    }

    #[test]
    fn a_hyper_v_switch_and_a_dial_up_connection_are_a_way_out() {
        let hyper_v = "Hyper-V Virtual Ethernet Adapter";
        assert!(is_other_uplink(true, false, hyper_v, true, true));
        assert!(is_other_uplink(true, true, "WAN Miniport", true, false));
        // The inner switch of virtual machines, and whatever is down or has no address.
        assert!(!is_other_uplink(true, false, hyper_v, true, false));
        assert!(!is_other_uplink(false, false, hyper_v, true, true));
        assert!(!is_other_uplink(true, true, "WAN Miniport", false, false));
        // The tunnel itself and other VPN programs never count.
        for other in [
            "wintun Tunnel",
            "TAP-Windows Adapter V9",
            "VPN Client Adapter",
        ] {
            assert!(!is_other_uplink(true, false, other, true, true), "{other}");
        }
    }

    #[test]
    fn the_adapters_of_vpn_programs_and_virtual_machines_are_known_by_name() {
        for name in [
            "TrustTunnel Wintun Userspace Tunnel",
            "TAP-Windows Adapter V9",
            "Some VPN Adapter",
            "Hyper-V Virtual Ethernet Adapter",
        ] {
            assert!(named_virtual(name), "{name}");
        }
        for name in [
            "Intel(R) Wi-Fi 6 AX201 160MHz",
            "Realtek PCIe GbE Family Controller",
            "Remote NDIS based Internet Sharing Device",
        ] {
            assert!(!named_virtual(name), "{name}");
        }
    }

    #[test]
    fn the_skip_line_after_a_declaration_says_the_vpn_reconnected() {
        assert_eq!(
            skip_cycle_line(true),
            "[connectivity] VPN reconnected \u{2014} skipping first check cycle"
        );
        assert_eq!(
            skip_cycle_line(false),
            "[connectivity] VPN just connected \u{2014} skipping first check cycle"
        );
    }

    #[test]
    fn the_monitor_marks_every_declaration_and_clears_the_mark_at_the_skip_line() {
        let source = production_source();
        let body = source
            .split(&format!("{} {}(", "pub fn", "start_monitor"))
            .nth(1)
            .expect("start_monitor exists");
        let body: String = body[..body.find("\n}\n").expect("end of the monitor")]
            .split_whitespace()
            .collect();
        // Fast uplink loss, internet-lost recovery, tunnel-lost handoff and the fallback wait.
        assert_eq!(body.matches("declared_since_connect=true;").count(), 4);
        assert!(body.contains("skip_cycle_line(after_declaration)"));
        assert!(body.contains("declared_since_connect=false;"));
    }

    #[test]
    fn the_origin_note_follows_what_the_walk_really_does() {
        assert!(origin_note(WalkKind::ServerDrop, true).contains("the origin is tried first"));
        assert!(!origin_note(WalkKind::ServerDrop, true).contains("skipped"));
        assert_eq!(
            origin_note(WalkKind::ServerDrop, false),
            "the origin is skipped (it just went silent)"
        );
        assert_eq!(
            origin_note(WalkKind::SessionLoss, true),
            "the origin is tried first, once (it accepts a connection when asked directly)"
        );
        assert!(origin_note(WalkKind::RepeatedLoss, true).contains("tried last, once"));
        assert_eq!(
            origin_note(WalkKind::LocalProcessDeath, true),
            "the origin is retried in full FIRST (local process death)"
        );
        assert_eq!(
            origin_note(WalkKind::Retry, true),
            "the origin is tried FIRST, once (user retry)"
        );
    }

    #[test]
    fn the_walk_computes_the_note_from_its_real_first_step() {
        let shipped = production_source();
        assert!(shipped.contains("origin_note(kind, origin_first)"));
        assert!(
            shipped.contains("origin_first = plan.first().is_some_and(|step| step.attempts > 0)")
        );
        assert_eq!(
            shipped.matches("the origin is skipped").count(),
            1,
            "the skipped text lives only in origin_note"
        );
    }
}

/// DIAG-01 / L-10: every new drop keeps the core's last minutes before the core is stopped.
#[cfg(test)]
mod drop_excerpt_tests {
    use super::*;
    use chrono::TimeZone;

    fn production_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        source[..end].to_string()
    }

    /// The body of one shipped function, whitespace removed so a rustfmt rewrap cannot break a guard.
    fn stripped_body(head: &str) -> String {
        let source = production_source();
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect()
    }

    const REQUEST: &str = "request_core_snapshot(crate::logging::ExcerptKind::Drop,";

    #[test]
    fn the_excerpt_reaches_back_as_far_as_the_core_ring_holds() {
        let symptom = chrono::Local
            .with_ymd_and_hms(2026, 11, 4, 12, 0, 0)
            .single()
            .expect("a local time");
        let since = excerpt_since(symptom);
        assert_eq!(symptom - since, chrono::Duration::seconds(180));
        assert_eq!(
            (symptom - since).to_std().expect("positive"),
            crate::logging::CORE_RING_MAX_AGE,
            "the lead is the ring's age, not the report's shorter 60 s lead"
        );
    }

    #[test]
    fn the_local_time_of_a_symptom_counts_back_from_now() {
        let now = Instant::now();
        let now_local = chrono::Local
            .with_ymd_and_hms(2026, 11, 4, 12, 0, 0)
            .single()
            .expect("a local time");
        let seven = now.checked_sub(Duration::from_secs(7)).expect("an instant");
        assert_eq!(
            local_time_of(Some(seven), now, now_local),
            now_local - chrono::Duration::seconds(7)
        );
        assert_eq!(local_time_of(None, now, now_local), now_local);
        // A symptom later than now is read as now.
        assert_eq!(
            local_time_of(Some(now + Duration::from_secs(5)), now, now_local),
            now_local
        );
    }

    #[test]
    fn a_declared_draft_requests_its_excerpt_only_when_it_was_stored() {
        let body = stripped_body(&format!("{} {}(", "pub(crate) fn", "open_drop_draft_at"));
        let planned = body.find("ifplanned{").expect("the planned-restart return");
        let adopted = body.find("ifalready_open{").expect("the adoption return");
        let stored = body
            .find("session_override::open_or_adopt_drop(")
            .expect("the final lock that stores or adopts");
        let request = body.find(REQUEST).expect("the excerpt request");
        assert!(
            planned < adopted && adopted < stored && stored < request,
            "the request comes after the planned and adopted returns and the store"
        );
        assert_eq!(body.matches(REQUEST).count(), 1, "one request per opener");
        // open_or_adopt_drop answers false when the draft was adopted: no request then.
        assert!(
            body[..stored].ends_with("ifcrate::") && body[stored..request].contains("){"),
            "the request sits inside the branch of a stored draft"
        );
        assert!(body.contains("excerpt_since("));
    }

    #[test]
    fn a_self_recovery_draft_requests_its_excerpt_after_it_opened() {
        let body = stripped_body(&format!(
            "{} {}(",
            "pub(crate) fn", "open_self_recovery_draft"
        ));
        let opened = body
            .find("session_override::open_self_recovery(")
            .expect("the draft is stored");
        let request = body.find(REQUEST).expect("the excerpt request");
        assert!(opened < request, "the request follows a successful open");
        assert!(body.contains("excerpt_since("));
    }

    #[test]
    fn the_request_never_waits_and_the_monitor_opens_before_it_stops_the_core() {
        let source = production_source();
        let monitor = source
            .split(&format!("{} {}(", "pub fn", "start_monitor"))
            .nth(1)
            .expect("start_monitor exists");
        let monitor = &monitor[..monitor.find("\n}\n").expect("end of the monitor")];
        let mut from = 0;
        let mut opens = 0;
        while let Some(at) = monitor[from..].find("open_drop_draft_at(") {
            let open = from + at;
            let rest = &monitor[open..];
            let stop = ["run_recovery_flow(", "declare_offline_and_handoff("]
                .iter()
                .filter_map(|call| rest.find(call))
                .min()
                .expect("a recovery or handoff call follows every open");
            assert!(
                !rest[..stop].contains(".await"),
                "nothing is awaited between the open and the core's stop"
            );
            opens += 1;
            from = open + 1;
        }
        assert_eq!(opens, 2, "the fast path and the slow path");
    }
}

// -- 37.2-18 D-05 / D-17: failed-probe runs the app did not act on become near-drops --

#[cfg(test)]
mod near_drop_tests {
    use super::*;

    fn production_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        source[..end].to_string()
    }

    /// The body of the monitor with all whitespace removed, so a rustfmt rewrap cannot break a guard.
    fn monitor() -> String {
        let source = production_source();
        let from_head = source
            .split(&format!("{} {}(", "pub fn", "start_monitor"))
            .nth(1)
            .expect("start_monitor exists");
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect()
    }

    fn secs(base: Instant, n: u64) -> Instant {
        base + Duration::from_secs(n)
    }

    #[test]
    fn a_run_of_25_s_closes_after_the_merge_gap_and_is_given_out_once() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 25 + 59)),
            None,
            "still inside the merge gap"
        );
        assert_eq!(
            episode.on_pass_tick(secs(t0, 25 + 70)),
            Some((t0, secs(t0, 25)))
        );
        assert_eq!(episode.on_pass_tick(secs(t0, 25 + 80)), None, "once only");
    }

    #[test]
    fn a_run_of_19_s_opens_nothing_and_20_s_is_enough() {
        let t0 = Instant::now();
        let mut short = NearDropEpisode::default();
        short.on_run_end(t0, secs(t0, 19));
        assert_eq!(short.on_pass_tick(secs(t0, 200)), None);
        assert_eq!(short.take(), None);
        let mut exact = NearDropEpisode::default();
        exact.on_run_end(t0, secs(t0, 20));
        assert_eq!(exact.on_pass_tick(secs(t0, 200)), Some((t0, secs(t0, 20))));
    }

    #[test]
    fn runs_separated_by_a_short_pass_merge_into_one_episode() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        // A 40 s pass, then a 30 s run.
        episode.on_run_end(secs(t0, 65), secs(t0, 95));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 95 + 61)),
            Some((t0, secs(t0, 95)))
        );
    }

    #[test]
    fn a_short_run_inside_an_open_episode_does_not_extend_it() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        episode.on_run_end(secs(t0, 40), secs(t0, 50));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 200)),
            Some((t0, secs(t0, 25)))
        );
    }

    #[test]
    fn runs_separated_by_70_s_give_two_episodes() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        episode.on_run_end(secs(t0, 95), secs(t0, 125));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 126)),
            Some((t0, secs(t0, 25))),
            "the first one was pushed out by the unmergeable run"
        );
        assert_eq!(
            episode.on_pass_tick(secs(t0, 125 + 61)),
            Some((secs(t0, 95), secs(t0, 125)))
        );
        assert_eq!(episode.on_pass_tick(secs(t0, 400)), None);
    }

    #[test]
    fn a_closed_episode_does_not_swallow_the_next_one() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 25 + 70)),
            Some((t0, secs(t0, 25)))
        );
        episode.on_run_end(secs(t0, 120), secs(t0, 150));
        assert_eq!(
            episode.on_pass_tick(secs(t0, 150 + 60)),
            Some((secs(t0, 120), secs(t0, 150)))
        );
    }

    #[test]
    fn take_gives_the_open_episode_and_clear_forgets_it() {
        let t0 = Instant::now();
        let mut episode = NearDropEpisode::default();
        episode.on_run_end(t0, secs(t0, 25));
        assert_eq!(episode.take(), Some((t0, secs(t0, 25))));
        assert_eq!(episode.take(), None);
        episode.on_run_end(t0, secs(t0, 30));
        episode.clear();
        assert_eq!(episode.take(), None);
        assert_eq!(episode.on_pass_tick(secs(t0, 300)), None);
    }

    #[test]
    fn the_near_drop_line_is_fixed_text_and_a_number() {
        assert_eq!(
            near_drop_line(Duration::from_secs(31)),
            "[connectivity] near-drop: probes failed for 31 s, the connection was kept (D-05)"
        );
    }

    #[test]
    fn the_near_drop_excerpt_starts_15_s_before_the_run() {
        use chrono::TimeZone;
        let start = chrono::Local
            .with_ymd_and_hms(2026, 11, 4, 3, 10, 0)
            .single()
            .expect("a local time");
        assert_eq!(
            near_drop_excerpt_since(start),
            start - chrono::Duration::seconds(15)
        );
        assert_eq!(NEAR_DROP_EXCERPT_LEAD, Duration::from_secs(15));
    }

    #[test]
    fn the_monitor_hands_a_run_to_the_episode_before_the_anchor_is_cleared() {
        let monitor = monitor();
        assert!(monitor.contains("letmutnear=NearDropEpisode::default();"));
        let pass = monitor.find("ifonline{").expect("the pass path");
        let run_end = monitor[pass..]
            .find("near.on_run_end(run_start,probe_started)")
            .expect("a failed run that ends in a pass reaches the episode")
            + pass;
        let tick = monitor[pass..]
            .find("near.on_pass_tick(")
            .expect("every passed probe ticks the episode")
            + pass;
        let cleared = monitor[pass..]
            .find("failed_run_since=None;")
            .expect("the pass path clears the anchor")
            + pass;
        assert!(
            run_end < cleared && tick < cleared,
            "the run is handed over before its anchor is cleared"
        );
        assert!(monitor.contains("record_near_drop("));
    }

    #[test]
    fn the_writer_records_the_entry_then_asks_for_a_short_excerpt() {
        let writer: String = production_source()
            .split("fn record_near_drop(")
            .nth(1)
            .expect("the writer exists")
            .split("\n}\n")
            .next()
            .expect("its body")
            .split_whitespace()
            .collect();
        let entry = writer.find("near_drop_entry(").expect("the entry builder");
        let record = writer
            .find("drop_journal::record(&entry,Some(app))")
            .expect("written through the journal");
        let excerpt = writer
            .find("request_core_snapshot(crate::logging::ExcerptKind::NearDrop,")
            .expect("the near-drop excerpt is requested");
        assert!(entry < record && record < excerpt);
        assert!(writer.contains("near_drop_line("));
        assert!(writer.contains("near_drop_excerpt_since("));
        // D-06: no notice, no event, no plate, no card change.
        assert!(!writer.contains("drop-recorded"));
        assert!(!writer.contains(".emit("));
    }
}

// -- 37.2-18 D-17 / DD-06 / DD-07: where no near-drop is written --

#[cfg(test)]
mod near_drop_rule_tests {
    use super::*;

    fn monitor() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        let production = &source[..end];
        let from_head = production
            .split(&format!("{} {}(", "pub fn", "start_monitor"))
            .nth(1)
            .expect("start_monitor exists");
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect()
    }

    #[test]
    fn a_warm_up_run_is_no_near_drop() {
        // DD-06 (a): the Kill Switch blocks probes until the first pass, by design.
        assert!(!near_drop_due(false, false, 0));
    }

    #[test]
    fn a_run_that_ends_in_a_planned_restart_is_no_near_drop() {
        // DD-06 (b): the planned entry is the summary of that restart.
        assert!(!near_drop_due(true, true, 0));
    }

    #[test]
    fn a_run_during_which_a_drop_opened_is_no_near_drop() {
        // DD-07: the drop already tells this story, with one number.
        assert!(!near_drop_due(true, false, 1));
        assert!(!near_drop_due(true, false, 3));
    }

    #[test]
    fn a_clear_run_of_a_working_session_is_a_near_drop() {
        assert!(near_drop_due(true, false, 0));
    }

    #[test]
    fn the_vpn_down_branch_and_the_resume_re_baseline_forget_the_episode() {
        let monitor = monitor();
        // DD-06 (c): sleep or a VPN-down gap is not a near-drop; both places clear the anchor
        // without writing, and now clear the episode next to it.
        let down = monitor.find("if!vpn_up{").expect("the VPN-down branch");
        let down_end = down + monitor[down..].find("continue;").expect("it continues");
        assert!(monitor[down..down_end].contains("near.clear();"));
        let resume = monitor.find("ifresumed{").expect("the resume re-baseline");
        let resume_end = resume
            + monitor[resume..]
                .find("letonline_now=")
                .expect("its immediate re-check");
        assert!(monitor[resume..resume_end].contains("near.clear();"));
        assert!(!monitor[down..down_end].contains("near.take()"));
        assert!(!monitor[resume..resume_end].contains("record_near_drop("));
    }

    #[test]
    fn the_run_end_rules_are_read_once_under_one_lock_and_the_warm_up_flag_is_remembered() {
        let monitor = monitor();
        assert!(monitor.contains("letmutrun_warm_up_done=false;"));
        assert!(monitor.contains("letmutrun_seq_start:u64=0;"));
        // The facts are taken when the run is first set, before the pass that arms detection.
        let set = monitor
            .find("run_warm_up_done=first_probe_success;")
            .expect("remembered at the run start");
        let arm = monitor
            .find("first_probe_success=true;")
            .expect("the pass arms detection");
        assert!(set < arm);
        assert!(monitor.contains("run_seq_start=drop_opened_seq_now(&app);"));
        // near.on_run_end only runs behind the pure rule.
        let call = monitor
            .find("near.on_run_end(")
            .expect("the run reaches the episode");
        let rule = monitor[..call]
            .rfind("near_drop_due(run_warm_up_done,")
            .expect("the pure rule guards the call");
        assert!(
            call - rule < 400,
            "the rule sits directly in front of the call"
        );
        assert!(monitor.contains("run_end_facts(&app,"));
    }
}

// -- 37.2-18 DET-03 / DD-07 / DD-08: one event, one entry, one number --

#[cfg(test)]
mod run_dating_tests {
    fn production_source() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let end = source
            .find(&format!("{}[cfg(test)]", "#"))
            .expect("a test module");
        source[..end].to_string()
    }

    fn stripped_body(head: &str) -> String {
        let source = production_source();
        let from_head = source
            .split(head)
            .nth(1)
            .unwrap_or_else(|| panic!("`{head}` exists"));
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect()
    }

    #[test]
    fn the_monitor_mirrors_its_run_anchor_at_every_change() {
        let monitor = stripped_body(&format!("{} {}(", "pub fn", "start_monitor"));
        let clears = monitor
            .matches("failed_run_since=None;run_counted=0;run_ignored=0;")
            .count();
        assert!(clears >= 7, "the seven places that end the run");
        assert_eq!(
            monitor.matches("mirror_probe_run(&app,None);").count(),
            clears,
            "every end of the run clears the shared anchor too"
        );
        assert!(
            monitor.contains("mirror_probe_run(&app,failed_run_since);"),
            "the first failed probe of a run sets it"
        );
    }

    #[test]
    fn the_uplink_fast_path_opens_its_draft_before_the_shared_anchor_is_cleared() {
        let monitor = stripped_body(&format!("{} {}(", "pub fn", "start_monitor"));
        let open = monitor
            .find("DropCause::InternetLost,symptom,);")
            .expect("the fast path opens its draft");
        let cleared = monitor[open..]
            .find("mirror_probe_run(&app,None);")
            .expect("and clears the mirror after it");
        assert!(cleared > 0);
    }

    #[test]
    fn both_other_openers_date_their_draft_through_the_shared_anchor() {
        let declared = stripped_body(&format!("{} {}(", "pub(crate) fn", "open_drop_draft_at"));
        assert!(declared.contains("draft_symptom(&ctx,first_symptom)"));
        assert!(declared.contains("adopt_drop(&mutctx,cause,symptom)"));
        let recovery = stripped_body(&format!(
            "{} {}(",
            "pub(crate) fn", "open_self_recovery_draft"
        ));
        assert!(recovery.contains("draft_symptom(&ctx,None)"));
    }

    #[test]
    fn the_streak_stamp_keeps_its_counted_rule_and_the_comments_name_the_run() {
        let source = production_source();
        let doc = source
            .split("pub(crate) fn first_failure_after(")
            .next()
            .expect("the function exists");
        let doc = &doc[doc.len().saturating_sub(900)..];
        assert!(doc.contains("DET-03"), "the LC-04 doc names the new rule");
        assert!(doc.contains("failed_run_since"));
    }
}

#[cfg(test)]
mod hold_wiring_tests {
    use super::*;
    use crate::kill_switch_hold::{GiveUpPath, HoldDecision};
    use crate::session_override::{ProfileProtocol, ProfileValues};

    /// Production text: everything before the first test module, comment lines dropped.
    fn production() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn values(killswitch: bool) -> ProfileValues {
        ProfileValues {
            killswitch,
            lan_allowed: false,
            protocol: ProfileProtocol::Auto,
        }
    }

    #[test]
    fn hold_wiring_hold_facts_read_the_lost_session_profile() {
        let on = values(true);
        let off = values(false);
        let f = hold_facts_for(GiveUpPath::SupervisorGaveUp, true, Some(&on), false, false);
        assert!(f.profile_killswitch && f.session_connected_once);
        assert_eq!(
            crate::kill_switch_hold::hold_decision(&f),
            HoldDecision::Hold
        );
        let f = hold_facts_for(GiveUpPath::SupervisorGaveUp, true, Some(&off), false, false);
        assert!(!f.profile_killswitch, "the profile's own value, E-02");
        let f = hold_facts_for(GiveUpPath::SupervisorGaveUp, true, None, false, false);
        assert!(!f.profile_killswitch, "unknown profile never holds");
        let f = hold_facts_for(
            GiveUpPath::AdapterNeverReturned,
            false,
            Some(&on),
            true,
            true,
        );
        assert!(!f.session_connected_once && f.terminal_reason && f.user_release);
        assert_eq!(f.path, GiveUpPath::AdapterNeverReturned);
    }

    #[test]
    fn hold_wiring_start_hold_core_stamps_before_spawning() {
        let text = production();
        let from = text
            .find(&["pub(crate) async fn ", "start_hold_core("].concat())
            .expect("start_hold_core exists");
        let body = &text[from..];
        let body = &body[..body.find("\n}\n").expect("end of start_hold_core")];
        let mark = body.find("mark_hold_core_start(").expect("it stamps");
        let spawn = body.find("respawn_sidecar(").expect("it spawns");
        assert!(mark < spawn, "stamp first, then spawn");
        assert!(
            !body[mark..spawn].contains("return"),
            "no early return between the stamp and the spawn"
        );
        let wait = body
            .find("wait_for_way_out(app, generation, None)")
            .expect("it waits for a network, however long");
        assert!(
            wait < mark,
            "the core that has the block stays until a new one can start"
        );
    }

    /// The same for an attempt of the reconnect supervisor: its respawn kills the old core first.
    #[test]
    fn no_candidate_is_started_while_the_pc_has_no_network() {
        let text = production();
        let from = text.find("let try_connect = {").expect("one attempt");
        let attempt = &text[from..];
        let wait = attempt
            .find("wait_for_way_out(&app, generation, network_wait).await")
            .expect("it waits");
        let start = attempt.find("respawn_and_wait(").expect("it starts a core");
        assert!(wait < start);
        let limit = &text[text.find("let network_wait = match").expect("the limit")..from];
        let limit: String = limit.split_whitespace().collect();
        assert!(limit.contains("HoldDecision::Hold=>None,"));
        assert!(limit.contains("HoldDecision::Release=>Some(NETWORK_WAIT_POLLS),"));
        assert_eq!(
            WAY_OUT_POLL * NETWORK_WAIT_POLLS,
            Duration::from_secs(300),
            "as long as the recovery flow waits"
        );
    }

    #[tokio::test]
    async fn the_wait_for_a_network_ends_with_the_network_the_limit_or_the_session() {
        use std::cell::Cell;
        async fn wait(back: Option<u32>, ours: u32, limit: Option<u32>) -> (WayOut, u32, bool) {
            wait_with(|look| back.is_some_and(|back| look > back), ours, limit).await
        }
        async fn wait_with(
            network: impl Fn(u32) -> bool,
            ours: u32,
            limit: Option<u32>,
        ) -> (WayOut, u32, bool) {
            let (looks, asked, said) = (Cell::new(0), Cell::new(0), Cell::new(false));
            let present = || {
                looks.set(looks.get() + 1);
                network(looks.get())
            };
            let still = || {
                asked.set(asked.get() + 1);
                asked.get() <= ours
            };
            let zero = Duration::ZERO;
            let end = poll_for_way_out(present, still, || said.set(true), limit, zero, zero);
            (end.await, looks.get(), said.get())
        }
        let always = u32::MAX;
        assert_eq!(
            wait(Some(0), always, None).await,
            (WayOut::Present, 1, false)
        );
        assert_eq!(
            wait(Some(3), always, None).await,
            (WayOut::Returned, 5, true),
            "the second look says that it stays"
        );
        assert_eq!(
            wait_with(|look| look == 3 || look > 6, always, None).await,
            (WayOut::Returned, 8, true),
            "a Wi-Fi that shows up for a moment is no network"
        );
        assert_eq!(
            wait(None, always, Some(5)).await,
            (WayOut::TimedOut, 6, true),
            "the first look is not a wait"
        );
        assert_eq!(wait(None, 3, None).await, (WayOut::NotOurs, 3, true));
        assert_eq!(
            wait(Some(0), 0, None).await,
            (WayOut::NotOurs, 0, false),
            "a session that is over writes nothing"
        );
    }

    #[test]
    fn hold_wiring_gave_up_arm_consults_hold_decision_before_the_error_write() {
        let text = production();
        let from = text
            .find(
                &[
                    "SupervisorOutcome::GaveUp | ",
                    "SupervisorOutcome::TerminalFailure => {",
                ]
                .concat(),
            )
            .expect("the give-up arm");
        let arm = &text[from..];
        let arm = &arm[..arm.find("\n}\n").unwrap_or(arm.len())];
        assert!(arm.contains("supervisor_hold_facts("));
        let everywhere = arm
            .find("crate::lifecycle::fails_on_every_server")
            .expect("after a walk only what fails everywhere is terminal");
        let start = arm.find("start_hold_core(").expect("the arm can hold");
        let decide = arm.find("hold_decision(").expect("the arm asks the rule");
        let error = arm.find("VpnStatus::Error").expect("today's Error stays");
        let teardown = arm
            .find("teardown_session_sidecar(&app).await")
            .expect("today's teardown stays");
        assert!(decide < start && decide < error && decide < teardown);
        assert!(everywhere < decide);
    }
}

#[cfg(test)]
mod hold_wiring_site_tests {
    /// Production text of a source file: everything before its first test module, comment lines
    /// dropped, so a word in a comment never satisfies a scan.
    fn production(source: &str) -> String {
        source
            .replace("\r\n", "\n")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn connectivity() -> String {
        production(include_str!("./connectivity.rs"))
    }

    /// The `hold_decision(` call that belongs to the site naming `path`: the last one before it.
    /// Asserts that it comes before every marker in `after` (searched from the path onward).
    fn decision_before(text: &str, path: &str, after: &[&str]) {
        let at = text
            .find(path)
            .unwrap_or_else(|| panic!("the site `{path}` is gone"));
        let call = text[..at]
            .rfind("hold_decision(")
            .unwrap_or_else(|| panic!("`{path}` is not passed to hold_decision"));
        assert!(
            at - call < 400,
            "the hold_decision call for `{path}` must sit right at the site"
        );
        for marker in after {
            let m = text[at..]
                .find(marker)
                .unwrap_or_else(|| panic!("`{marker}` not found after `{path}`"));
            assert!(
                call < at + m,
                "the rule is asked before `{marker}` at `{path}`"
            );
        }
    }

    #[test]
    fn hold_wiring_every_give_up_site_names_its_path() {
        let conn = connectivity();
        for path in [
            "GiveUpPath::RecoveryNoConfig",
            "GiveUpPath::AdapterNeverReturned",
            "GiveUpPath::SupervisorAborted",
            "GiveUpPath::SupervisorGaveUp",
        ] {
            assert_eq!(conn.matches(path).count(), 1, "{path} in connectivity.rs");
        }
        let side = production(include_str!("./sidecar.rs"));
        assert_eq!(side.matches("GiveUpPath::SidecarTerminated").count(), 1);
        let vpn = production(include_str!("./commands/vpn.rs"));
        assert_eq!(vpn.matches("GiveUpPath::ConnectTimeout").count(), 1);

        decision_before(
            &conn,
            "GiveUpPath::RecoveryNoConfig",
            &["VpnStatus::Disconnected", "teardown_session_sidecar("],
        );
        decision_before(
            &conn,
            "GiveUpPath::AdapterNeverReturned",
            &["RECOVERY_TIMEOUT_REASON", "teardown_session_sidecar("],
        );
        decision_before(
            &conn,
            "GiveUpPath::SupervisorAborted",
            &["teardown_session_sidecar("],
        );
        decision_before(
            &side,
            "GiveUpPath::SidecarTerminated",
            &["VpnStatus::Error", "teardown_in_background("],
        );
        decision_before(&vpn, "GiveUpPath::ConnectTimeout", &["child.end_now()"]);
    }

    /// The core that runs has the block. A new one ends at once while the PC has no network, and
    /// the start would have killed the old one: the block would be gone.
    #[test]
    fn hold_wiring_adapter_never_returned_leaves_the_core_alone_and_waits_on() {
        let conn = connectivity();
        let site = conn
            .find("GiveUpPath::AdapterNeverReturned")
            .expect("the adapter-never-returned site");
        let after = &conn[site..];
        let holds = after.find("HoldDecision::Hold").expect("the hold");
        let on = after.find("continue;").expect("the wait goes on");
        let error = after
            .find("RECOVERY_TIMEOUT_REASON")
            .expect("the release keeps today's Error");
        assert!(holds < on && on < error);
        for act in [
            "start_hold_core(",
            "teardown_session_sidecar(",
            "set_vpn_status(",
            "close_drop_draft(",
            ".emit(",
        ] {
            assert!(!after[..on].contains(act), "`{act}` while the PC waits");
        }
    }

    #[test]
    fn hold_wiring_restart_helpers_spawn_off_the_reader_task() {
        // The reader task of a core must not await a function whose future contains the spawn of
        // the next core: the type would be recursive. Both helpers are sync fns that spawn.
        let conn = connectivity();
        for name in [
            "pub(crate) fn restart_hold_core(",
            "pub(crate) fn teardown_in_background(",
        ] {
            let from = conn.find(name).unwrap_or_else(|| panic!("{name} is gone"));
            let body = &conn[from..];
            let body = &body[..body.find("\n}\n").expect("end of the helper")];
            assert!(
                body.contains("tauri::async_runtime::spawn("),
                "{name} spawns its own task"
            );
        }
    }
}

#[cfg(test)]
mod held_monitor_tests {
    use super::*;
    use crate::sidecar::CoreStateLineClock;

    fn production() -> String {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_after(src: &str, head: &str) -> String {
        let from = src.find(head).unwrap_or_else(|| panic!("`{head}` is gone"));
        let rest = &src[from..];
        rest[..rest.find("\n}\n").expect("end of the function")].to_string()
    }

    #[test]
    fn the_held_step_decision_table() {
        let t = Instant::now();
        let now = t + Duration::from_secs(1000);
        let s = Duration::from_secs;
        assert_eq!(
            held_monitor_step(true, Some(s(10)), None, None, now),
            HeldMonitorStep::Wait
        );
        assert_eq!(
            held_monitor_step(true, Some(s(181)), None, None, now),
            HeldMonitorStep::Probe
        );
        assert_eq!(
            held_monitor_step(true, Some(s(181)), Some(false), None, now),
            HeldMonitorStep::Wait
        );
        assert_eq!(
            held_monitor_step(true, Some(s(181)), Some(true), None, now),
            HeldMonitorStep::Restart
        );
        assert_eq!(
            held_monitor_step(true, Some(s(181)), Some(true), Some(now - s(100)), now),
            HeldMonitorStep::RateLimited
        );
        assert_eq!(
            held_monitor_step(true, Some(s(181)), Some(true), Some(now - s(301)), now),
            HeldMonitorStep::Restart
        );
        assert_eq!(
            held_monitor_step(false, Some(s(500)), Some(true), None, now),
            HeldMonitorStep::Wait,
            "a core that is not alive is the crash path's business"
        );
        assert_eq!(
            held_monitor_step(true, None, Some(true), None, now),
            HeldMonitorStep::Wait,
            "unknown silence never counts as stuck"
        );
    }

    #[test]
    fn a_dead_server_with_a_recovery_line_every_five_seconds_never_restarts() {
        // E-04: the core logs a recovery line every few seconds against a dead server; that is a
        // working core and must never be restarted. 120 steps of 5 s = 600 s.
        let t0 = Instant::now();
        let mut clock = CoreStateLineClock::default();
        clock.restart(t0);
        for i in 1..=120u64 {
            let now = t0 + Duration::from_secs(5 * i);
            clock.note(now);
            let step = held_monitor_step(true, clock.silence(now), None, None, now);
            assert_eq!(step, HeldMonitorStep::Wait, "step {i}");
        }
    }

    #[test]
    fn a_silent_core_is_probed_after_180_seconds() {
        let t0 = Instant::now();
        let mut clock = CoreStateLineClock::default();
        clock.restart(t0);
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(
            held_monitor_step(true, clock.silence(at(179)), None, None, at(179)),
            HeldMonitorStep::Wait
        );
        assert_eq!(
            held_monitor_step(true, clock.silence(at(180)), None, None, at(180)),
            HeldMonitorStep::Probe
        );
    }

    #[test]
    fn the_monitor_keeps_no_restart_clock_of_its_own() {
        let src = production();
        let monitor = body_after(&src, "pub fn start_monitor(");
        let own_clock = ["last_stuck", "_restart_at"].concat();
        assert!(!src.contains(&own_clock), "A2: one shared limiter");
        let held_tick = body_after(&src, "async fn held_monitor_tick(");
        assert!(
            held_tick.contains("hold_core_started_at"),
            "the stuck step reads the shared stamp"
        );
        assert!(!monitor.contains("hold_core_started_at ="));
        let start = body_after(&src, "pub(crate) async fn start_hold_core(");
        assert!(
            start.contains("mark_hold_core_start("),
            "start_hold_core is the writer of the stamp"
        );
        assert!(
            start.contains("restart_core_state_line_clock("),
            "the 180 s count starts at the spawn"
        );
    }

    #[test]
    fn the_held_gate_comes_before_every_loss_declaration_in_start_monitor() {
        let src = production();
        let monitor = body_after(&src, "pub fn start_monitor(");
        let gate = monitor
            .find("loss_declaration_suppressed(")
            .expect("the held gate");
        for later in [
            "run_recovery_flow(",
            "declare_offline_and_handoff(",
            "check_tunnel_alive().await",
        ] {
            let at = monitor
                .find(later)
                .unwrap_or_else(|| panic!("`{later}` is gone from start_monitor"));
            assert!(gate < at, "the held gate precedes `{later}`");
        }
        let vpn_up = monitor.find("let vpn_up").expect("the vpn_up read");
        assert!(gate < vpn_up, "the gate precedes the connected-path read");
        assert!(
            monitor[gate..].contains("held_monitor_tick("),
            "the gate runs the held step"
        );
    }

    #[test]
    fn the_held_tick_never_restarts_after_the_hold_ended() {
        // The probe awaits up to a few seconds: a user disconnect inside it must not be followed
        // by a respawn.
        let src = production();
        let tick = body_after(&src, "async fn held_monitor_tick(");
        let probe = tick.find("check_tunnel_alive().await").expect("the probe");
        let restart = tick.find("start_hold_core(").expect("the restart");
        assert!(
            tick[probe..restart].contains(".held.load("),
            "held is read again after the probe and before the restart"
        );
    }

    #[test]
    fn a_failed_stuck_restart_ends_the_hold_instead_of_leaving_a_label() {
        // start_hold_core kills the stuck core first and may then fail before spawning: without an
        // end the traffic runs direct under a "closed" label and no later tick can recover (the
        // core is no longer alive, so the step is Wait forever).
        let src = production();
        let tick = body_after(&src, "async fn held_monitor_tick(");
        let restart = tick.find("start_hold_core(").expect("the restart");
        let after = &tick[restart..];
        let end = after
            .find("HeldMonitorStep::RateLimited")
            .expect("the next arm");
        let arm = &after[..end];
        let ended = arm
            .find("end_hold_with_error(")
            .expect("the failed restart ends the hold");
        assert!(
            arm[..ended].contains(".held.load("),
            "the hold is re-checked before it is ended"
        );
        assert!(
            arm[..ended].contains("connection_generation"),
            "a newer session is not ended by a stale restart"
        );
    }

    #[test]
    fn start_hold_core_takes_the_callers_generation_and_refuses_a_stale_one() {
        // Reading the live generation inside the start would hide a user connect that landed
        // between the caller's decision and the spawn: the guard must compare with the caller's.
        let src = production();
        let sig = src
            .find("pub(crate) async fn start_hold_core(")
            .expect("start_hold_core exists");
        let head = &src[sig..sig + 160];
        assert!(
            head.contains("generation: u64"),
            "the caller passes its generation"
        );
        let start = body_after(&src, "pub(crate) async fn start_hold_core(");
        assert!(
            start.contains("HOLD_STALE"),
            "a moved generation is refused"
        );
        assert!(src.contains("const HOLD_STALE: &str = \"hold-stale\";"));
        assert!(
            !start.contains("let generation = state.connection_generation.load("),
            "no re-read of the live generation as the session's own"
        );
        let tick = body_after(&src, "async fn held_monitor_tick(");
        assert!(tick.contains("start_hold_core(app, generation)"));
        let restart = body_after(&src, "pub(crate) fn restart_hold_core(");
        assert!(restart.contains("start_hold_core(&app, generation)"));
        assert!(src.contains("start_hold_core(&app, generation)"));
    }

    /// Without a network nothing is judged, and a change of the adapter is a reason of its own.
    #[test]
    fn a_held_core_is_judged_only_with_a_network_and_restarted_on_another_adapter() {
        let src = production();
        let tick = body_after(&src, "async fn held_monitor_tick(");
        let network = tick
            .find("if !core_finds_a_way_out() {")
            .expect("the network");
        let saved = tick.find("saved_profile_path(").expect("the saved profile");
        let behind = tick.find("hold_core_left_behind(").expect("the adapter");
        let step = tick.find("held_monitor_step(").expect("the stuck step");
        assert!(
            saved < network,
            "Kill Switch switched off in the profile counts without a network too"
        );
        assert!(network < behind && behind < step);
        assert_eq!(tick.matches("start_hold_core(").count(), 1);
        let behind = body_after(&src, "async fn hold_core_left_behind(");
        assert!(behind.contains("stuck_restart_allowed("), "the one limiter");
        let settle = behind.find("NETWORK_SETTLES").expect("a second look");
        assert!(behind[settle..].contains(".held.load("));
        assert!(behind[settle..].contains("connection_generation"));
    }

    #[test]
    fn the_stuck_log_lines_carry_fixed_phrases_only() {
        let src = production();
        let tick = body_after(&src, "async fn held_monitor_tick(");
        assert!(tick.contains(
            "[hold] core judged stuck: no state line for 180 s and the probe failed - restarting it on the same server (D-11a)"
        ));
        assert!(tick.contains("[hold] stuck restart failed"));
        assert!(
            !tick.contains("format!"),
            "D-29: no interpolated text in the held step's log lines"
        );
    }
}

#[cfg(test)]
mod held_release_tests {
    use super::*;

    /// Production code only: no comment lines, nothing from the test modules, one closing newline
    /// so the last function of the half can be measured.
    fn production_of(source: &str) -> String {
        let source = source.replace("\r\n", "\n");
        let mut text = source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    }

    fn body_after(src: &str, head: &str) -> String {
        let from = src.find(head).unwrap_or_else(|| panic!("`{head}` is gone"));
        let rest = &src[from..];
        rest[..rest.find("\n}\n").expect("end of the function")].to_string()
    }

    #[test]
    fn only_a_held_session_with_a_saved_off_killswitch_is_released() {
        assert!(saved_killswitch_off_releases(true, Some(false)));
        assert!(!saved_killswitch_off_releases(true, Some(true)));
        assert!(!saved_killswitch_off_releases(true, None));
        assert!(!saved_killswitch_off_releases(false, Some(false)));
    }

    #[test]
    fn the_held_step_reads_the_saved_profile_before_the_core_is_judged() {
        let tick = body_after(
            &production_of(include_str!("./connectivity.rs")),
            "async fn held_monitor_tick(",
        );
        let path = tick.find("saved_profile_path(").expect("the saved path");
        let killswitch = tick
            .find("saved_profile_killswitch(")
            .expect("the saved reading");
        let stuck = tick.find("held_monitor_step(").expect("the stuck step");
        assert!(path < killswitch && killswitch < stuck);
        // The release is the race-safe user disconnect, taken only while the same hold is up.
        let release = tick.find("tray_vpn_disconnect(").expect("the release");
        assert!(tick[killswitch..release].contains(".held.load("));
        assert!(tick[killswitch..release].contains("connection_generation"));
    }

    #[test]
    fn the_hold_core_is_spawned_only_through_the_job_object_door() {
        // E-07 shutdown and update: start_hold_core -> respawn_sidecar -> spawn_trusttunnel, and
        // spawn_trusttunnel puts every core into the kill-on-close job.
        let conn = production_of(include_str!("./connectivity.rs"));
        let start = body_after(&conn, "pub(crate) async fn start_hold_core(");
        assert!(start.contains("respawn_sidecar("));
        assert!(
            !start.contains("Command::new"),
            "no other way to start a core"
        );
        let vpn = production_of(include_str!("./commands/vpn.rs"));
        assert!(body_after(&vpn, "pub async fn respawn_sidecar(").contains("spawn_trusttunnel("));
        let sidecar = production_of(include_str!("./sidecar.rs"));
        assert!(body_after(&sidecar, "pub async fn spawn_trusttunnel(")
            .contains("assign_to_kill_on_close_job("));
    }

    #[test]
    fn the_hold_flag_is_never_written_to_disk() {
        let vpn = production_of(include_str!("./commands/vpn.rs"));
        let body = body_after(&vpn, "pub(crate) fn set_held(");
        for needle in ["std::fs", "write", "save"] {
            assert!(!body.contains(needle), "set_held must not touch `{needle}`");
        }
    }

    #[test]
    fn no_production_code_stores_a_spawn_copy_path_as_the_saved_profile() {
        // The release reads `AppState.config_path`; it is the real profile path only while nothing
        // commits the copy path into it.
        let needles = [
            ["commit_live_config_path(", "&prepared"].concat(),
            ["commit_live_config_path(", "&spawn"].concat(),
            ["Some(prepared", ".spawn_path"].concat(),
        ];
        for (name, source) in [
            ("vpn.rs", include_str!("./commands/vpn.rs")),
            ("connectivity.rs", include_str!("./connectivity.rs")),
            ("sidecar.rs", include_str!("./sidecar.rs")),
            ("tray.rs", include_str!("./tray.rs")),
        ] {
            let production = production_of(source);
            for needle in &needles {
                assert!(
                    !production.contains(needle.as_str()),
                    "{name} stores a spawn copy path in config_path via `{needle}`"
                );
            }
        }
    }
}

#[cfg(test)]
mod network_return_grace_tests {
    use super::*;

    #[test]
    fn a_dead_core_is_restarted_at_once() {
        for reconnected in [false, true] {
            assert_eq!(
                adapter_back_step(false, reconnected, Duration::ZERO),
                AdapterBackStep::Restart
            );
        }
    }

    #[test]
    fn a_core_that_reconnected_by_itself_is_kept() {
        for waited in [Duration::ZERO, SELF_RECOVERY_GRACE * 2] {
            assert_eq!(
                adapter_back_step(true, true, waited),
                AdapterBackStep::CoreReconnected
            );
        }
    }

    #[test]
    fn a_recovering_core_gets_its_longest_pause_and_a_connect_and_no_more() {
        let core = include_str!("../../../core/src/vpn_manager.h");
        let longest: f64 = core
            .split("Millis LONGEST_PAUSE{")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .and_then(|ms| ms.parse().ok())
            .expect("the core names its longest pause");
        let pause = Duration::from_secs_f64(longest / 1000.0 * 1.2);
        assert!(SELF_RECOVERY_GRACE >= pause + Duration::from_secs(5));
        assert!(SELF_RECOVERY_GRACE <= pause + Duration::from_secs(10));
        assert_eq!(
            adapter_back_step(true, false, Duration::ZERO),
            AdapterBackStep::KeepWaiting
        );
        assert_eq!(
            adapter_back_step(true, false, SELF_RECOVERY_GRACE - Duration::from_millis(1)),
            AdapterBackStep::KeepWaiting
        );
        assert_eq!(
            adapter_back_step(true, false, SELF_RECOVERY_GRACE),
            AdapterBackStep::Restart
        );
    }

    /// The word of the core is not enough for a plain green: an answer has to come back through the
    /// VPN, or a notice says that none has. The core itself stays in both cases.
    #[test]
    fn a_core_that_came_back_is_asked_before_the_session_is_green() {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let start = source
            .find("async fn await_core_self_recovery(")
            .expect("the wait");
        let body = &source[start..start + source[start..].find("\n}\n").expect("its end")];
        let arm = &body[body
            .find("AdapterBackStep::CoreReconnected =>")
            .expect("the arm")..];
        let arm = &arm[..arm
            .find("AdapterBackStep::Restart =>")
            .expect("the next arm")];
        let ask = arm.find("probe_gate_once(").expect("the question");
        let ours = arm
            .find("&& still_ours()\n                    && holds_core(app)")
            .expect("still ours, and still there");
        let keep = arm
            .find("SelfRecovery::Reconnected { answered: passes }")
            .expect("kept");
        assert!(ask < ours && ours < keep);
        assert!(!arm.contains("SelfRecovery::Restart"));
        assert!(SELF_RECOVERY_PROOF >= 3 * Duration::from_secs(TUNNEL_PROBE_TIMEOUT_SECS));

        let flow = &source[source
            .find("async fn run_recovery_flow(")
            .expect("the recovery flow")..start];
        let green = flow.find("keep_self_recovered_core(app);").expect("green");
        let silent = flow.find("if !answered {").expect("the silent core");
        let notice = flow
            .find("raise_no_answer_notice(app, captured_generation)")
            .expect("its notice");
        assert!(green < silent && silent < notice);
    }

    /// The grace sits between the adapter-back pause and the supervisor handoff, and a kept core
    /// returns before the handoff can restart it.
    #[test]
    fn the_wait_runs_before_the_supervisor_handoff() {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let start = source
            .find("async fn run_recovery_flow(")
            .expect("the recovery flow");
        let end = start + source[start..].find("\n}\n").expect("its end");
        let body: String = source[start..end].split_whitespace().collect();
        let pause = body
            .find("sleep(Duration::from_secs(3)).await;")
            .expect("the adapter-back pause");
        let wait = body.find("await_core_self_recovery(").expect("the grace");
        let keep = body
            .find("SelfRecovery::Reconnected{answered}=>{keep_self_recovered_core(app);")
            .expect("a kept core returns");
        let handoff = body
            .find("handoff_reconnect_supervisor(app)")
            .expect("the handoff");
        assert!(pause < wait && wait < keep && keep < handoff);
        assert!(body.contains("letloss_at=Instant::now();"));
    }
}

/// CONN-DNS-03: the one automatic reconnect for a session whose names stay silent.
#[cfg(test)]
mod dead_names_reconnect_tests {
    use super::*;

    #[test]
    fn only_a_free_session_that_sets_the_system_dns_is_reconnected() {
        assert!(dead_names_may_reconnect(true, false, false, true));
        for (ours, supervisor, planned, dns, why) in [
            (
                false,
                false,
                false,
                true,
                "disconnected, replaced or not Connected",
            ),
            (true, true, false, true, "another recovery owns the session"),
            (true, false, true, true, "a planned restart is under way"),
            (
                true,
                false,
                false,
                false,
                "the profile leaves the system DNS alone",
            ),
        ] {
            assert!(
                !dead_names_may_reconnect(ours, supervisor, planned, dns),
                "{why}"
            );
        }
    }

    #[test]
    fn the_supervisor_alone_writes_the_status_and_one_server_is_tried() {
        let source = include_str!("./connectivity.rs").replace("\r\n", "\n");
        let start = source
            .find("pub(crate) fn reconnect_for_dead_names(")
            .expect("the function");
        let body = &source[start..start + source[start..].find("\n}\n").expect("its end")];
        let check = body.find("dead_names_may_reconnect(").expect("the check");
        let draft = body.find("DropCause::NamesLost").expect("the drop entry");
        let supervisor = body
            .find("start_reconnect_supervisor(")
            .expect("the supervisor");
        assert!(check < draft && draft < supervisor);
        assert!(
            !body.contains("set_vpn_status"),
            "a status written before the claim could stay for ever"
        );
        assert!(body.contains("vec![config_path]"), "no other server");
        assert!(
            body.contains("captured_generation,\n        crate::lifecycle::WalkKind"),
            "the session keeps its generation, so it cannot get a second turn"
        );
        assert!(!body.contains("failover_queue"));
    }
}
