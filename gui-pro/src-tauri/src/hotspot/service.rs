//! The state of the Windows service behind the Mobile Hotspot.
//!
//! The Service Control Manager is asked for the state and nothing else. The handles are opened with the
//! two least rights that allow it (connect, query status), so this file cannot start, stop or change a
//! service.

use windows::core::PCWSTR;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_CONTINUE_PENDING, SERVICE_PAUSE_PENDING, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING,
};

/// Windows Mobile Hotspot Service.
const ICSSVC: &str = "icssvc";

/// What the service answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ServiceWord {
    Running,
    Stopped,
    /// Any state on the way to running or stopped.
    Pending,
    /// The service could not be read, or answered with a state this list does not name.
    Na,
}

/// The pure mapping from the state; `None` is a service that could not be read.
fn map_state(state: Option<SERVICE_STATUS_CURRENT_STATE>) -> ServiceWord {
    let Some(state) = state else {
        return ServiceWord::Na;
    };
    // The state type is a newtype over a number, so an `if` chain, not a `match` on constants.
    if state == SERVICE_RUNNING {
        ServiceWord::Running
    } else if state == SERVICE_STOPPED {
        ServiceWord::Stopped
    } else if state == SERVICE_START_PENDING
        || state == SERVICE_STOP_PENDING
        || state == SERVICE_CONTINUE_PENDING
        || state == SERVICE_PAUSE_PENDING
    {
        ServiceWord::Pending
    } else {
        ServiceWord::Na
    }
}

/// The raw state, or `None` when the manager, the service or the answer is unavailable.
fn read_state() -> Option<SERVICE_STATUS_CURRENT_STATE> {
    // SAFETY: every handle opened below is closed on every path out, including the early returns.
    // `QueryServiceStatus` writes into a stack `SERVICE_STATUS` this frame owns.
    unsafe {
        let manager = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
        let wide: Vec<u16> = ICSSVC.encode_utf16().chain(std::iter::once(0)).collect();
        let state = match OpenServiceW(manager, PCWSTR(wide.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(service) => {
                let mut status = SERVICE_STATUS::default();
                let state = QueryServiceStatus(service, &mut status)
                    .ok()
                    .map(|()| status.dwCurrentState);
                let _ = CloseServiceHandle(service);
                state
            }
            Err(_) => None,
        };
        let _ = CloseServiceHandle(manager);
        state
    }
}

/// Reads the state now. Nothing is logged, and nothing is changed.
pub(super) fn query() -> ServiceWord {
    map_state(read_state())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_map_to_closed_words() {
        assert_eq!(map_state(Some(SERVICE_RUNNING)), ServiceWord::Running);
        assert_eq!(map_state(Some(SERVICE_STOPPED)), ServiceWord::Stopped);
        for pending in [
            SERVICE_START_PENDING,
            SERVICE_STOP_PENDING,
            SERVICE_CONTINUE_PENDING,
            SERVICE_PAUSE_PENDING,
        ] {
            assert_eq!(map_state(Some(pending)), ServiceWord::Pending);
        }
        assert_eq!(map_state(None), ServiceWord::Na);
        assert_eq!(
            map_state(Some(SERVICE_STATUS_CURRENT_STATE(99))),
            ServiceWord::Na
        );
    }

    /// Reads the live service manager, so it never runs with the others.
    #[test]
    #[ignore = "reads the live Service Control Manager"]
    fn the_live_state_is_readable() {
        assert_ne!(query(), ServiceWord::Na);
    }
}
