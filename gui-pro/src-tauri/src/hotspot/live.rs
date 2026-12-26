//! The real world behind `Ports`: the app's state, the log and Windows. Every call of the Mobile
//! Hotspot goes through `control.rs`, and every change of the sharing behind it through `sharing.rs`;
//! this file decides when to ask, and reads one policy value from the registry itself.
//!
//! The tests below reach only the pure functions. `LivePorts` would change the Windows of whoever
//! runs them, so a source guard keeps the test code away from it and from those two files. The live
//! tests, if any, are `#[ignore]`d.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauri::Manager;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
use winreg::RegKey;

use super::adapters::{self, AdapterIds, Readings};
use super::codes::{ErrCode, TsWord};
use super::control::{self, Apartment};
use super::engine::{End, Fwd, Glance, Live, OpOutcome, Pointed, Ports, Source, VpnFacts};
use super::guard::{self, GuardFacts};
use super::observer::{self, Observer};
use super::record::{self, Loaded, Record};
use super::service::{self, ServiceWord};
use super::{sharing, Notice, Shared, Support};
use crate::commands::vpn::VpnStatus;
use crate::commands::AppState;

/// The one place where a line leaves the module. `log_app` drops it by itself when logs are off.
pub(super) fn write_line(text: &str) {
    crate::logging::log_app("INFO", text);
}

/// What the app knows about a switch at one moment.
#[derive(Clone, Copy)]
pub(super) struct SwitchFacts {
    /// `switch_or_reconnect_pending`: up from before the teardown of a server switch or of
    /// «Переподключить сейчас» until right before the next connect.
    pub teardown: bool,
    /// `seamless_switch_active`: up until a server switch and its way back are over.
    pub switch: bool,
    pub status: VpnStatus,
    pub user_disconnect: bool,
}

/// The teardown flag goes down while the VPN is still down, and that sends no event, so the worker
/// may never see it. As seen at an event it is remembered until the VPN is on its way up again;
/// without it a switch would read as «Отключить» and end the sharing. From there on a disconnect is
/// the user's own. The other flag needs no memory.
pub(super) struct SwitchMemory(AtomicBool);

impl SwitchMemory {
    pub(super) const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// An event of the VPN or a look at its state. True: a switch is under way.
    pub(super) fn sees(&self, now: SwitchFacts) -> bool {
        let on_its_way = match now.status {
            VpnStatus::Connecting | VpnStatus::Reconnecting | VpnStatus::Recovering => true,
            // With the disconnect flag up a teardown is only beginning.
            VpnStatus::Connected => !now.user_disconnect,
            VpnStatus::Disconnecting | VpnStatus::Disconnected | VpnStatus::Error => false,
        };
        if now.teardown {
            self.0.store(true, Ordering::Relaxed);
        } else if on_its_way {
            self.0.store(false, Ordering::Relaxed);
        }
        now.teardown || now.switch || self.0.load(Ordering::Relaxed)
    }
}

static SWITCH: SwitchMemory = SwitchMemory::new();

fn switch_facts(state: &AppState) -> SwitchFacts {
    SwitchFacts {
        teardown: state.switch_or_reconnect_pending.load(Ordering::Relaxed),
        switch: state.seamless_switch_active.load(Ordering::Relaxed),
        status: *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner()),
        user_disconnect: state.user_disconnect_requested.load(Ordering::SeqCst),
    }
}

/// Called for an event of the VPN, whose payload is never read: the flags and the status are read
/// from the app's state at that moment.
pub(super) fn note_switch(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        SWITCH.sees(switch_facts(&state));
    }
}

/// No app, or no state of it yet: nothing of a VPN.
fn no_vpn() -> VpnFacts {
    VpnFacts {
        status: VpnStatus::Disconnected,
        held: false,
        switching: false,
        user_disconnect: false,
        disconnecting: false,
    }
}

/// The facts of the VPN, each lock cloned out and dropped at once. Before the state is managed
/// the VPN counts as disconnected.
pub(super) fn read_vpn(app: &tauri::AppHandle) -> VpnFacts {
    let Some(state) = app.try_state::<AppState>() else {
        return no_vpn();
    };
    let seen = switch_facts(&state);
    let disconnecting = *state
        .disconnecting
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    VpnFacts {
        status: seen.status,
        held: state.held.load(Ordering::Relaxed),
        switching: SWITCH.sees(seen),
        user_disconnect: seen.user_disconnect,
        disconnecting,
    }
}

pub(super) struct LivePorts {
    /// `None` in the uninstaller's helper: no VPN to read and no window to tell.
    app: Option<tauri::AppHandle>,
    /// This thread's COM apartment, joined by the first operation that needs Windows and then
    /// kept for the life of the thread: a user without a hotspot joins none. A join that failed is
    /// not tried again, and every later operation answers with its code.
    apartment: Option<Result<Apartment, ErrCode>>,
    shared: Arc<Shared>,
    /// Held while the engine wants to hear of adapter changes. Made and dropped on the worker: the
    /// drop cancels the registrations, which no callback thread may do.
    observer: Option<Observer>,
    /// This app holds the IPv6 packets of the devices at the hotspot.
    held_v6: bool,
}

impl LivePorts {
    /// Built on the worker thread: the apartment belongs to the thread that joins it.
    pub(super) fn new(app: Option<tauri::AppHandle>, shared: Arc<Shared>) -> Self {
        Self {
            app,
            apartment: None,
            shared,
            observer: None,
            held_v6: false,
        }
    }

    fn join_apartment(&mut self) -> Result<(), ErrCode> {
        if self.apartment.is_none() {
            self.apartment = Some(Apartment::join());
        }
        match &self.apartment {
            Some(Err(code)) => Err(*code),
            _ => Ok(()),
        }
    }

    /// The adapters now, or the outcome of an operation that cannot even look for them.
    fn adapters(&self) -> Result<AdapterIds, OpOutcome> {
        adapters::read().map(|facts| facts.ids).map_err(failed)
    }
}

/// No tunnel adapter to start through: refused, no code and no status.
fn failed_without_code() -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: None,
        code: None,
        ms: 0,
    }
}

/// An operation that failed before it began, with the code of the failure.
fn failed(code: ErrCode) -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: None,
        code: Some(code),
        ms: 0,
    }
}

/// One end of the sharing, as a word.
fn end_of(index: Option<u32>, ids: &AdapterIds) -> End {
    match index {
        None => End::None,
        index if index == ids.tunnel => End::Tunnel,
        index if index == ids.uplink => End::Uplink,
        index if index == ids.hotspot => End::Hotspot,
        Some(_) => End::Other,
    }
}

/// The group policy that hides the hotspot in Windows: its value `NC_ShowSharedAccessUI` = 0.
fn read_policy() -> std::io::Result<u32> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            r"SOFTWARE\Policies\Microsoft\Windows\Network Connections",
            KEY_READ,
        )?
        .get_value("NC_ShowSharedAccessUI")
}

/// Does the policy forbid the sharing? A missing key or value is no policy; `None`: it cannot be
/// read, so nothing is said.
fn policy_forbids(read: std::io::Result<u32>) -> Option<bool> {
    match read {
        Ok(value) => Some(value == 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// The hotspot state, asked only while its service runs: a Windows call can start the service, and
/// only the restore may do that. A stopped service is a hotspot that is off.
pub(super) fn gate(
    service: ServiceWord,
    read: impl FnOnce() -> (TsWord, Option<u32>),
) -> (TsWord, Option<u32>) {
    match service {
        ServiceWord::Stopped => (TsWord::Off, None),
        ServiceWord::Pending => (TsWord::Trans, None),
        ServiceWord::Na => (TsWord::Na, None),
        ServiceWord::Running => read(),
    }
}

impl Ports for LivePorts {
    fn vpn(&mut self) -> VpnFacts {
        self.app.as_ref().map_or_else(no_vpn, read_vpn)
    }

    /// D-32: through the tunnel's own connection profile, found by its adapter id now. The tunnel
    /// is never replaced by another profile: no id, no start.
    fn start_tunnel(&mut self) -> OpOutcome {
        if let Err(code) = self.join_apartment() {
            return failed(code);
        }
        match self.adapters() {
            Err(outcome) => outcome,
            Ok(ids) => match ids.tunnel_guid {
                Some(adapter) => control::start_through(adapter),
                None => failed_without_code(),
            },
        }
    }

    fn line(&mut self, text: &str) {
        write_line(text);
    }

    /// The adapters, then the service word right before the Windows read.
    fn live(&mut self) -> Live {
        let (fwd, ids, overlap, hs_in_range) = match adapters::read() {
            Ok(facts) => {
                let [tunnel, uplink, hotspot] = facts.forwarding;
                (
                    Fwd {
                        tunnel,
                        uplink,
                        hotspot,
                    },
                    facts.ids,
                    facts.overlaps_sharing_range,
                    facts.hotspot_in_range,
                )
            }
            Err(_) => (
                Fwd {
                    tunnel: None,
                    uplink: None,
                    hotspot: None,
                },
                AdapterIds::none(),
                false,
                None,
            ),
        };
        let (ts, devices) = gate(service::query(), || match self.join_apartment() {
            Ok(()) => control::state(&ids),
            Err(_) => (TsWord::Err, None),
        });
        Live {
            ts,
            devices,
            fwd,
            ids,
            overlap,
            hs_in_range,
        }
    }

    fn stop(&mut self) -> OpOutcome {
        if let Err(code) = self.join_apartment() {
            return failed(code);
        }
        match self.adapters() {
            Err(outcome) => outcome,
            Ok(ids) => control::stop(&ids),
        }
    }

    /// Gives back what the hotspot shared before, by adapter id, in memory only.
    fn start_prior(&mut self, adapter: u128) -> OpOutcome {
        match self.join_apartment() {
            Err(code) => failed(code),
            Ok(()) => control::start_through(adapter),
        }
    }

    fn can_point(&mut self) -> bool {
        sharing::is_there()
    }

    /// The source and the hotspot by their adapters of now. Without one of the two nothing is asked.
    fn point(&mut self, at: Source) -> Option<Pointed> {
        let nothing = (End::None, End::None);
        let not_asked = |outcome| {
            Some(Pointed {
                outcome,
                before: nothing,
                after: nothing,
            })
        };
        let ids = match self.adapters() {
            Ok(ids) => ids,
            Err(outcome) => return not_asked(outcome),
        };
        let source = match at {
            Source::Tunnel => ids.tunnel,
            Source::Ordinary(guid) => adapters::index(guid),
        };
        let (Some(source), Some(hotspot)) = (source, ids.hotspot) else {
            return not_asked(failed_without_code());
        };
        let change = sharing::point(source, hotspot)?;
        let words = |(source, devices)| (end_of(source, &ids), end_of(devices, &ids));
        Some(Pointed {
            outcome: change.outcome,
            before: words(change.before),
            after: words(change.after),
        })
    }

    fn pass(&mut self, on: bool) -> OpOutcome {
        match self.adapters() {
            Err(outcome) => outcome,
            Ok(ids) => match ids.hotspot {
                Some(hotspot) => sharing::pass(hotspot, on, &mut self.held_v6),
                None => failed_without_code(),
            },
        }
    }

    fn adapter_exists(&mut self, guid: u128) -> Option<bool> {
        adapters::exists(guid)
    }

    fn octets(&mut self, ids: &AdapterIds) -> Readings {
        adapters::octets(ids)
    }

    fn load(&mut self) -> Loaded {
        record::load()
    }

    fn save(&mut self, record: &Record) -> bool {
        record::make_home().is_some_and(|dir| record::save(&dir, record))
    }

    /// A record in a folder that is not ours is as good as none: nobody will read it.
    fn clear(&mut self) -> bool {
        record::home().is_none_or(|dir| record::clear(&dir))
    }

    fn pause(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn guard(&mut self) -> GuardFacts {
        guard::facts()
    }

    fn watch(&mut self, on: bool) {
        self.observer = on.then(|| observer::watch(&self.shared));
    }

    /// Both plate calls go to the main thread and return at once: the worker never waits for a
    /// window, and the thread keeps their order.
    fn notice(&mut self, notice: Notice) {
        let Some(app) = &self.app else {
            return;
        };
        let plate = app.clone();
        let _ = app.run_on_main_thread(move || {
            crate::notify::fire_hotspot_plate(&plate, notice);
        });
    }

    fn notice_gone(&mut self) {
        if let Some(app) = &self.app {
            crate::notify::dismiss_hotspot_plate(app);
        }
    }

    fn set_guard(&mut self, wanted: bool) -> bool {
        guard::set(wanted)
    }

    /// One adapter list and one registry value: no WinRT call and no question to the service.
    fn glance(&mut self) -> Option<Glance> {
        let facts = adapters::read().ok()?;
        let policy = policy_forbids(read_policy())?;
        let [_, _, hotspot] = facts.forwarding;
        Some(Glance {
            wifi: facts.has_wifi,
            policy,
            // A flag that cannot be read counts as not forwarding.
            hotspot_forwards: hotspot == Some(true) || facts.a_radio_forwards,
        })
    }

    fn owner_alive(&mut self, pid: u32, started: u64) -> bool {
        crate::processes::our_app_runs(pid, started)
    }

    fn capability(&mut self) -> Option<Support> {
        if self.join_apartment().is_err() {
            return Some(Support::Unknown);
        }
        let tunnel = self.adapters().ok()?.tunnel_guid?;
        control::capability(tunnel).map(Support::of_capability)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_value_of_zero_forbids_and_a_missing_one_does_not() {
        use std::io::{Error, ErrorKind};
        assert_eq!(policy_forbids(Ok(0)), Some(true));
        assert_eq!(policy_forbids(Ok(1)), Some(false));
        assert_eq!(
            policy_forbids(Err(Error::from(ErrorKind::NotFound))),
            Some(false)
        );
        assert_eq!(
            policy_forbids(Err(Error::from(ErrorKind::PermissionDenied))),
            None
        );
    }

    #[test]
    fn an_end_of_the_sharing_is_named_by_its_adapter() {
        let ids = AdapterIds {
            tunnel: Some(7),
            uplink: Some(3),
            hotspot: Some(9),
            ..AdapterIds::none()
        };
        assert_eq!(end_of(Some(7), &ids), End::Tunnel);
        assert_eq!(end_of(Some(3), &ids), End::Uplink);
        assert_eq!(end_of(Some(9), &ids), End::Hotspot);
        assert_eq!(end_of(Some(4), &ids), End::Other);
        assert_eq!(end_of(None, &ids), End::None);
        // An adapter that is not there is no match for an end that is not there.
        assert_eq!(end_of(None, &AdapterIds::none()), End::None);
        assert_eq!(end_of(Some(7), &AdapterIds::none()), End::Other);
    }

    #[test]
    fn no_windows_call_while_the_service_is_stopped() {
        let never =
            || -> (TsWord, Option<u32>) { panic!("a Windows call while the service is down") };
        assert_eq!(gate(ServiceWord::Stopped, never), (TsWord::Off, None));
        assert_eq!(gate(ServiceWord::Pending, never), (TsWord::Trans, None));
        assert_eq!(gate(ServiceWord::Na, never), (TsWord::Na, None));
        // Only a running service is asked, and its answer is passed on as it is.
        assert_eq!(
            gate(ServiceWord::Running, || (TsWord::On, Some(2))),
            (TsWord::On, Some(2))
        );
        assert_eq!(
            gate(ServiceWord::Running, || (TsWord::Err, None)),
            (TsWord::Err, None)
        );
    }
}
