//! When a healthy session is asked whether it still works.
//!
//! The monitor looks at the session every few seconds. A question to the internet at each look
//! would tell everybody who watches the line to the server, or the line behind it, which program
//! this is: the same small exchange at the same pace, day and night. So a session that has just
//! answered is left alone for a while of no fixed length. The bytes on the tunnel's own adapter end
//! the pause early when it looks wrong: much was sent and next to nothing came back.

use std::time::{Duration, Instant};

/// How long a session that answered is left alone, in milliseconds. Every pause is a new number.
const PAUSE_MS: std::ops::Range<u64> = 12_000..24_000;

/// The soonest next question when next to nothing came back. Not at once: an idle computer sends
/// packets that nobody ever answers, and an upload looks the same. That can go on for hours, so this
/// is a new number every time as well.
const UNANSWERED_MS: std::ops::Range<u64> = 6_000..12_000;

/// Received and sent bytes of the tunnel's adapter.
type Octets = (u64, u64);

/// What moved on the tunnel between two looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// A counter could not be read, or it started again.
    Unknown,
    /// Less than a quarter of what was sent came back. Not «nothing»: with a server that is gone the
    /// core still answers the programs with small packets of its own.
    Unanswered,
    Fine,
}

fn flow(before: Option<Octets>, now: Option<Octets>) -> Flow {
    match (before, now) {
        (Some((received, sent)), Some((received_now, sent_now)))
            if received_now >= received && sent_now >= sent =>
        {
            let (back, out) = (received_now - received, sent_now - sent);
            if back < out / 4 {
                Flow::Unanswered
            } else {
                Flow::Fine
            }
        }
        _ => Flow::Unknown,
    }
}

/// How long a session is left alone.
#[derive(Debug, Clone, Copy)]
struct Pause {
    /// When next to nothing comes back.
    unanswered: Duration,
    full: Duration,
}

impl Pause {
    fn draw() -> Self {
        use rand::Rng;
        let mut rng = rand::thread_rng();
        Self {
            unanswered: Duration::from_millis(rng.gen_range(UNANSWERED_MS)),
            full: Duration::from_millis(rng.gen_range(PAUSE_MS)),
        }
    }

    /// Does it still hold? Whatever cannot be told ends it: a question too many is harmless.
    fn holds(self, age: Duration, flow: Flow) -> bool {
        match flow {
            Flow::Unknown => false,
            Flow::Unanswered => age < self.unanswered,
            Flow::Fine => age < self.full,
        }
    }

    /// How long until the next look, `step` at most. One look falls on each moment at which the pause
    /// may end: on the even steps of the monitor every pause would last a multiple of a step. What
    /// moved within an instant says nothing, so the way to that moment is not left with a short rest.
    fn next_look(self, age: Duration, step: Duration) -> Duration {
        let end = if age < self.unanswered {
            self.unanswered
        } else {
            self.full
        };
        let left = end.saturating_sub(age);
        if left > step && left < step * 2 {
            left / 2
        } else {
            left.min(step)
        }
    }
}

#[derive(Default)]
pub(crate) struct ProbePause {
    /// When the session last answered, and how long it is left alone since.
    since: Option<(Instant, Pause)>,
    seen: Option<Octets>,
    index: Option<u32>,
}

impl ProbePause {
    /// The session has just answered.
    pub(crate) fn start(&mut self) {
        self.since = Some((Instant::now(), Pause::draw()));
        self.seen = crate::net_egress::own_tunnel_octets(&mut self.index);
    }

    /// One look at a healthy session: may it be left alone this time?
    pub(crate) fn holds(&mut self) -> bool {
        let Some((since, pause)) = self.since else {
            return false;
        };
        let now = crate::net_egress::own_tunnel_octets(&mut self.index);
        let flow = flow(self.seen, now);
        self.seen = now;
        pause.holds(since.elapsed(), flow)
    }

    /// After a look that found the pause holding: how long until the next one, `step` at most.
    pub(crate) fn next_look(&self, step: Duration) -> Duration {
        self.since.map_or(step, |(since, pause)| {
            pause.next_look(since.elapsed(), step)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn only_sending_without_an_answer_looks_wrong() {
        assert_eq!(flow(Some((10, 10)), Some((10, 60))), Flow::Unanswered);
        assert_eq!(flow(Some((10, 10)), Some((20, 60))), Flow::Unanswered);
        assert_eq!(flow(Some((10, 10)), Some((40, 60))), Flow::Fine);
        assert_eq!(flow(Some((10, 10)), Some((10, 10))), Flow::Fine);
        assert_eq!(flow(Some((10, 10)), Some((90, 10))), Flow::Fine);
        // The adapter was created anew, or could not be read.
        assert_eq!(flow(Some((10, 10)), Some((0, 60))), Flow::Unknown);
        assert_eq!(flow(Some((10, 10)), Some((10, 0))), Flow::Unknown);
        assert_eq!(flow(None, Some((10, 10))), Flow::Unknown);
        assert_eq!(flow(Some((10, 10)), None), Flow::Unknown);
    }

    #[test]
    fn a_pause_ends_early_only_when_the_session_looks_wrong() {
        let pause = Pause {
            unanswered: secs(8),
            full: secs(20),
        };
        assert!(pause.holds(secs(19), Flow::Fine));
        assert!(!pause.holds(secs(20), Flow::Fine));
        assert!(pause.holds(secs(7), Flow::Unanswered));
        assert!(!pause.holds(secs(8), Flow::Unanswered));
        assert!(!pause.holds(Duration::ZERO, Flow::Unknown));
    }

    /// The looks of one pause until the session is asked, in milliseconds since it answered.
    fn looks(pause: Pause, flow: Flow) -> Vec<u128> {
        let step = secs(4);
        let mut age = step;
        let mut looks = vec![age.as_millis()];
        while pause.holds(age, flow) {
            age += pause.next_look(age, step);
            looks.push(age.as_millis());
        }
        looks
    }

    #[test]
    fn the_question_goes_out_at_the_drawn_moment_and_not_at_an_even_step() {
        let pause = Pause {
            unanswered: Duration::from_millis(9_300),
            full: Duration::from_millis(17_700),
        };
        assert_eq!(looks(pause, Flow::Unanswered), [4_000, 6_650, 9_300]);
        assert_eq!(
            looks(pause, Flow::Fine),
            [4_000, 6_650, 9_300, 13_300, 15_500, 17_700]
        );
    }

    #[test]
    fn a_look_before_the_drawn_moment_has_something_to_judge() {
        let step = secs(4);
        for tenths in 60..240 {
            let unanswered = Duration::from_millis(tenths * 100);
            let pause = Pause {
                unanswered,
                full: secs(24),
            };
            let mut age = step;
            while age < unanswered {
                let next = pause.next_look(age, step);
                assert!((secs(2)..=step).contains(&next), "{unanswered:?} {next:?}");
                age += next;
            }
            assert_eq!(age, unanswered);
        }
    }

    #[test]
    fn nothing_is_left_alone_before_it_answered_once() {
        assert!(!ProbePause::default().holds());
    }

    #[test]
    fn two_pauses_are_not_of_the_same_length() {
        let drawn: Vec<Pause> = (0..8)
            .map(|_| {
                let mut pause = ProbePause::default();
                pause.start();
                pause.since.expect("started").1
            })
            .collect();
        let different = |length: fn(&Pause) -> Duration, allowed: std::ops::Range<Duration>| {
            let mut lengths: Vec<Duration> = drawn.iter().map(length).collect();
            assert!(lengths.iter().all(|l| allowed.contains(l)), "{lengths:?}");
            lengths.sort();
            lengths.dedup();
            assert!(lengths.len() > 1);
        };
        different(|pause| pause.full, secs(12)..secs(24));
        different(|pause| pause.unanswered, secs(6)..secs(12));
    }
}
