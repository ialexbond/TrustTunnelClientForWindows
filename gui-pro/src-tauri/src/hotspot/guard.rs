//! The share guard as the app sees it: the event that asks the core to arm it, and what the core
//! that runs now has said about it. A sharing that only assumed the filter would be a leak that
//! looks like protection, so nothing counts here unless the running core said it.
//!
//! The core's reader task writes what was said and the sharing thread reads it. The lock is held
//! for a few instructions only: never across a call of Windows, a log line or an await.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use crate::sidecar::KILL_SWITCH_BLOCK_MARKER;

/// The environment variable the core reads the event's name from.
const VARIABLE: &str = "TT_SHARE_GUARD_EVENT";
const NAME_PREFIX: &str = "Local\\TrustTunnel-share-";

/// The logger the guard writes with, as it stands in a line.
const LOGGER: &str = "SHARE_GUARD ";
/// The three lines of the core (`net/src/win_share_guard.cpp`); a test pins them.
const ARMED: &str = "Share guard armed";
const RELEASED: &str = "Share guard released";
const FAILED: &str = "Share guard failed: code=";

/// The last thing the core said about the guard.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GuardWord {
    None,
    Armed,
    Released,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct GuardFacts {
    /// A core runs.
    pub(crate) core: bool,
    /// Its process, 0 without a core. Another number is another core, with a tunnel of its own.
    pub(crate) pid: u32,
    /// It logged that its Kill Switch block is installed.
    pub(crate) block: bool,
    pub(crate) word: GuardWord,
}

/// What one line of a core says about the guard.
#[derive(Clone, Copy)]
enum Said {
    Block,
    Word(GuardWord),
}

/// The head every line of the core's logger has, with a `0` for each digit.
const STAMP: &[u8] = b"00.00.0000 00:00:00.000000 ";

/// A message of several lines has the head on its first one only. The others are a server's header
/// or a name server's answer, whatever they say.
fn has_the_stamp(line: &str) -> bool {
    line.len() > STAMP.len()
        && STAMP
            .iter()
            .zip(line.bytes())
            .all(|(form, byte)| match form {
                b'0' => byte.is_ascii_digit(),
                _ => *form == byte,
            })
}

/// A line is `<date> <time> <level> [<thread>] <logger> <function>: <text>`. The verbose log ends
/// lines with a name that a site or a program chose, so a word counts only as the whole text of the
/// guard's own logger, which stands before any such name. The block counts wherever it stands: a
/// false one only makes the app stricter, a missed one would share without the guard.
fn judge(line: &str) -> Option<Said> {
    if line.contains(KILL_SWITCH_BLOCK_MARKER) {
        return Some(Said::Block);
    }
    let line = line.trim();
    if !has_the_stamp(line) {
        return None;
    }
    let (_, said) = line.split_once("] ")?;
    let (_, text) = said.strip_prefix(LOGGER)?.split_once(": ")?;
    let word = match text {
        ARMED => GuardWord::Armed,
        RELEASED => GuardWord::Released,
        _ if text.starts_with(FAILED) => GuardWord::Failed,
        _ => return None,
    };
    Some(Said::Word(word))
}

#[derive(Clone, Copy)]
struct Core {
    pid: u32,
    block: bool,
    word: GuardWord,
}

/// At most one current core and what it said. Keyed by the pid, so a late line or the end of an
/// older core changes nothing.
pub(crate) struct CoreWatch {
    current: Option<Core>,
}

impl CoreWatch {
    pub(crate) const fn new() -> Self {
        Self { current: None }
    }

    /// A new core has said nothing yet, whatever the one before it said.
    pub(crate) fn started(&mut self, pid: u32) {
        self.current = Some(Core {
            pid,
            block: false,
            word: GuardWord::None,
        });
    }

    /// The fake Windows' way in: the program judges a line before it takes the lock.
    #[cfg(test)]
    pub(crate) fn line(&mut self, text: &str, pid: u32) {
        if let Some(said) = judge(text) {
            self.said(said, pid);
        }
    }

    fn said(&mut self, said: Said, pid: u32) {
        if let Some(core) = self.current.as_mut().filter(|core| core.pid == pid) {
            match said {
                Said::Block => core.block = true,
                Said::Word(word) => core.word = word,
            }
        }
    }

    /// The filters of a core go with its process: nothing it said holds any more.
    pub(crate) fn ended(&mut self, pid: u32) {
        if self.current.is_some_and(|core| core.pid == pid) {
            self.current = None;
        }
    }

    /// The signal is being set: an older `released` or `failed` is no answer to it.
    pub(crate) fn reset_word(&mut self) {
        if let Some(core) = self.current.as_mut() {
            if core.word != GuardWord::Armed {
                core.word = GuardWord::None;
            }
        }
    }

    pub(crate) fn facts(&self) -> GuardFacts {
        GuardFacts {
            core: self.current.is_some(),
            pid: self.current.map_or(0, |core| core.pid),
            block: self.current.is_some_and(|core| core.block),
            word: self.current.map_or(GuardWord::None, |core| core.word),
        }
    }
}

static CORE: Mutex<CoreWatch> = Mutex::new(CoreWatch::new());

fn watch() -> MutexGuard<'static, CoreWatch> {
    CORE.lock().unwrap_or_else(|e| e.into_inner())
}

struct Signal {
    name: String,
    handle: OwnedHandle,
}

/// Fresh for every run of the app, so no other program knows it beforehand.
fn new_name() -> String {
    format!("{NAME_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

/// A manual-reset event, not set, with the default access list.
fn create(name: &str) -> Option<OwnedHandle> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the name is NUL-terminated and lives across the call; a null attribute pointer
    // asks for the default access list.
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
    // SAFETY: a handle that is not null was just opened for us and has no other owner.
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
}

fn signal() -> Option<&'static Signal> {
    static SIGNAL: OnceLock<Option<Signal>> = OnceLock::new();
    SIGNAL
        .get_or_init(|| {
            let name = new_name();
            create(&name).map(|handle| Signal { name, handle })
        })
        .as_ref()
}

/// The variable of the core's environment. Always set: without an event it is empty, or the core
/// would inherit one from the environment of the app.
pub(crate) fn core_env() -> (&'static str, String) {
    let name = signal().map_or_else(String::new, |signal| signal.name.clone());
    (VARIABLE, name)
}

pub(crate) fn note_core_started(pid: u32) {
    watch().started(pid);
}

pub(crate) fn note_core_line(line: &str, pid: u32) {
    // Judged before the lock: most lines say nothing.
    if let Some(said) = judge(line) {
        watch().said(said, pid);
    }
}

pub(crate) fn note_core_ended(pid: u32) {
    watch().ended(pid);
}

pub(crate) fn facts() -> GuardFacts {
    watch().facts()
}

/// Sets or clears the event. False when there is no event or Windows refused.
pub(super) fn set(wanted: bool) -> bool {
    let Some(signal) = signal() else {
        return false;
    };
    let handle = signal.handle.as_raw_handle().cast();
    if wanted {
        watch().reset_word();
        // SAFETY: the handle lives as long as the process.
        unsafe { SetEvent(handle) != 0 }
    } else {
        // SAFETY: as above.
        unsafe { ResetEvent(handle) != 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::KILL_SWITCH_BLOCK_MARKER;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    fn running(pid: u32) -> CoreWatch {
        let mut watch = CoreWatch::new();
        watch.started(pid);
        watch
    }

    fn facts(block: bool, word: GuardWord) -> GuardFacts {
        GuardFacts {
            core: true,
            pid: 10,
            block,
            word,
        }
    }

    /// A line as the core writes it: `<date> <time> <level> [<thread>] <logger> <function>: <text>`.
    fn core_line(logger: &str, text: &str) -> String {
        format!("22.12.2026 10:11:12.123456 INFO  [123] {logger} apply: {text}")
    }

    fn guard_line(text: &str) -> String {
        core_line(LOGGER.trim(), text)
    }

    const NO_CORE: GuardFacts = GuardFacts {
        core: false,
        pid: 0,
        block: false,
        word: GuardWord::None,
    };

    #[test]
    fn a_core_line_becomes_a_fact_of_that_core_only() {
        assert_eq!(CoreWatch::new().facts(), NO_CORE);
        let failed = guard_line("Share guard failed: code=5");
        let cases = [
            (
                core_line("OS_TUNNEL_WIN", KILL_SWITCH_BLOCK_MARKER),
                facts(true, GuardWord::None),
            ),
            (guard_line(ARMED), facts(false, GuardWord::Armed)),
            (guard_line(RELEASED), facts(false, GuardWord::Released)),
            (failed.clone(), facts(false, GuardWord::Failed)),
        ];
        for (text, expected) in cases {
            for line in [text.clone(), format!("{text}\r")] {
                let mut watch = running(10);
                watch.line(&line, 11);
                assert_eq!(watch.facts(), facts(false, GuardWord::None), "{line}");
                watch.line(&line, 10);
                assert_eq!(watch.facts(), expected, "{line}");
            }
        }
        // Setting the signal again drops every answer but `armed`.
        let mut watch = running(10);
        watch.line(&failed, 10);
        watch.reset_word();
        assert_eq!(watch.facts().word, GuardWord::None);
        watch.line(&guard_line(ARMED), 10);
        watch.reset_word();
        assert_eq!(watch.facts().word, GuardWord::Armed);
    }

    #[test]
    fn a_new_core_starts_without_a_word_and_an_old_end_is_ignored() {
        let armed = guard_line(ARMED);
        let second = |word| GuardFacts {
            pid: 20,
            ..facts(false, word)
        };
        let mut watch = running(10);
        watch.line(KILL_SWITCH_BLOCK_MARKER, 10);
        watch.line(&armed, 10);
        watch.started(20);
        assert_eq!(watch.facts(), second(GuardWord::None));
        watch.line(&armed, 10);
        watch.ended(10);
        assert_eq!(watch.facts(), second(GuardWord::None));
        watch.line(&armed, 20);
        assert_eq!(watch.facts(), second(GuardWord::Armed));
    }

    #[test]
    fn the_end_of_the_core_forgets_armed() {
        let armed = guard_line(ARMED);
        let mut watch = running(10);
        watch.line(KILL_SWITCH_BLOCK_MARKER, 10);
        watch.line(&armed, 10);
        watch.ended(10);
        assert_eq!(watch.facts(), NO_CORE);
        // A late line of the dead core brings nothing back.
        watch.line(&armed, 10);
        assert_eq!(watch.facts(), NO_CORE);
    }

    #[test]
    fn a_name_in_a_routing_line_is_not_protection() {
        let mut watch = running(10);
        // The verbose log ends lines with a name that a site or a program chose.
        let whole_line = format!("[1] {LOGGER}apply: {ARMED}");
        for name in [ARMED, RELEASED, "Share guard failed: code=5", &whole_line] {
            for line in [
                core_line(
                    "TUNNEL",
                    &format!("[0] [L:12-R:13] Found domain in outgoing data: {name}"),
                ),
                core_line("DOMAIN_FILTER", &format!("192.0.2.1:443#app -> {name}")),
            ] {
                watch.line(&line, 10);
                assert_eq!(watch.facts().word, GuardWord::None, "{line}");
            }
        }
        for line in [
            guard_line("Share guard armed (tunnel)"),
            guard_line("no Share guard armed"),
            ARMED.to_string(),
            // A message of several lines: only its first one has the head of the logger, the rest
            // is a header of a server or an answer of a name server.
            format!("x: 1] {LOGGER}apply: {ARMED}"),
            format!("example.org.\t300\tIN\tTXT\t\"x] {LOGGER}a: {FAILED}1"),
            format!("22.12.2026: 10:11:12.123456 [1] {LOGGER}a: {FAILED}1"),
            format!("22.12.2026 10:11:12 INFO  [123] {LOGGER}apply: {ARMED}"),
        ] {
            watch.line(&line, 10);
            assert_eq!(watch.facts().word, GuardWord::None, "{line}");
        }
        // A false block only makes the app stricter, a missed one would share without the guard.
        watch.line(&core_line("OTHER", KILL_SWITCH_BLOCK_MARKER), 10);
        assert!(watch.facts().block);
    }

    #[test]
    fn the_guard_texts_match_the_core() {
        let core = include_str!("../../../../net/src/win_share_guard.cpp");
        for call in [
            format!("infolog(logger, \"{ARMED}\")"),
            format!("infolog(logger, \"{RELEASED}\")"),
            format!("warnlog(logger, \"{FAILED}"),
            format!("ag::Logger logger(\"{}\");", LOGGER.trim()),
        ] {
            assert!(core.contains(&call), "{call} is not in the core");
        }
        // The name of the variable the core reads the event's name from.
        assert!(core.contains(&format!("L\"{VARIABLE}\"")));
    }

    #[test]
    fn the_event_has_a_fresh_name_of_the_agreed_form() {
        let name = new_name();
        let tail = name
            .strip_prefix(NAME_PREFIX)
            .unwrap_or_else(|| panic!("no prefix in {name}"));
        assert_eq!(tail.len(), 32, "{name}");
        assert!(
            tail.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "{name}"
        );
        assert_ne!(name, new_name());
        let event = create(&name).expect("the event is made");
        // SAFETY: the handle is open for the whole call; a wait of 0 only reads the state.
        let state = unsafe { WaitForSingleObject(event.as_raw_handle().cast(), 0) };
        assert_eq!(state, WAIT_TIMEOUT, "a new event is not set");
    }

    #[test]
    fn the_core_hooks_are_wired() {
        let source = include_str!("../sidecar.rs").replace("\r\n", "\n");
        let src = source.split("\n#[cfg(test)]").next().unwrap_or_default();
        let at = |needle: &str| {
            assert_eq!(src.matches(needle).count(), 1, "{needle} must stand once");
            src.find(needle).unwrap_or_default()
        };
        let env = at("hotspot::guard::core_env()");
        let started = at("hotspot::guard::note_core_started(child.pid());");
        let line = at("hotspot::guard::note_core_line(line, my_pid);");
        at("hotspot::guard::note_core_ended(my_pid);");

        // The variable is read before the spawn chain and set between the arguments and the spawn.
        let args = at(".args([\"-c\", config_path, \"-l\", level])");
        let set = at(".env(name, value)");
        let spawn = args + src[args..].find(".spawn()").expect("the spawn");
        assert!(env < args && args < set && set < spawn);
        // The core is current before anything can happen to it.
        assert!(spawn < started && started < at("reset_stale_stop_mark(&STOPPING_PID"));
        // Its lines are read next to the Kill Switch block line.
        let block = at("if line.contains(KILL_SWITCH_BLOCK_MARKER) {");
        assert!(block < line && line - block < 300);
        // Its end is the first statement of the arm.
        let arm = "CommandEvent::Terminated(payload) => {";
        let body = &src[at(arm) + arm.len()..];
        let first = body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("//"))
            .unwrap_or_default();
        assert_eq!(first, "crate::hotspot::guard::note_core_ended(my_pid);");
    }
}
