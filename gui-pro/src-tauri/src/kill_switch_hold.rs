//! Kill Switch hold rules (Phase 40, K5): pure decisions, no I/O.
//!
//! When the core's Kill Switch block is up and the tunnel is lost, the user's internet stays closed
//! on purpose (D-09). The app keeps one "hold core" alive so the block stays installed instead of
//! releasing it at give-up. These functions decide, from facts only, whether a give-up holds or
//! releases (D-10, E-01), when a held core counts as stuck (D-11a, E-04), how often it may be
//! restarted, and that loss declarations are suppressed while held (R-02). The wiring plans call
//! them instead of re-deciding inline, so the owner-approved table is tested once.
//!
//! `profile_killswitch` must be the profile's own Kill Switch value (`SessionFacts.profile.killswitch`),
//! never the spawn value (`SessionFacts.killswitch`): a walk that forced Kill Switch on for a profile
//! that has it off must not cause a hold afterwards (E-02).

use std::time::{Duration, Instant};

/// The six places where the app gives up on a session, each with its own site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum GiveUpPath {
    /// Recovery flow in `connectivity.rs`: the adapter is back but there is no saved config. Not a
    /// transport loss and nothing to hold with: always releases.
    RecoveryNoConfig,
    /// Recovery flow in `connectivity.rs`: the adapter never returned (about 5 min). Local network
    /// loss is the pure Kill Switch promise and the Wi-Fi sign-in case: holds when the facts allow.
    /// Here «holds» means that the core that runs keeps its block and the wait goes on: a new core
    /// ends at once while the PC has no network.
    AdapterNeverReturned,
    /// Supervisor `Aborted` in `connectivity.rs`: the user's disconnect. Always releases.
    SupervisorAborted,
    /// Supervisor `GaveUp` or `TerminalFailure` in `connectivity.rs`. The main hold site; a
    /// terminal reason releases.
    SupervisorGaveUp,
    /// Sidecar `Terminated` arm in `sidecar.rs`, including a dying hold core: holds when the facts
    /// allow.
    SidecarTerminated,
    /// Connect-timeout watchdog in `commands/vpn.rs`: the session never connected (D-10). Always
    /// releases.
    ConnectTimeout,
}

/// Facts the hold decision reads, and nothing else.
#[derive(Debug, Clone, Copy)]
// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct HoldFacts {
    pub path: GiveUpPath,
    /// The status reached `Connected` at least once in this session (cleared at the next user
    /// connect). A first connect that never succeeded leaves the network as it was (D-10).
    pub session_connected_once: bool,
    /// The profile's own Kill Switch value (`SessionFacts.profile.killswitch`). There is
    /// deliberately no field for the forced spawn value (E-02).
    pub profile_killswitch: bool,
    /// A terminal reason is present (login rejected, config parse, routing rules).
    pub terminal_reason: bool,
    /// The user released the session (disconnect, cancel).
    pub user_release: bool,
}

/// Whether the Kill Switch block stays up after a give-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum HoldDecision {
    Hold,
    Release,
}

/// Hold only for a transport loss after a connected session whose own profile has Kill Switch on,
/// with no terminal reason and no user release. Every other combination releases, so a wrong or
/// missing fact never strands the user behind a closed internet (T-40-31).
// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn hold_decision(facts: &HoldFacts) -> HoldDecision {
    match facts.path {
        GiveUpPath::AdapterNeverReturned
        | GiveUpPath::SupervisorGaveUp
        | GiveUpPath::SidecarTerminated => {
            if facts.session_connected_once
                && facts.profile_killswitch
                && !facts.terminal_reason
                && !facts.user_release
            {
                HoldDecision::Hold
            } else {
                HoldDecision::Release
            }
        }
        GiveUpPath::RecoveryNoConfig
        | GiveUpPath::SupervisorAborted
        | GiveUpPath::ConnectTimeout => HoldDecision::Release,
    }
}

// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
/// How long a live core with failing probes must stay silent before it counts as stuck: three
/// times the 60 s busy cap of the Phase 37.2 detector and far above the core's recovery cadence of
/// a few seconds, so only a silent core qualifies and a merely dead server never does (E-04).
pub(crate) const STUCK_CORE_SILENCE_SECS: u64 = 180;

// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
/// Minimum gap between two hold-core restarts (D-11a "at most once every few minutes"). Each
/// restart is the accepted Phase 36 D-12 gap, so it is rationed.
pub(crate) const STUCK_RESTART_MIN_INTERVAL_SECS: u64 = 300;

/// Whether a held core is stuck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum StuckVerdict {
    NotStuck,
    Stuck,
}

// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
/// Stuck only when the core is alive, probes are failing and no core state line came for at least
/// `STUCK_CORE_SILENCE_SECS`. `since_last_state_line` is the time since the newest
/// `VPNCORE raise_state:` recovery or connected line, or since the hold core was spawned when none
/// came yet; `None` means unknown and never counts as stuck.
pub(crate) fn stuck_verdict(
    core_alive: bool,
    since_last_state_line: Option<Duration>,
    probes_failing: bool,
) -> StuckVerdict {
    let silent = since_last_state_line
        .is_some_and(|age| age >= Duration::from_secs(STUCK_CORE_SILENCE_SECS));
    if core_alive && probes_failing && silent {
        StuckVerdict::Stuck
    } else {
        StuckVerdict::NotStuck
    }
}

// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
/// The first restart is always allowed; after that at most one per
/// `STUCK_RESTART_MIN_INTERVAL_SECS`. One timestamp serves a stuck verdict and a hold-core crash.
pub(crate) fn stuck_restart_allowed(last_restart: Option<Instant>, now: Instant) -> bool {
    match last_restart {
        None => true,
        Some(last) => {
            now.saturating_duration_since(last)
                >= Duration::from_secs(STUCK_RESTART_MIN_INTERVAL_SECS)
        }
    }
}

// wired by the hold plans (40-13, 40-16); drop this attribute once the item has a production caller
#[cfg_attr(not(test), allow(dead_code))]
/// While held, the monitor's tunnel-lost and internet-lost declarations and the HTTP/3
/// core-recovery restart are suppressed so the kill and respawn loop stops (R-02).
pub(crate) fn loss_declaration_suppressed(held: bool) -> bool {
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PATHS: [GiveUpPath; 6] = [
        GiveUpPath::RecoveryNoConfig,
        GiveUpPath::AdapterNeverReturned,
        GiveUpPath::SupervisorAborted,
        GiveUpPath::SupervisorGaveUp,
        GiveUpPath::SidecarTerminated,
        GiveUpPath::ConnectTimeout,
    ];

    fn facts(
        path: GiveUpPath,
        connected: bool,
        killswitch: bool,
        terminal: bool,
        user: bool,
    ) -> HoldFacts {
        HoldFacts {
            path,
            session_connected_once: connected,
            profile_killswitch: killswitch,
            terminal_reason: terminal,
            user_release: user,
        }
    }

    /// The approved table, written independently of the implementation.
    fn expected(
        path: GiveUpPath,
        connected: bool,
        ks: bool,
        terminal: bool,
        user: bool,
    ) -> HoldDecision {
        let holding_path = matches!(
            path,
            GiveUpPath::AdapterNeverReturned
                | GiveUpPath::SupervisorGaveUp
                | GiveUpPath::SidecarTerminated
        );
        if holding_path && connected && ks && !terminal && !user {
            HoldDecision::Hold
        } else {
            HoldDecision::Release
        }
    }

    #[test]
    fn hold_decision_holds_only_for_transport_loss_after_a_connected_kill_switch_session() {
        let mut rows = 0;
        let mut holds = 0;
        for path in ALL_PATHS {
            for bits in 0u8..16 {
                let connected = bits & 1 != 0;
                let ks = bits & 2 != 0;
                let terminal = bits & 4 != 0;
                let user = bits & 8 != 0;
                let want = expected(path, connected, ks, terminal, user);
                let got = hold_decision(&facts(path, connected, ks, terminal, user));
                assert_eq!(
                    got, want,
                    "path={path:?} connected={connected} ks={ks} terminal={terminal} user={user}"
                );
                rows += 1;
                if want == HoldDecision::Hold {
                    holds += 1;
                }
            }
        }
        assert_eq!(rows, 96);
        // Three holding paths, exactly one fact set each.
        assert_eq!(holds, 3);
    }

    #[test]
    fn hold_decision_never_holds_a_never_connected_session() {
        for path in ALL_PATHS {
            assert_eq!(
                hold_decision(&facts(path, false, true, false, false)),
                HoldDecision::Release,
                "{path:?}"
            );
        }
    }

    #[test]
    fn hold_decision_user_release_and_terminal_reason_always_release() {
        for path in ALL_PATHS {
            assert_eq!(
                hold_decision(&facts(path, true, true, false, true)),
                HoldDecision::Release,
                "user release, {path:?}"
            );
            assert_eq!(
                hold_decision(&facts(path, true, true, true, false)),
                HoldDecision::Release,
                "terminal reason, {path:?}"
            );
        }
    }

    #[test]
    fn hold_decision_recovery_no_config_aborted_and_connect_timeout_always_release() {
        for path in [
            GiveUpPath::RecoveryNoConfig,
            GiveUpPath::SupervisorAborted,
            GiveUpPath::ConnectTimeout,
        ] {
            for bits in 0u8..16 {
                let f = facts(
                    path,
                    bits & 1 != 0,
                    bits & 2 != 0,
                    bits & 4 != 0,
                    bits & 8 != 0,
                );
                assert_eq!(hold_decision(&f), HoldDecision::Release, "{f:?}");
            }
        }
    }

    #[test]
    fn hold_facts_have_no_forced_kill_switch_field() {
        // E-02: the caller passes the profile's own value. A profile with Kill Switch off releases
        // even when every other fact allows a hold.
        let f = facts(GiveUpPath::SupervisorGaveUp, true, false, false, false);
        assert_eq!(hold_decision(&f), HoldDecision::Release);
        let on = facts(GiveUpPath::SupervisorGaveUp, true, true, false, false);
        assert_eq!(hold_decision(&on), HoldDecision::Hold);
    }

    #[test]
    fn stuck_verdict_needs_alive_core_failing_probes_and_silence() {
        let long = Some(Duration::from_secs(STUCK_CORE_SILENCE_SECS + 20));
        let short = Some(Duration::from_secs(5));
        let mut rows = 0;
        for bits in 0u8..8 {
            let alive = bits & 1 != 0;
            let failing = bits & 2 != 0;
            let silent = bits & 4 != 0;
            let want = if alive && failing && silent {
                StuckVerdict::Stuck
            } else {
                StuckVerdict::NotStuck
            };
            let got = stuck_verdict(alive, if silent { long } else { short }, failing);
            assert_eq!(got, want, "alive={alive} failing={failing} silent={silent}");
            rows += 1;
        }
        assert_eq!(rows, 8);
    }

    #[test]
    fn stuck_verdict_threshold_boundary() {
        let at = |s: u64| stuck_verdict(true, Some(Duration::from_secs(s)), true);
        assert_eq!(at(179), StuckVerdict::NotStuck);
        assert_eq!(at(180), StuckVerdict::Stuck);
        assert_eq!(at(181), StuckVerdict::Stuck);
    }

    #[test]
    fn stuck_verdict_dead_server_with_recovery_lines_is_never_stuck() {
        // A dead server: the core prints a recovery line every 3-10 s while every probe fails, for
        // 30 minutes. The silence never grows past the gap between two lines (E-04).
        let mut elapsed = 0u64;
        let mut gap = 3u64;
        let mut checks = 0;
        while elapsed < 30 * 60 {
            // Sample the silence just before the next line arrives: the worst case.
            assert_eq!(
                stuck_verdict(true, Some(Duration::from_secs(gap)), true),
                StuckVerdict::NotStuck,
                "gap {gap} s at {elapsed} s"
            );
            elapsed += gap;
            gap = if gap >= 10 { 3 } else { gap + 1 };
            checks += 1;
        }
        assert!(checks > 100);
    }

    #[test]
    fn stuck_verdict_unknown_silence_is_not_stuck() {
        assert_eq!(stuck_verdict(true, None, true), StuckVerdict::NotStuck);
    }

    #[test]
    fn stuck_restart_allowed_first_then_once_per_300s() {
        let t = Instant::now();
        assert!(stuck_restart_allowed(None, t));
        assert!(!stuck_restart_allowed(
            Some(t),
            t + Duration::from_secs(299)
        ));
        assert!(stuck_restart_allowed(Some(t), t + Duration::from_secs(300)));
        assert!(stuck_restart_allowed(Some(t), t + Duration::from_secs(301)));
    }

    #[test]
    fn loss_declaration_suppressed_only_while_held() {
        assert!(loss_declaration_suppressed(true));
        assert!(!loss_declaration_suppressed(false));
    }

    #[test]
    fn thresholds_match_the_decision_record() {
        assert_eq!(STUCK_CORE_SILENCE_SECS, 180);
        assert_eq!(STUCK_RESTART_MIN_INTERVAL_SECS, 300);
    }
}
