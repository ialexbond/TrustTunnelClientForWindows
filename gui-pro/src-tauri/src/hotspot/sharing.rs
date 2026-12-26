//! The connection sharing that runs behind the Mobile Hotspot, changed while the hotspot stays on
//! (D-37). The only file that gives it another source, and the only one that switches the forwarding of
//! the hotspot's adapter. A source guard (`guards.rs`) keeps every other file away from both.
//!
//! The Mobile Hotspot is two things of Windows: a Wi-Fi network, and behind it the connection sharing
//! that gives the devices their addresses and translates their packets. A restart of the hotspot takes
//! the Wi-Fi away, and a device that comes back within seconds is often left without internet. The
//! sharing alone can take another source under a Wi-Fi that stays: `HNetCfgStartSharing`, the call that
//! the hotspot's own service starts the sharing with, takes a running one to another adapter.
//!
//! That call is not documented. So it is looked up at run time, it is made only while a sharing with
//! this hotspot runs (without one it would start one), and the engine believes the forwarding flags, not
//! the answer. Where the call is missing, or Windows does not follow it, the hotspot is restarted.

use std::ffi::CStr;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetIpInterfaceEntry, InitializeIpInterfaceEntry, SetIpInterfaceEntry, MIB_IPINTERFACE_ROW,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use super::codes::ErrCode;
use super::engine::OpOutcome;

/// How long Windows may take to answer the call. The change itself goes on behind the answer.
const ANSWER_LIMIT: Duration = Duration::from_secs(3);
/// The number that the two reads give without a sharing.
const NO_ADAPTER: u32 = u32::MAX;
/// What Windows answers about an adapter that does not have the address family.
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_NOT_FOUND: u32 = 1168;

/// Source and side of the devices, by adapter index. The answer is an `HRESULT`.
type StartSharing = unsafe extern "system" fn(u32, u32) -> i32;
type ReadIndex = unsafe extern "system" fn(*mut u32) -> i32;

#[derive(Clone, Copy)]
struct Library {
    start: StartSharing,
    source: ReadIndex,
    devices: ReadIndex,
}

/// Looked up once. The library stays loaded, because its calls are kept.
fn library() -> Option<Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    *LIBRARY.get_or_init(look_up)
}

/// Does this Windows have the call?
pub(super) fn is_there() -> bool {
    library().is_some()
}

fn look_up() -> Option<Library> {
    let name: Vec<u16> = "hnetcfgclient.dll\0".encode_utf16().collect();
    // SAFETY: the name ends with a zero, the reserved handle is null, and the flag lets Windows look in
    // its system folder only.
    let module = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return None;
    }
    // SAFETY: the module stays loaded, and a `CStr` ends with a zero.
    let find = |name: &CStr| unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    let start = find(c"HNetCfgStartSharing")?;
    let source = find(c"HNetCfgGetPublicIndex")?;
    let devices = find(c"HNetCfgGetPrivateIndex")?;
    // SAFETY: these are the signatures the calls have in the library of Windows: two numbers in, or one
    // number out through a pointer, and an `HRESULT` back.
    unsafe {
        Some(Library {
            start: std::mem::transmute::<unsafe extern "system" fn() -> isize, StartSharing>(start),
            source: std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadIndex>(source),
            devices: std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadIndex>(
                devices,
            ),
        })
    }
}

/// The two adapters of the running sharing, by index: its source and the side of the devices. `None`:
/// there is none, or it was not read.
pub(super) type Ends = (Option<u32>, Option<u32>);

fn ends(library: &Library) -> Ends {
    let read = |call: ReadIndex| {
        let mut index = NO_ADAPTER;
        // SAFETY: the call writes one number into a variable that outlives it.
        let answer = unsafe { call(&mut index) };
        named(answer, index)
    };
    (read(library.source), read(library.devices))
}

fn named(answer: i32, index: u32) -> Option<u32> {
    (answer >= 0 && index != NO_ADAPTER && index != 0).then_some(index)
}

/// One change of the source: the answer of Windows, and the two adapters before and after it.
pub(super) struct Change {
    pub outcome: OpOutcome,
    pub before: Ends,
    pub after: Ends,
}

/// Gives the running sharing of the hotspot another source. `None`: this Windows does not have the call.
/// An outcome without a status and without a code: no sharing with this hotspot runs, so nothing was
/// asked.
pub(super) fn point(source: u32, hotspot: u32) -> Option<Change> {
    let library = library()?;
    let began = Instant::now();
    let before = ends(&library);
    if !is_the_hotspots(before, hotspot) {
        return Some(Change {
            outcome: outcome(Answer::NotAsked, began),
            before,
            after: before,
        });
    }
    let start = library.start;
    // SAFETY: the call takes two numbers and keeps nothing of this process.
    let answer = within(ANSWER_LIMIT, move || unsafe { start(source, hotspot) });
    Some(Change {
        outcome: outcome(answer.map_or(Answer::TimedOut, Answer::Code), began),
        before,
        after: ends(&library),
    })
}

/// Does a sharing run, and is this hotspot the side of its devices?
fn is_the_hotspots(ends: Ends, hotspot: u32) -> bool {
    ends.0.is_some() && ends.1 == Some(hotspot)
}

/// Runs a call that has no limit of its own on a thread, for `limit` at most. One that hangs keeps that
/// thread, and not the worker.
fn within<T: Send + 'static>(
    limit: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("hotspot-source".into())
        .spawn(move || {
            let _ = sender.send(call());
        })
        .ok()?;
    receiver.recv_timeout(limit).ok()
}

enum Answer {
    NotAsked,
    TimedOut,
    /// An `HRESULT`.
    Code(i32),
    Failed(ErrCode),
}

fn outcome(answer: Answer, began: Instant) -> OpOutcome {
    let (timed_out, status, code) = match answer {
        Answer::NotAsked => (false, None, None),
        Answer::TimedOut => (true, None, None),
        Answer::Code(code) if code < 0 => (false, None, Some(ErrCode::from_hresult(code))),
        Answer::Code(_) => (false, Some(0), None),
        Answer::Failed(code) => (false, None, Some(code)),
    };
    OpOutcome {
        timed_out,
        status,
        code,
        ms: u32::try_from(began.elapsed().as_millis()).unwrap_or(u32::MAX),
    }
}

/// Holds the packets of the devices at the hotspot's adapter, or lets them go on. IPv6 goes on again only
/// where this app held it: `held_v6` remembers that.
pub(super) fn pass(hotspot: u32, on: bool, held_v6: &mut bool) -> OpOutcome {
    let began = Instant::now();
    let done = forward(AF_INET, hotspot, on).and_then(|_| {
        if !on {
            *held_v6 |= forward(AF_INET6, hotspot, false)?;
        } else if *held_v6 {
            forward(AF_INET6, hotspot, true)?;
            *held_v6 = false;
        }
        Ok(())
    });
    outcome(
        done.map_or_else(Answer::Failed, |()| Answer::Code(0)),
        began,
    )
}

/// Switches the forwarding of one adapter for one address family. False: it was like that already, or the
/// adapter does not have the family and forwards nothing of it.
fn forward(family: u16, index: u32, on: bool) -> Result<bool, ErrCode> {
    // SAFETY: MIB_IPINTERFACE_ROW is plain data, so the all-zero value is valid. The documented pattern is:
    // initialise, set the keys, get, change, set. The row is read only after a successful get.
    unsafe {
        let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
        InitializeIpInterfaceEntry(&mut row);
        row.Family = family;
        row.InterfaceIndex = index;
        match GetIpInterfaceEntry(&mut row) {
            0 => {}
            ERROR_FILE_NOT_FOUND | ERROR_NOT_FOUND if family == AF_INET6 => return Ok(false),
            code => return Err(ErrCode::from_win32(code)),
        }
        if (row.ForwardingEnabled != 0) == on {
            return Ok(false);
        }
        row.ForwardingEnabled = on.into();
        // The value that Windows itself gives for IPv4 is refused when it is set.
        if family == AF_INET {
            row.SitePrefixLength = 0;
        }
        match SetIpInterfaceEntry(&mut row) {
            0 => Ok(true),
            code => Err(ErrCode::from_win32(code)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_sharing_of_this_hotspot_is_changed() {
        assert!(is_the_hotspots((Some(7), Some(9)), 9));
        // The source it has now does not matter, but there has to be one: without a sharing the call
        // would start one.
        assert!(!is_the_hotspots((None, Some(9)), 9));
        assert!(!is_the_hotspots((None, None), 9));
        // Another sharing of Windows.
        assert!(!is_the_hotspots((Some(7), Some(11)), 9));
        assert!(!is_the_hotspots((Some(7), None), 9));
    }

    #[test]
    fn an_index_counts_only_when_windows_names_an_adapter() {
        assert_eq!(named(0, 14), Some(14));
        assert_eq!(named(0, NO_ADAPTER), None);
        assert_eq!(named(0, 0), None);
        assert_eq!(named(-1, 14), None, "a failed read says nothing");
    }

    #[test]
    fn an_answer_becomes_a_closed_word() {
        let now = Instant::now();
        let word = |answer| outcome(answer, now).word();
        assert_eq!(word(Answer::Code(0)), "ok");
        // S_FALSE is a success too.
        assert_eq!(word(Answer::Code(1)), "ok");
        assert_eq!(word(Answer::TimedOut), "timeout");
        assert_eq!(word(Answer::NotAsked), "refused");
        assert!(outcome(Answer::NotAsked, now).not_started());
        let denied = outcome(Answer::Code(0x8007_0005_u32 as i32), now);
        assert_eq!(
            (denied.word(), denied.code),
            ("err", Some(ErrCode::from_win32(5)))
        );
        assert_eq!(word(Answer::Failed(ErrCode::from_win32(87))), "err");
    }

    #[test]
    fn a_call_that_hangs_does_not_hold_the_worker() {
        assert_eq!(within(Duration::from_secs(5), || 3), Some(3));
        let (release, hangs) = mpsc::channel::<()>();
        let began = Instant::now();
        let answer = within(Duration::from_millis(20), move || {
            let _ = hangs.recv_timeout(Duration::from_secs(5));
        });
        assert_eq!(answer, None);
        assert!(began.elapsed() < Duration::from_secs(3));
        drop(release);
    }

    /// Reads only. Run by hand on a Windows of interest: a server edition may lack the library.
    #[test]
    #[ignore = "reads the Windows of whoever runs it"]
    fn the_calls_are_there_and_the_reads_answer() {
        let library = library().expect("the three calls");
        let (source, devices) = ends(&library);
        assert_eq!(source.is_some(), devices.is_some());
    }
}
