//! The VPN of this computer changes while the panel talks to a server.
//!
//! A tunnel that comes up or goes down takes the way of the open connections with it, and for a
//! moment a new one finds none. Both look like a server that is gone, though the same request works
//! a second later. So a connection that was not made during such a change is tried again, one that is
//! older than the change is asked for a sign of life before it is used, and a read that was cut in
//! the middle is done once more.

use crate::commands::vpn::VpnStatus;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// The routes and the name service settle a moment after the VPN says that it is there.
const AFTERWARDS: Duration = Duration::from_secs(5);
/// A switch that fails and comes back takes half a minute. A VPN that looks for its server for
/// longer says nothing about the server of the panel, and its error must not wait any more.
const LONGEST: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    began: Instant,
    /// `None` while it is under way.
    over: Option<Instant>,
}

static LAST: Mutex<Option<Change>> = Mutex::new(None);

impl Change {
    /// A switch passes several states, some of them at rest for a moment. It is one change.
    fn next(last: Option<Self>, moving: bool, now: Instant) -> Self {
        let goes_on = |last: &Self| last.over.is_none_or(|over| now < over + AFTERWARDS);
        Self {
            began: last.filter(goes_on).map_or(now, |last| last.began),
            over: (!moving).then_some(now),
        }
    }

    /// An attempt that began before this moment may have failed because of the change.
    fn until(self) -> Instant {
        self.over
            .map_or(self.began + LONGEST, |over| over + AFTERWARDS)
    }
}

fn last() -> Option<Change> {
    *LAST.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_moving(status: VpnStatus) -> bool {
    match status {
        VpnStatus::Connecting
        | VpnStatus::Disconnecting
        | VpnStatus::Reconnecting
        | VpnStatus::Recovering => true,
        VpnStatus::Connected | VpnStatus::Disconnected | VpnStatus::Error => false,
    }
}

/// The VPN has another status than before. Told by the one place that writes it.
pub(crate) fn note(status: VpnStatus) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = Some(Change::next(*last, is_moving(status), Instant::now()));
}

/// The panel leaves the server: nobody waits for an attempt that goes on.
pub(crate) fn forget() {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether what began at `started` may have failed because of the change.
pub(crate) fn met(started: Instant) -> bool {
    last().is_some_and(|change| started < change.until())
}

/// A connection that was not heard since this moment may be gone. While the VPN is on the move that
/// is every one.
pub(crate) fn last_cut() -> Option<Instant> {
    last().map(|change| change.over.unwrap_or_else(Instant::now))
}

/// The server was there and the connection broke. Nothing here was refused.
fn cut_in_the_middle(error: &str) -> bool {
    [
        "SSH_EXEC_FAILED|",
        "SSH_CHANNEL_FAILED|",
        "SSH_AUTH_ERROR|",
        "SSH_KEY_AUTH_ERROR|",
    ]
    .iter()
    .any(|code| error.starts_with(code))
}

/// For a command that only reads: one that the change has cut is done again, once.
pub(crate) async fn read_again<T, F>(read: impl Fn() -> F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    read_again_if(met, read).await
}

async fn read_again_if<T, F>(
    met: impl Fn(Instant) -> bool,
    read: impl Fn() -> F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let started = Instant::now();
    match read().await {
        Err(e) if cut_in_the_middle(&e) && met(started) => read().await,
        answer => answer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_failed_switch_is_one_change_from_the_first_cut_to_the_way_back() {
        let start = Instant::now();
        let at = |seconds: u32| start + SECOND * seconds;
        // Disconnecting, Disconnected, Connecting, 25 seconds of nothing, Error, Connecting, Connected.
        let steps = [
            (0, true),
            (1, false),
            (1, true),
            (26, false),
            (26, true),
            (28, false),
        ];
        let mut change = None;
        for (seconds, moving) in steps {
            change = Some(Change::next(change, moving, at(seconds)));
            assert_eq!(change.unwrap().began, start, "at {seconds}");
        }
        assert_eq!(change.unwrap().until(), at(28) + AFTERWARDS);

        // Minutes later something else begins.
        let another = Change::next(change, true, at(300));
        assert_eq!((another.began, another.over), (at(300), None));
        assert_eq!(another.until(), at(300) + LONGEST);
    }

    #[test]
    fn a_vpn_that_looks_for_its_server_for_long_holds_no_answer_back() {
        let start = Instant::now();
        let mut change = Change::next(None, true, start);
        for minute in 1..10 {
            change = Change::next(Some(change), true, start + SECOND * 60 * minute);
        }
        assert_eq!(change.until(), start + LONGEST);
        // It found the server: a request of that moment may still run into the new routes.
        let found = start + SECOND * 700;
        change = Change::next(Some(change), false, found);
        assert_eq!(change.until(), found + AFTERWARDS);
    }

    #[tokio::test]
    async fn only_a_read_that_the_change_has_cut_is_done_again() {
        let tries = Cell::new(0);
        let read = |answers: &'static [&'static str]| {
            let tries = &tries;
            tries.set(0);
            move || {
                let answer = answers.get(tries.get()).copied();
                tries.set(tries.get() + 1);
                async move { answer.map_or(Ok(()), |e| Err(e.to_string())) }
            }
        };
        let cut = "SSH_EXEC_FAILED|no exit status";
        let told = |again| move |_: Instant| again;

        let back = read_again_if(told(true), read(&["SSH_EXEC_FAILED|no exit status"])).await;
        assert_eq!((back, tries.get()), (Ok(()), 2));
        // Once, not until it works.
        let twice = read(&["SSH_EXEC_FAILED|no exit status"; 2]);
        let back = read_again_if(told(true), twice).await;
        assert_eq!((back, tries.get()), (Err(cut.to_string()), 2));
        // The VPN was at rest, or the answer is one of the server.
        let back = read_again_if(told(false), read(&["SSH_EXEC_FAILED|no exit status"])).await;
        assert_eq!((back, tries.get()), (Err(cut.to_string()), 1));
        for (answer, script) in [
            ("SSH_READ_CONFIG_FAILED", &["SSH_READ_CONFIG_FAILED"]),
            ("SSH_PASSWORD_REJECTED", &["SSH_PASSWORD_REJECTED"]),
            // The connect has its own repetition.
            ("SSH_TIMEOUT|host:22", &["SSH_TIMEOUT|host:22"]),
        ] {
            let back = read_again_if(told(true), read(script)).await;
            assert_eq!((back, tries.get()), (Err(answer.to_string()), 1));
        }
    }

    /// A command that writes is never sent twice: the first one may have worked.
    #[test]
    fn only_commands_that_read_are_repeated() {
        let source = include_str!("../commands/ssh_commands.rs");
        let repeated: Vec<&str> = source
            .split("ssh_pool_read!(")
            .skip(1)
            .filter_map(|rest| Some(rest.split(',').next()?.trim()))
            .collect();
        assert!(repeated.len() >= 7, "{repeated:?}");
        for name in &repeated {
            assert!(
                ["server_get_", "server_list_", "server_detect_", "detect_"]
                    .iter()
                    .any(|read| name.starts_with(read)),
                "{name} does not read as a read"
            );
        }
    }
}
