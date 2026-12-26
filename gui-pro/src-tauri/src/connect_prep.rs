//! What a fresh connect does before the core starts, seen from the clock: the look at the PC's own
//! network, which must not hold the start up, and the times of the steps for the log.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

/// How long after its start the look at the PC's own network may hold a connect up. Its answer only
/// words the error of a connect that fails (`lifecycle::never_connected_exit_reason`), so a slow one
/// is no reason to wait.
const PREFLIGHT_WAIT: Duration = Duration::from_millis(1_000);

/// Is the PC online at all? Asked beside the other steps of a connect.
pub(crate) struct Preflight {
    started: Instant,
    online: JoinHandle<bool>,
}

impl Preflight {
    pub(crate) fn start() -> Self {
        Self::of(crate::connectivity::check_adapter_online())
    }

    fn of(question: impl std::future::Future<Output = bool> + Send + 'static) -> Self {
        Self {
            started: Instant::now(),
            online: tokio::spawn(question),
        }
    }

    /// Writes the verdict of this attempt down. An answer that is not there in time is written
    /// later, beside the running core, while the attempt is still the live one. Until then the PC
    /// counts as online: nobody is sent to look for a fault that is not proven.
    pub(crate) async fn record(
        self,
        app: &tauri::AppHandle,
        state: &crate::commands::AppState,
        generation: u64,
    ) {
        let app = app.clone();
        self.record_with(
            &state.last_preflight_offline,
            &state.connection_generation,
            generation,
            move || crate::sidecar::emit_preflight_offline_marker(&app),
        )
        .await;
    }

    async fn record_with(
        mut self,
        offline: &Arc<AtomicBool>,
        live: &Arc<AtomicU64>,
        generation: u64,
        say_offline: impl FnOnce() + Send + 'static,
    ) {
        offline.store(false, Ordering::SeqCst);
        let (offline, live) = (Arc::clone(offline), Arc::clone(live));
        let note = move |online: bool| {
            if !online && live.load(Ordering::SeqCst) == generation {
                offline.store(true, Ordering::SeqCst);
                say_offline();
            }
        };
        let left = PREFLIGHT_WAIT.saturating_sub(self.started.elapsed());
        match tokio::time::timeout(left, &mut self.online).await {
            // A check that broke proves nothing.
            Ok(online) => note(online.unwrap_or(true)),
            Err(_) => {
                tokio::spawn(async move { note(self.online.await.unwrap_or(true)) });
            }
        }
    }
}

/// Times the steps of a connect up to the start of the core, so that a log shows where the seconds
/// went.
pub(crate) struct PrepClock {
    last: Instant,
    steps: Vec<(&'static str, u128)>,
}

impl PrepClock {
    pub(crate) fn start() -> Self {
        Self {
            last: Instant::now(),
            steps: Vec::new(),
        }
    }

    /// The step `name` has just ended.
    pub(crate) fn lap(&mut self, name: &'static str) {
        let now = Instant::now();
        self.steps.push((name, (now - self.last).as_millis()));
        self.last = now;
    }

    /// Fixed step names and milliseconds, nothing else (D-29).
    pub(crate) fn line(&self) -> String {
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|(name, ms)| format!("{name} {ms} ms"))
            .collect();
        format!("[vpn] connect prep: {}", steps.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Attempt {
        offline: Arc<AtomicBool>,
        live: Arc<AtomicU64>,
        said: Arc<AtomicBool>,
    }

    impl Attempt {
        fn new() -> Self {
            Self {
                // What an earlier attempt has left behind.
                offline: Arc::new(AtomicBool::new(true)),
                live: Arc::new(AtomicU64::new(7)),
                said: Arc::new(AtomicBool::new(false)),
            }
        }

        async fn record(&self, look: Preflight) {
            let said = Arc::clone(&self.said);
            look.record_with(&self.offline, &self.live, 7, move || {
                said.store(true, Ordering::SeqCst)
            })
            .await;
        }

        fn verdict(&self) -> (bool, bool) {
            (
                self.offline.load(Ordering::SeqCst),
                self.said.load(Ordering::SeqCst),
            )
        }
    }

    /// A look that began long ago, so nothing is left of the time a connect waits for it.
    fn overdue(question: impl std::future::Future<Output = bool> + Send + 'static) -> Preflight {
        let mut look = Preflight::of(question);
        look.started = Instant::now()
            .checked_sub(PREFLIGHT_WAIT)
            .unwrap_or_else(Instant::now);
        look
    }

    #[tokio::test]
    async fn an_answer_in_time_is_the_verdict() {
        for online in [true, false] {
            let attempt = Attempt::new();
            attempt.record(Preflight::of(async move { online })).await;
            assert_eq!(attempt.verdict(), (!online, !online));
        }
    }

    #[tokio::test]
    async fn a_slow_answer_holds_nothing_up_and_is_written_later() {
        let attempt = Attempt::new();
        let (tell, asked) = tokio::sync::oneshot::channel();
        let started = Instant::now();
        attempt
            .record(overdue(async move { asked.await.unwrap_or(true) }))
            .await;
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(attempt.verdict(), (false, false), "not proven yet");

        tell.send(false).expect("the look still runs");
        for _ in 0..100 {
            if attempt.verdict() == (true, true) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the late answer was lost");
    }

    #[tokio::test]
    async fn the_answer_of_an_attempt_that_was_replaced_is_dropped() {
        let attempt = Attempt::new();
        let (tell, asked) = tokio::sync::oneshot::channel();
        attempt
            .record(overdue(async move { asked.await.unwrap_or(true) }))
            .await;
        attempt.live.store(8, Ordering::SeqCst);
        tell.send(false).expect("the look still runs");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(attempt.verdict(), (false, false));
    }

    #[tokio::test]
    async fn a_look_that_broke_does_not_say_offline() {
        let attempt = Attempt::new();
        attempt
            .record(Preflight::of(async {
                std::panic::resume_unwind(Box::new("broken"))
            }))
            .await;
        assert_eq!(attempt.verdict(), (false, false));
    }

    #[test]
    fn the_line_names_the_steps_in_their_order() {
        let clock = PrepClock {
            last: Instant::now(),
            steps: vec![("rules", 150), ("dns", 4)],
        };
        assert_eq!(clock.line(), "[vpn] connect prep: rules 150 ms, dns 4 ms");
        let mut clock = PrepClock::start();
        clock.lap("rules");
        assert!(clock.line().starts_with("[vpn] connect prep: rules "));
    }
}
