//! Tells the Windows DNS client about the tunnel's DNS servers (CONN-DNS-03).
//!
//! The core gives the tunnel adapter its DNS servers by writing them into the registry and tells
//! nobody. The Windows DNS client keeps its settings in memory, so it learns about the new servers
//! only from an adapter event that happens to come after the write. When it misses them it goes on
//! asking the old server, and the core blocks port 53 to everything outside the tunnel: no site
//! opens by name although the VPN works. `SERVICE_CONTROL_PARAMCHANGE` makes the service read its
//! settings again. It changes no setting and neither starts nor stops anything.
//!
//! The same after a core, when its adapter has gone: `dns_guard` calls [`settle`].

use crate::logging::log_app;

/// Sends the one signal. The error is the Windows code, never its text (D-29).
#[cfg(all(windows, not(test)))]
fn send_signal() -> Result<(), u32> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::Services::{
        CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
        SERVICE_CONTROL_PARAMCHANGE, SERVICE_PAUSE_CONTINUE, SERVICE_STATUS,
    };
    let code = |e: windows::core::Error| e.code().0 as u32;
    // SAFETY: both handles are closed on every path out; `status` is owned by this frame.
    unsafe {
        let manager =
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).map_err(code)?;
        let sent = match OpenServiceW(manager, w!("Dnscache"), SERVICE_PAUSE_CONTINUE) {
            Ok(service) => {
                let mut status = SERVICE_STATUS::default();
                let sent = ControlService(service, SERVICE_CONTROL_PARAMCHANGE, &mut status);
                let _ = CloseServiceHandle(service);
                sent.map_err(code)
            }
            Err(e) => Err(code(e)),
        };
        let _ = CloseServiceHandle(manager);
        sent
    }
}

/// Unit tests never signal the development machine's own DNS client.
#[cfg(any(not(windows), test))]
fn send_signal() -> Result<(), u32> {
    Ok(())
}

const TUNNEL_UP: &str = "the tunnel DNS";
const TUNNEL_GONE: &str = "its settings without the tunnel";

/// The log line of one signal: a fixed text and, on failure, a number.
fn signal_line(sent: Result<(), u32>, what: &'static str) -> (&'static str, String) {
    match sent {
        Ok(()) => (
            "INFO",
            format!("[vpn] Windows DNS client told to read {what} (CONN-DNS-03)"),
        ),
        Err(code) => (
            "WARN",
            format!("[vpn] Windows DNS client could not be told to read {what} err=0x{code:08X} (CONN-DNS-03)"),
        ),
    }
}

/// Blocking, a few milliseconds. A failure is logged and changes nothing else.
fn tell_blocking(what: &'static str) {
    let (level, line) = signal_line(send_signal(), what);
    log_app(level, &line);
}

/// Every connect: the tunnel adapter has its DNS servers now. Returns at once, so the connect never
/// waits for Windows.
pub(crate) fn tell_dns_client() {
    tauri::async_runtime::spawn_blocking(|| tell_blocking(TUNNEL_UP));
}

/// The core is dead and its adapter with it: Windows reads what is left and forgets the answers
/// that came through the tunnel. Blocking, a few milliseconds.
pub(crate) fn settle() {
    tell_blocking(TUNNEL_GONE);
    flush_cache();
}

/// Drops the answers Windows remembers, in milliseconds (`Clear-DnsClientCache` starts PowerShell
/// for the same call).
#[cfg(all(windows, not(test)))]
pub(crate) fn flush_cache() {
    #[link(name = "dnsapi", kind = "raw-dylib")]
    extern "system" {
        fn DnsFlushResolverCache() -> i32;
    }
    // SAFETY: the function takes nothing and returns a BOOL; a failed flush is harmless.
    let _ = unsafe { DnsFlushResolverCache() };
}

#[cfg(any(not(windows), test))]
pub(crate) fn flush_cache() {}

/// Names are silent: send the signal again and drop the remembered answers.
pub(crate) async fn tell_again_and_flush() {
    let _ = tauri::async_runtime::spawn_blocking(|| {
        tell_blocking(TUNNEL_UP);
        flush_cache();
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn production() -> String {
        let source = include_str!("./dns_client.rs").replace("\r\n", "\n");
        source
            .split("#[cfg(test)]\nmod tests")
            .next()
            .unwrap()
            .to_string()
    }

    #[test]
    fn the_line_is_a_fixed_text_or_a_number() {
        for what in [TUNNEL_UP, TUNNEL_GONE] {
            let (level, line) = signal_line(Ok(()), what);
            assert_eq!(level, "INFO");
            assert!(line.contains(what) && !line.contains("0x"));
            let (level, line) = signal_line(Err(0x8007_0005), what);
            assert_eq!(level, "WARN");
            assert!(
                line.contains(what) && line.contains("err=0x80070005"),
                "{line}"
            );
        }
    }

    #[test]
    fn the_module_can_only_ask_the_dns_client_to_read_its_settings_again() {
        let source = production();
        assert_eq!(
            source.matches("ControlService(").count(),
            1,
            "one control call"
        );
        assert!(source.contains("ControlService(service, SERVICE_CONTROL_PARAMCHANGE"));
        assert_eq!(source.matches("w!(").count(), 1, "one service name");
        assert!(source.contains("w!(\"Dnscache\")"));
        for forbidden in [
            "StartService",
            "SERVICE_CONTROL_STOP",
            "SERVICE_STOP",
            "ChangeServiceConfig",
            "DeleteService",
            "CreateService",
            "SERVICE_ALL_ACCESS",
            "Command::new",
            "powershell",
            "RegSetValue",
        ] {
            assert!(!source.contains(forbidden), "{forbidden} must not be here");
        }
    }
}
