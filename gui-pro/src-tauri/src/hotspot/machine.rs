//! What the VPN does to the sharing (D-11, D-12, D-14, D-18): one pure function, asked again on
//! every tick. It reads the state, never the payload of an event, so two events in the wrong order
//! or the same one twice cannot confuse it.
//!
//! A server switch and «Переподключить сейчас» are a plain disconnect followed by a connect: they
//! write `Disconnecting` and `Disconnected` with the user's disconnect flag set. What tells them
//! from «Отключить» is the switch flag, raised before the teardown and cleared before the next
//! connect. Without it every switch would end the sharing.

use std::time::Duration;

use super::engine::{Phase, VpnFacts};
use super::guard::{GuardFacts, GuardWord};
use super::Reason;
use crate::commands::vpn::VpnStatus;

/// How long a switch may stay at `Disconnecting` or `Disconnected` before it counts as an end. The
/// slowest stop of a core with a hotspot on its tunnel takes 20 s.
pub(crate) const SWITCH_GAP_LIMIT: Duration = Duration::from_secs(30);

/// What the engine does with the sharing at this tick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    Stay,
    /// The VPN is away for now: change nothing in Windows.
    Gap,
    /// The Kill Switch holds: change nothing in Windows, and never end the sharing for it.
    Hold,
    /// The VPN is back: check that the hotspot still shares the tunnel, or start it again when it
    /// was turned off for the wait.
    Reattach,
    End,
}

/// The decision, in this order. `gap_age` is how long the VPN has been down (`Disconnecting`,
/// `Disconnected` or `Error`) without a status on its way up in between.
pub(crate) fn decide(phase: Phase, vpn: &VpnFacts, gap_age: Duration) -> Step {
    if matches!(
        phase,
        Phase::Off | Phase::Starting | Phase::Ending | Phase::Stuck
    ) {
        return Step::Stay;
    }
    // A parked sharing has nothing in Windows that a gap or a hold could be about.
    let parked = phase == Phase::Parked;
    let wait = |step| if parked { Step::Stay } else { step };
    if vpn.held {
        return wait(Step::Hold);
    }
    match vpn.status {
        VpnStatus::Connected if vpn.user_disconnect && !vpn.switching => Step::End,
        VpnStatus::Connected if phase == Phase::On => Step::Stay,
        VpnStatus::Connected => Step::Reattach,
        VpnStatus::Connecting | VpnStatus::Reconnecting | VpnStatus::Recovering => wait(Step::Gap),
        VpnStatus::Disconnecting | VpnStatus::Disconnected | VpnStatus::Error => {
            if vpn.switching && gap_age < SWITCH_GAP_LIMIT {
                wait(Step::Gap)
            } else {
                Step::End
            }
        }
    }
}

/// How long a core may be without an armed guard while the VPN reads connected.
const UNGUARDED_LIMIT: Duration = Duration::from_secs(3);
/// How long a connected, guarded hotspot may share the cable instead of the tunnel.
const MOVED_LIMIT: Duration = Duration::from_secs(5);
/// How long an unguarded gap or hold may let the devices out over the cable.
const UNGUARDED_GAP_LIMIT: Duration = Duration::from_secs(8);

/// A rule of the gap table: how long it may hold before the sharing ends, and the reason then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Doubt {
    pub after: Duration,
    pub reason: Reason,
}

/// What Kill Switch adds to the rules of a running sharing (D-17, D-18). `protected` says that a
/// core of this sharing had its block: without that there is no rule here, only the trial's.
/// `on_cable`: the uplink forwards and the tunnel does not. An armed guard holds the devices back
/// by itself, so a gap or a hold behind it may last for hours.
pub(crate) fn guard_doubt(
    phase: Phase,
    protected: bool,
    facts: &GuardFacts,
    on_cable: bool,
) -> Option<Doubt> {
    if !protected {
        return None;
    }
    let armed = facts.core && facts.word == GuardWord::Armed;
    let doubt = |after, reason| Some(Doubt { after, reason });
    match phase {
        Phase::On if facts.word == GuardWord::Failed => doubt(Duration::ZERO, Reason::Guard),
        Phase::On if !armed => doubt(UNGUARDED_LIMIT, Reason::Guard),
        Phase::On if on_cable => doubt(MOVED_LIMIT, Reason::Cable),
        Phase::Gap | Phase::Held if !armed && on_cable => doubt(UNGUARDED_GAP_LIMIT, Reason::Cable),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotspot::guard::GuardWord;
    use crate::kill_switch_hold::{hold_decision, GiveUpPath, HoldDecision, HoldFacts};

    const STATUSES: [VpnStatus; 7] = [
        VpnStatus::Disconnected,
        VpnStatus::Connecting,
        VpnStatus::Connected,
        VpnStatus::Disconnecting,
        VpnStatus::Recovering,
        VpnStatus::Reconnecting,
        VpnStatus::Error,
    ];
    /// The phases in which the VPN decides something.
    const SESSION: [Phase; 5] = [
        Phase::Waiting,
        Phase::On,
        Phase::Gap,
        Phase::Held,
        Phase::Parked,
    ];

    fn facts(status: VpnStatus, held: bool, user_disconnect: bool, switching: bool) -> VpnFacts {
        VpnFacts {
            status,
            held,
            switching,
            user_disconnect,
            disconnecting: false,
        }
    }

    fn flags() -> impl Iterator<Item = (bool, bool, bool)> {
        (0..8).map(|bits| (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0))
    }

    #[test]
    fn the_decision_table() {
        let young = Duration::from_secs(1);
        for phase in [Phase::Off, Phase::Starting, Phase::Ending, Phase::Stuck] {
            for status in STATUSES {
                for (held, user, switching) in flags() {
                    assert_eq!(
                        decide(phase, &facts(status, held, user, switching), young),
                        Step::Stay,
                        "{phase:?} has no session to decide about"
                    );
                }
            }
        }
        for phase in SESSION {
            for status in STATUSES {
                for (held, user, switching) in flags() {
                    let vpn = facts(status, held, user, switching);
                    let step = decide(phase, &vpn, young);
                    let what =
                        format!("{phase:?} {status:?} held={held} user={user} switch={switching}");
                    let parked = phase == Phase::Parked;
                    if held {
                        let expected = if parked { Step::Stay } else { Step::Hold };
                        assert_eq!(step, expected, "a hold is never an end: {what}");
                        continue;
                    }
                    let gap = if parked { Step::Stay } else { Step::Gap };
                    let expected = match status {
                        VpnStatus::Connected if user && !switching => Step::End,
                        VpnStatus::Connected if phase == Phase::On => Step::Stay,
                        VpnStatus::Connected => Step::Reattach,
                        VpnStatus::Connecting | VpnStatus::Reconnecting | VpnStatus::Recovering => {
                            gap
                        }
                        _ if switching => gap,
                        _ => Step::End,
                    };
                    assert_eq!(step, expected, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_server_switch_is_not_a_disconnect() {
        // «Переподключить сейчас» and a switch write exactly these facts.
        for status in [VpnStatus::Disconnecting, VpnStatus::Disconnected] {
            let switching = facts(status, false, true, true);
            for phase in SESSION {
                let waits = if phase == Phase::Parked {
                    Step::Stay
                } else {
                    Step::Gap
                };
                assert_eq!(decide(phase, &switching, Duration::ZERO), waits);
                assert_eq!(
                    decide(
                        phase,
                        &switching,
                        SWITCH_GAP_LIMIT - Duration::from_millis(1)
                    ),
                    waits
                );
                assert_eq!(decide(phase, &switching, SWITCH_GAP_LIMIT), Step::End);
                assert_eq!(
                    decide(phase, &switching, Duration::from_secs(600)),
                    Step::End
                );
            }
            // The same statuses without the switch flag are «Отключить».
            let plain = facts(status, false, true, false);
            assert_eq!(decide(Phase::On, &plain, Duration::ZERO), Step::End);
        }
        // The new connection of the switch: the user flag may still be up, the switch flag is not.
        let connected = facts(VpnStatus::Connected, false, true, true);
        for phase in [Phase::Waiting, Phase::Gap, Phase::Parked] {
            assert_eq!(decide(phase, &connected, Duration::ZERO), Step::Reattach);
        }
    }

    #[test]
    fn each_give_up_path_ends_or_holds() {
        let paths = [
            GiveUpPath::RecoveryNoConfig,
            GiveUpPath::AdapterNeverReturned,
            GiveUpPath::SupervisorAborted,
            GiveUpPath::SupervisorGaveUp,
            GiveUpPath::SidecarTerminated,
            GiveUpPath::ConnectTimeout,
        ];
        let mut holds = 0;
        for path in paths {
            let outcome = hold_decision(&HoldFacts {
                path,
                session_connected_once: true,
                profile_killswitch: true,
                terminal_reason: false,
                user_release: path == GiveUpPath::SupervisorAborted,
            });
            // What the give-up writes: a hold keeps the transport status with the hold flag up; a
            // release writes the error, or the user's disconnect.
            let written = match (outcome, path) {
                (HoldDecision::Hold, _) => facts(VpnStatus::Reconnecting, true, false, false),
                (HoldDecision::Release, GiveUpPath::SupervisorAborted) => {
                    facts(VpnStatus::Disconnected, false, true, false)
                }
                (HoldDecision::Release, _) => facts(VpnStatus::Error, false, false, false),
            };
            for phase in SESSION {
                let step = decide(phase, &written, Duration::from_secs(120));
                match outcome {
                    HoldDecision::Hold => {
                        holds += 1;
                        let waits = if phase == Phase::Parked {
                            Step::Stay
                        } else {
                            Step::Hold
                        };
                        assert_eq!(step, waits, "{path:?} holds");
                    }
                    HoldDecision::Release => assert_eq!(step, Step::End, "{path:?} ends"),
                }
            }
        }
        assert!(
            holds > 0,
            "the table must contain a hold, or it proves nothing"
        );
    }

    #[test]
    fn guard_doubt_is_the_gap_table() {
        let facts = |core, word| GuardFacts {
            core,
            pid: u32::from(core),
            block: core,
            word,
        };
        let armed = facts(true, GuardWord::Armed);
        let failed = facts(true, GuardWord::Failed);
        let unarmed = [
            facts(true, GuardWord::None),
            facts(true, GuardWord::Released),
            failed,
            facts(false, GuardWord::None),
        ];
        let doubt = |seconds, reason| {
            Some(Doubt {
                after: Duration::from_secs(seconds),
                reason,
            })
        };
        let all = [
            Phase::Off,
            Phase::Waiting,
            Phase::Starting,
            Phase::On,
            Phase::Ending,
            Phase::Gap,
            Phase::Held,
            Phase::Parked,
            Phase::Stuck,
        ];
        for on_cable in [false, true] {
            for guard in unarmed.iter().chain([&armed]) {
                for phase in all {
                    // Without a protected sharing there are the trial's rules only.
                    assert_eq!(guard_doubt(phase, false, guard, on_cable), None);
                }
                for phase in [
                    Phase::Off,
                    Phase::Waiting,
                    Phase::Starting,
                    Phase::Ending,
                    Phase::Parked,
                    Phase::Stuck,
                ] {
                    assert_eq!(guard_doubt(phase, true, guard, on_cable), None);
                }
            }
            assert_eq!(
                guard_doubt(Phase::On, true, &failed, on_cable),
                doubt(0, Reason::Guard)
            );
            for guard in unarmed.iter().filter(|g| **g != failed) {
                assert_eq!(
                    guard_doubt(Phase::On, true, guard, on_cable),
                    doubt(3, Reason::Guard),
                    "{guard:?}"
                );
            }
        }
        assert_eq!(
            guard_doubt(Phase::On, true, &armed, true),
            doubt(5, Reason::Cable)
        );
        assert_eq!(guard_doubt(Phase::On, true, &armed, false), None);
        for phase in [Phase::Gap, Phase::Held] {
            for guard in &unarmed {
                assert_eq!(
                    guard_doubt(phase, true, guard, true),
                    doubt(8, Reason::Cable),
                    "{phase:?} {guard:?}"
                );
                assert_eq!(guard_doubt(phase, true, guard, false), None);
            }
            for on_cable in [false, true] {
                assert_eq!(guard_doubt(phase, true, &armed, on_cable), None);
            }
        }
    }
}
