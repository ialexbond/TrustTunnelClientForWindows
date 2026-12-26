//! One-shot helpers the uninstaller runs through the installed executable (D-09).
//!
//! NSIS cannot read a process image path and, by project rule, never branches on a tool's output.
//! So the identity check lives here: `trusttunnel.exe --tt-stop-install-processes <dir>` ends the
//! TrustTunnel processes that run from `<dir>` and nothing else.

/// Argument that turns the installed executable into the "stop my processes" helper.
///
/// Cross-version contract: the installer of build N runs the helper of the installed build N-1
/// (38-16), so this literal and its meaning must never change. The NSIS files carry the same
/// literal; a lifecycle test pins that they agree.
pub const STOP_ARG: &str = "--tt-stop-install-processes";

/// Argument that turns the installed executable into the "erase this account's secrets" helper
/// (D-08): `<exe> <ERASE_ARG>`, no further argument.
///
/// Same cross-version contract as [`STOP_ARG`]: an uninstaller of build N may run the executable
/// of build N-1, so this literal and its meaning must never change. The NSIS files carry the same
/// literal; a lifecycle test pins that they agree.
pub const ERASE_ARG: &str = "--tt-erase-account-secrets";

/// Argument that turns the installed executable into the "give the shared hotspot back" helper
/// (D-21): `<exe> <RESTORE_SHARING_ARG>`, no further argument.
///
/// Same cross-version contract as [`STOP_ARG`]. The NSIS files carry the same literal; a lifecycle
/// test pins that they agree.
pub const RESTORE_SHARING_ARG: &str = "--tt-restore-sharing";

/// Helper exit codes. NSIS never reads them (lifecycle rule); they exist for tests and manual runs.
const EXIT_OK: i32 = 0;
/// Stop mode: a process survived. Erase mode: something could not be erased (a refused link, a
/// failed delete). Restore mode: the hotspot is not given back yet.
const EXIT_SURVIVORS: i32 = 3;
const EXIT_BAD_ARGS: i32 = 4;

/// What the helper was asked to do.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Stop(String),
    EraseAccountSecrets,
    RestoreSharing,
}

/// The VPN core's image name. The other allowed name is this very executable's own file name, so a
/// renamed build still works.
const CORE_IMAGE_NAME: &str = "trusttunnel_client.exe";

/// How long one terminated process may take to disappear.
#[cfg(windows)]
const STOP_WAIT_MS: u32 = 5000;

/// Called first thing in `main()`. `Some(exit code)` when this process was started as a helper
/// (`<exe> <helper arg> ...`); `None` for every normal launch, which then proceeds untouched.
/// The argument is recognised only in position 1, like the Ctrl+C helper.
pub fn helper_exit_code_from_args(args: impl IntoIterator<Item = String>) -> Option<i32> {
    match parse_request(args)? {
        Ok(Request::Stop(dir)) => Some(stop_processes_in(&dir)),
        Ok(Request::EraseAccountSecrets) => Some(erase_account_secrets()),
        Ok(Request::RestoreSharing) => Some(restore_sharing()),
        Err(code) => Some(code),
    }
}

/// One arm per helper argument; the next helper adds its own arm here.
fn parse_request(args: impl IntoIterator<Item = String>) -> Option<Result<Request, i32>> {
    let mut args = args.into_iter().skip(1);
    match args.next().as_deref() {
        Some(STOP_ARG) => {
            let dir = args.next();
            if args.next().is_some() {
                return Some(Err(EXIT_BAD_ARGS));
            }
            Some(match dir.filter(|d| folder_argument_is_acceptable(d)) {
                Some(dir) => Ok(Request::Stop(dir)),
                None => Err(EXIT_BAD_ARGS),
            })
        }
        Some(ERASE_ARG) => Some(match args.next() {
            None => Ok(Request::EraseAccountSecrets),
            Some(_) => Err(EXIT_BAD_ARGS),
        }),
        Some(RESTORE_SHARING_ARG) => Some(match args.next() {
            None => Ok(Request::RestoreSharing),
            Some(_) => Err(EXIT_BAD_ARGS),
        }),
        _ => None,
    }
}

/// Erase mode (D-08): this account's folders in the protected tree (the secrets, the snapshot of the
/// system DNS) and its old Credential Manager entries.
/// Both parts are always tried; the exit code is 0 only when both succeeded and 3 otherwise.
/// Nothing is logged, and no path, SID or credential target is printed (D-29, E-10); NSIS never
/// reads the result either (lifecycle rule).
fn erase_account_secrets() -> i32 {
    let folder = crate::secret_store::erase_account();
    let credentials = crate::secret_store::erase_legacy_credentials();
    if folder.is_ok() && credentials.is_ok() {
        EXIT_OK
    } else {
        EXIT_SURVIVORS
    }
}

/// Restore mode (D-21): the hotspot an earlier run left shared goes back to what it was. Nothing
/// is printed, and NSIS never reads the result (lifecycle rule).
fn restore_sharing() -> i32 {
    if crate::hotspot::restore_for_uninstall() {
        EXIT_OK
    } else {
        EXIT_SURVIVORS
    }
}

/// SAFETY-01, whitelist first: an absolute drive path (`X:\...`), no `..` segment, none of the
/// characters Windows forbids in a path and no control character, and an existing directory.
fn folder_argument_is_acceptable(dir: &str) -> bool {
    if !has_drive_prefix(dir) {
        return false;
    }
    if dir
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*' | '/'))
    {
        return false;
    }
    // `:` is only legal as the drive separator.
    if dir[2..].contains(':') {
        return false;
    }
    if dir.split('\\').any(|segment| segment == "..") {
        return false;
    }
    std::path::Path::new(dir).is_dir()
}

/// The stop decision, pure. True only when the image is a direct child of `dir` (case and `\\?\`
/// insensitive, trailing separator and trailing `\.` ignored), its file name is in
/// `allowed_names` (lower case) and it is not this process. A prefix sibling (`C:\App2`), a
/// subfolder or another file name never matches.
fn should_stop(image: &str, dir: &str, allowed_names: &[&str], pid: u32, own_pid: u32) -> bool {
    if pid == own_pid {
        return false;
    }
    let image = crate::commands::vpn::normalize_win_path(image);
    let dir_text = crate::commands::vpn::normalize_win_path(dir);
    // The installer passes `<folder>\.`, so that a drive root never ends in `\"` on its command
    // line (installer-hooks.nsh, TT_STOP_INSTALL_PROCESSES).
    let dir = dir_text
        .strip_suffix(r"\.")
        .unwrap_or(&dir_text)
        .trim_end_matches('\\');
    let Some((parent, file)) = image.rsplit_once('\\') else {
        return false;
    };
    parent == dir && allowed_names.contains(&file)
}

/// `should_stop` for an image path read from another process's handle, against every spelling of
/// the folder in `dirs`. That path belongs to a process anyone may have started, so text decides
/// first and the filesystem is touched (`resolve`, `canonical_or_same` in production) only for a
/// local drive path that may hold a short (8.3) spelling, which always carries `~`. A UNC or
/// device image is never ours, because the folder is always a drive path; resolving one would make
/// this elevated helper authenticate to a host that process's owner picked, or hang on one that
/// never answers.
fn image_is_ours(
    image: &str,
    dirs: &[&str],
    allowed_names: &[&str],
    pid: u32,
    own_pid: u32,
    resolve: impl FnOnce(&str) -> String,
) -> bool {
    if pid == own_pid || !is_local_drive_path(image) {
        return false;
    }
    let in_folder = |image: &str| {
        dirs.iter()
            .any(|dir| should_stop(image, dir, allowed_names, pid, own_pid))
    };
    in_folder(image) || (image.contains('~') && in_folder(&resolve(image)))
}

/// `X:\...`, also in the `\\?\X:\...` spelling. `\\host\share\...`, `\\?\UNC\...` and `\\.\...`
/// never are.
fn is_local_drive_path(path: &str) -> bool {
    has_drive_prefix(path.strip_prefix(r"\\?\").unwrap_or(path))
}

fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

#[cfg(not(windows))]
fn stop_processes_in(_dir: &str) -> i32 {
    EXIT_OK
}

/// Ends every allowed-name process whose image lies directly inside `dir`, in any session.
/// Identity is read from a process handle: open it, read its image path from that same handle,
/// terminate that same handle. No saved PID and no name-only kill, so a recycled PID or a copy
/// from another folder is never touched. No path, SID or name is logged (D-29).
#[cfg(windows)]
fn stop_processes_in(dir: &str) -> i32 {
    enable_debug_privilege();

    let mut names: Vec<String> = Vec::new();
    if let Some(own) = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
    {
        names.push(own);
    }
    if !names.iter().any(|n| n == CORE_IMAGE_NAME) {
        names.push(CORE_IMAGE_NAME.to_string());
    }
    let allowed: Vec<&str> = names.iter().map(String::as_str).collect();
    stop_named_processes_in(dir, &allowed)
}

/// The walk of `stop_processes_in` over exactly the lower-case image names in `allowed`. The
/// real-process tests pass a name only they use, so the walk never opens a process they did not
/// start (a running VPN core above all, which an unelevated test cannot open and would count).
#[cfg(windows)]
fn stop_named_processes_in(dir: &str, allowed: &[&str]) -> i32 {
    let own_pid = std::process::id();

    // 8.3 and junction spellings of the folder must compare equal to the loader's spelling, so the
    // folder is compared both canonical and as given. Only this folder is resolved up front; an
    // image path is resolved only under `image_is_ours`'s rules.
    let canonical = canonical_or_same(dir);
    let dirs = [canonical.as_str(), dir];

    // App images first, the core last.
    let mut candidates = candidate_processes(allowed);
    candidates.sort_by_key(|(_, name)| name == CORE_IMAGE_NAME);

    stop_candidates(&candidates, &dirs, allowed, own_pid)
}

/// The stop walk over `(pid, image name)` candidates, in the given order.
///
/// A candidate that ended after the snapshot is not a survivor. That is the normal case, not a
/// race: when the app goes first, its Job Object ends the core before the walk reaches it. Such a
/// PID no longer opens ("stopped"), opens as an already signalled process, or opens while it is
/// still terminating, with its image possibly still mapped. TerminateProcess may refuse the last
/// two, so a process judged ours is waited on whatever that call returned, and only its state
/// after the wait decides.
#[cfg(windows)]
fn stop_candidates(
    candidates: &[(u32, String)],
    dirs: &[&str],
    allowed: &[&str],
    own_pid: u32,
) -> i32 {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    // SAFETY (callers): `handle` is open with SYNCHRONIZE access.
    let has_exited = |handle: HANDLE| unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 };

    let mut survivors = 0;
    for &(pid, _) in candidates {
        // SAFETY: documented Win32 calls on a handle opened here and closed on every path.
        unsafe {
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if handle.is_null() {
                // Gone since the snapshot: stopped. Otherwise (another session without the
                // privilege) counted, not touched.
                if !open_failure_means_gone(GetLastError()) {
                    survivors += 1;
                }
                continue;
            }
            let survived = match crate::commands::vpn::image_path_of_handle(handle) {
                // Unknown identity: left alone, counted while it still runs.
                None => !has_exited(handle),
                // Another folder: not ours, not counted.
                Some(image)
                    if !image_is_ours(&image, dirs, allowed, pid, own_pid, canonical_or_same) =>
                {
                    false
                }
                Some(_) => {
                    // The call result is not the verdict: it refuses a process that already
                    // ended or is still ending, and the second must be waited on like the one
                    // it does end, or the uninstall may delete files that process still maps.
                    let _ = TerminateProcess(handle, 1);
                    WaitForSingleObject(handle, STOP_WAIT_MS);
                    !has_exited(handle)
                }
            };
            CloseHandle(handle);
            if survived {
                survivors += 1;
            }
        }
    }
    if survivors == 0 {
        EXIT_OK
    } else {
        EXIT_SURVIVORS
    }
}

/// OpenProcess reports a PID that no longer exists as ERROR_INVALID_PARAMETER; any other failure
/// (ERROR_ACCESS_DENIED above all) is a live process the helper could not reach.
#[cfg(windows)]
fn open_failure_means_gone(last_error: u32) -> bool {
    last_error == windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER
}

/// Canonical spelling of an existing path (the `\\?\` prefix is left to `normalize_win_path`);
/// the raw text when it cannot be resolved.
#[cfg(windows)]
fn canonical_or_same(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// `(pid, lower-case image name)` of every process whose image name is in `allowed`.
#[cfg(windows)]
pub(crate) fn candidate_processes(allowed: &[&str]) -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut found = Vec::new();
    // SAFETY: documented ToolHelp calls; the snapshot handle is closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            if allowed.contains(&name.as_str()) {
                found.push((entry.th32ProcessID, name));
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// Best effort: SeDebugPrivilege lets an administrator open the app of another user's session.
/// Any failure is ignored; processes that cannot be opened are counted by the caller.
#[cfg(windows)]
fn enable_debug_privilege() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: documented token calls on our own process; the token handle is closed.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return;
        }
        let name: Vec<u16> = "SeDebugPrivilege\0".encode_utf16().collect();
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) != 0 {
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(
                token,
                0,
                &privileges,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        CloseHandle(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 2] = ["trusttunnel.exe", "trusttunnel_client.exe"];

    fn stop(image: &str, dir: &str) -> bool {
        should_stop(image, dir, &NAMES, 100, 200)
    }

    #[test]
    fn stops_the_core_directly_inside_the_folder() {
        assert!(stop(r"C:\App\trusttunnel_client.exe", r"C:\App"));
        assert!(stop(r"C:\App\trusttunnel.exe", r"C:\App"));
    }

    #[test]
    fn never_touches_a_prefix_sibling_or_a_subfolder() {
        assert!(!stop(r"C:\App2\trusttunnel_client.exe", r"C:\App"));
        assert!(!stop(r"C:\App\sub\trusttunnel_client.exe", r"C:\App"));
        assert!(!stop(r"C:\Other\trusttunnel_client.exe", r"C:\App"));
    }

    #[test]
    fn ignores_case_trailing_separator_and_verbatim_prefix() {
        assert!(stop(r"\\?\c:\app\TRUSTTUNNEL_CLIENT.EXE", r"C:\App\"));
    }

    #[test]
    fn a_folder_ending_in_a_dot_segment_is_the_folder_itself() {
        assert!(stop(r"C:\App\trusttunnel_client.exe", r"C:\App\."));
        assert!(stop(r"D:\trusttunnel.exe", r"D:\."));
        // `$INSTDIR\.` at a drive root, where `$INSTDIR` already ends in a backslash.
        assert!(stop(r"D:\trusttunnel.exe", r"D:\\."));
        assert!(!stop(r"C:\App\sub\trusttunnel_client.exe", r"C:\App\."));
        assert!(!stop(r"C:\App\trusttunnel.exe", r"C:\."));
    }

    #[test]
    fn never_touches_other_images_in_the_folder() {
        assert!(!stop(r"C:\App\uninstall.exe", r"C:\App"));
        assert!(!stop(r"C:\App\other.exe", r"C:\App"));
    }

    #[test]
    fn never_touches_its_own_pid() {
        assert!(!should_stop(
            r"C:\App\trusttunnel.exe",
            r"C:\App",
            &NAMES,
            200,
            200
        ));
    }

    /// A resolver that fails the test if the decision touches the filesystem.
    fn no_filesystem(path: &str) -> String {
        panic!("the filesystem was touched for {path}")
    }

    fn ours(image: &str, dir: &str, resolve: impl FnOnce(&str) -> String) -> bool {
        image_is_ours(image, &[dir], &NAMES, 100, 200, resolve)
    }

    #[test]
    fn a_network_or_device_image_is_rejected_without_touching_the_filesystem() {
        for image in [
            r"\\attacker-host\share\trusttunnel_client.exe",
            r"\\attacker-host\share\trusttunnel.exe",
            r"\\?\UNC\attacker-host\share\trusttunnel_client.exe",
            r"\\.\pipe\trusttunnel_client.exe",
            r"\\attacker-host\share\PROGRA~1\trusttunnel_client.exe",
        ] {
            assert!(!ours(image, r"C:\App", no_filesystem), "{image}");
        }
    }

    #[test]
    fn a_local_image_is_decided_on_text_alone() {
        assert!(ours(
            r"C:\App\trusttunnel_client.exe",
            r"C:\App",
            no_filesystem
        ));
        assert!(ours(
            r"\\?\C:\App\trusttunnel_client.exe",
            r"C:\App",
            no_filesystem
        ));
        assert!(!ours(
            r"C:\Other\trusttunnel_client.exe",
            r"C:\App",
            no_filesystem
        ));
        assert!(!ours(
            r"C:\App2\trusttunnel_client.exe",
            r"C:\App",
            no_filesystem
        ));
    }

    #[test]
    fn a_short_spelling_is_resolved_before_the_folder_check() {
        let long = |_: &str| r"C:\Program Files\App\trusttunnel_client.exe".to_string();
        assert!(ours(
            r"C:\PROGRA~1\App\trusttunnel_client.exe",
            r"C:\Program Files\App",
            long
        ));
        let elsewhere = |_: &str| r"C:\Program Files\Other\trusttunnel_client.exe".to_string();
        assert!(!ours(
            r"C:\PROGRA~1\Other\trusttunnel_client.exe",
            r"C:\Program Files\App",
            elsewhere
        ));
    }

    #[test]
    fn any_of_the_folder_spellings_matches() {
        assert!(image_is_ours(
            r"C:\App\trusttunnel_client.exe",
            &[r"C:\Canonical", r"C:\App"],
            &NAMES,
            100,
            200,
            no_filesystem
        ));
    }

    #[test]
    fn its_own_image_is_never_resolved_or_matched() {
        assert!(!image_is_ours(
            r"C:\PROGRA~1\App\trusttunnel.exe",
            &[r"C:\PROGRA~1\App"],
            &NAMES,
            200,
            200,
            no_filesystem
        ));
    }

    #[cfg(windows)]
    #[test]
    fn only_a_missing_pid_counts_as_gone_when_it_does_not_open() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
        assert!(open_failure_means_gone(ERROR_INVALID_PARAMETER));
        assert!(!open_failure_means_gone(ERROR_ACCESS_DENIED));
        assert!(!open_failure_means_gone(0));
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(windows)]
    #[test]
    fn a_stop_request_for_an_existing_folder_is_parsed() {
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        assert_eq!(
            parse_request(args(&["trusttunnel.exe", STOP_ARG, &dir])),
            Some(Ok(Request::Stop(dir)))
        );
    }

    /// The installer passes `"$INSTDIR\."` (TT_STOP_INSTALL_PROCESSES). For a folder that is
    /// `X:\dir\.`, and for a drive root, where `$INSTDIR` is `X:\`, it is `X:\\.`. Both parse.
    #[cfg(windows)]
    #[test]
    fn a_folder_ending_in_a_dot_segment_is_accepted() {
        let temp = std::env::temp_dir().to_string_lossy().into_owned();
        let temp = temp.trim_end_matches('\\');
        let drive = &temp[..2];
        for dir in [
            format!(r"{temp}\."),
            format!(r"{drive}\."),
            format!(r"{drive}\\."),
        ] {
            assert_eq!(
                parse_request(args(&["trusttunnel.exe", STOP_ARG, &dir])),
                Some(Ok(Request::Stop(dir.clone()))),
                "{dir}"
            );
        }
    }

    /// The command line the installer builds, split by the Windows rules `std::env::args` follows
    /// (CommandLineToArgvW applies the same ones here). The old `"$INSTDIR"` form loses a drive
    /// root to the escaped closing quote; the `"$INSTDIR\."` form keeps it.
    #[cfg(windows)]
    #[test]
    fn a_drive_root_survives_the_installer_command_line() {
        fn split(command_line: &str) -> Vec<String> {
            use windows_sys::Win32::Foundation::LocalFree;
            use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
            let wide: Vec<u16> = command_line.encode_utf16().chain([0]).collect();
            let mut count = 0;
            // SAFETY: `wide` is NUL-terminated; the returned block holds `count` NUL-terminated
            // strings and is freed once with LocalFree.
            unsafe {
                let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
                assert!(!argv.is_null());
                let out = (0..count as usize)
                    .map(|i| {
                        let arg = *argv.add(i);
                        let len = (0..).take_while(|&n| *arg.add(n) != 0).count();
                        String::from_utf16_lossy(std::slice::from_raw_parts(arg, len))
                    })
                    .collect();
                LocalFree(argv.cast());
                out
            }
        }

        let temp = std::env::temp_dir().to_string_lossy().into_owned();
        let drive_root = format!(r"{}\", &temp[..2]);
        let exe = r#""C:\Program Files\TrustTunnel\trusttunnel.exe""#;

        let old = split(&format!(r#"{exe} {STOP_ARG} "{drive_root}""#));
        assert_eq!(old[2], format!("{}\"", &drive_root[..2]));
        assert_eq!(parse_request(old), Some(Err(EXIT_BAD_ARGS)));

        let new = split(&format!(r#"{exe} {STOP_ARG} "{drive_root}\.""#));
        let dir = format!(r"{drive_root}\.");
        assert_eq!(new[2], dir);
        assert_eq!(parse_request(new), Some(Ok(Request::Stop(dir))));
    }

    #[test]
    fn bad_stop_arguments_exit_with_four() {
        let bad = |list: &[&str]| parse_request(args(list));
        assert_eq!(bad(&["t.exe", STOP_ARG]), Some(Err(EXIT_BAD_ARGS)));
        assert_eq!(
            bad(&["t.exe", STOP_ARG, "relative"]),
            Some(Err(EXIT_BAD_ARGS))
        );
        assert_eq!(
            bad(&["t.exe", STOP_ARG, r"C:\a\..\b"]),
            Some(Err(EXIT_BAD_ARGS))
        );
        assert_eq!(
            bad(&["t.exe", STOP_ARG, "C:\\bad\u{1}dir"]),
            Some(Err(EXIT_BAD_ARGS))
        );
        assert_eq!(
            bad(&["t.exe", STOP_ARG, r"C:\no\such\folder\anywhere"]),
            Some(Err(EXIT_BAD_ARGS))
        );
        assert_eq!(
            bad(&["t.exe", STOP_ARG, r"C:\a", "extra"]),
            Some(Err(EXIT_BAD_ARGS))
        );
    }

    #[test]
    fn an_erase_request_takes_no_further_argument() {
        assert_eq!(
            parse_request(args(&["t.exe", ERASE_ARG])),
            Some(Ok(Request::EraseAccountSecrets))
        );
        assert_eq!(
            parse_request(args(&["t.exe", ERASE_ARG, "extra"])),
            Some(Err(EXIT_BAD_ARGS))
        );
        // Position 1 only, like the stop helper.
        assert_eq!(
            parse_request(args(&["t.exe", "--autostart", ERASE_ARG])),
            None
        );
    }

    #[test]
    fn a_restore_request_takes_no_further_argument() {
        // Through `parse_request` only: the helper itself would do the real work.
        assert_eq!(
            parse_request(args(&["t.exe", RESTORE_SHARING_ARG])),
            Some(Ok(Request::RestoreSharing))
        );
        assert_eq!(
            parse_request(args(&["t.exe", RESTORE_SHARING_ARG, "extra"])),
            Some(Err(EXIT_BAD_ARGS))
        );
        assert_eq!(
            parse_request(args(&["t.exe", "--autostart", RESTORE_SHARING_ARG])),
            None
        );
        assert_ne!(RESTORE_SHARING_ARG, STOP_ARG);
        assert_ne!(RESTORE_SHARING_ARG, ERASE_ARG);
    }

    #[test]
    fn the_stop_and_erase_arguments_are_different_literals() {
        // The literal itself is pinned against the NSIS files in lifecycle.rs.
        assert_ne!(STOP_ARG, ERASE_ARG);
    }

    #[cfg(windows)]
    mod erase_mode {
        use super::*;
        use crate::secret_store::{enumerate_targets_for_test, erase_fixture, legacy_fixture};

        #[test]
        fn the_helper_erases_this_account_and_its_trusttunnel_entries_and_exits_zero() {
            // Taken before the sandbox, in the order of the store's own erase tests.
            let _live = legacy_fixture::live_cm_test();
            let sandbox = erase_fixture::EraseSandbox::new();
            let user = sandbox.user("e2e");
            let other_service = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
            let _cleanup = legacy_fixture::Cleanup::new("TrustTunnel", &user);
            legacy_fixture::put("TrustTunnel", &user, "pw");
            let other_user = sandbox.user("other");
            // Not legacy-shaped, so the legacy cleanup would refuse it and leave it in the vault.
            let _other = legacy_fixture::EntryCleanup(format!("{other_user}.{other_service}"));
            legacy_fixture::put(&other_service, &other_user, "keep");

            assert_eq!(
                helper_exit_code_from_args(args(&["t.exe", ERASE_ARG])),
                Some(0)
            );

            assert!(!sandbox.account_dir.exists());
            assert!(sandbox.sibling_dir.join("vpn-b.tts").exists());
            let listed = enumerate_targets_for_test();
            assert!(!listed.contains(&format!("{user}.TrustTunnel")));
            assert!(
                listed.contains(&format!("{other_user}.{other_service}")),
                "an entry with another suffix stays"
            );
        }

        #[test]
        fn a_reparse_point_folder_makes_the_helper_exit_three_and_keeps_everything() {
            let sandbox = erase_fixture::EraseSandbox::new();
            let target = sandbox.replace_account_dir_with_junction();

            assert_eq!(
                helper_exit_code_from_args(args(&["t.exe", ERASE_ARG])),
                Some(3)
            );

            assert!(target.join("keep.txt").exists());
            sandbox.remove_junction_and(&target);
        }

        #[test]
        fn a_junction_above_the_account_folder_makes_the_helper_exit_three() {
            let sandbox = erase_fixture::EraseSandbox::new();
            let target = sandbox.replace_secrets_dir_with_junction();
            let lookalike = target.join(sandbox.account_dir.file_name().unwrap());

            assert_eq!(
                helper_exit_code_from_args(args(&["t.exe", ERASE_ARG])),
                Some(3)
            );

            assert!(lookalike.join("keep.txt").exists());
            sandbox.remove_secrets_junction_and(&target);
        }
    }

    #[test]
    fn normal_launches_are_never_taken_for_the_helper() {
        assert_eq!(parse_request(args(&["t.exe"])), None);
        assert_eq!(parse_request(args(&["t.exe", "--autostart"])), None);
        assert_eq!(
            parse_request(args(&["t.exe", "--autostart", STOP_ARG, r"C:\x"])),
            None
        );
        assert_eq!(helper_exit_code_from_args(args(&["t.exe"])), None);
    }

    #[cfg(windows)]
    mod real_processes {
        use super::super::*;
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        /// Ends the child even when an assertion fails first.
        struct Guard(Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn nanos() -> u128 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        }

        fn fresh_dir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "tt-install-helper-{tag}-{}-{}",
                std::process::id(),
                nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            // Long form, as the loader reports it.
            std::fs::canonicalize(&dir).unwrap()
        }

        /// An image name no other process on the machine has (lower case, as the walk compares).
        /// The walk is given only this name, so it never opens the installed VPN core: an
        /// unelevated test cannot open that process and would count it as a survivor.
        fn unique_name() -> String {
            format!("tt-test-{}-{}.exe", std::process::id(), nanos())
        }

        fn start_ping_copy(dir: &Path, name: &str) -> Guard {
            spawn(&install_ping(dir, name))
        }

        /// Copies PING.EXE into `dir` under `name` and returns its path.
        fn install_ping(dir: &Path, name: &str) -> PathBuf {
            let target = dir.join(name);
            std::fs::copy(r"C:\Windows\System32\PING.EXE", &target).unwrap();
            target
        }

        fn spawn(image: &Path) -> Guard {
            // No console input needed, unlike timeout.exe.
            let child = Command::new(image)
                .args(["-n", "120", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Guard(child)
        }

        /// Ends the copy before the helper reaches it, as the app's Job Object ends the core
        /// when the app goes first.
        fn end_now(guard: &mut Guard) {
            guard.0.kill().unwrap();
            guard.0.wait().unwrap();
        }

        fn candidate(guard: &Guard, name: &str) -> (u32, String) {
            (guard.0.id(), name.to_string())
        }

        fn gone_within(guard: &mut Guard, limit: Duration) -> bool {
            let start = Instant::now();
            while start.elapsed() < limit {
                if guard.0.try_wait().unwrap().is_some() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        }

        #[test]
        fn stop_mode_ends_only_the_copy_that_runs_from_the_given_folder() {
            let name = unique_name();
            let dir_a = fresh_dir("a");
            let dir_b = fresh_dir("b");
            let mut in_a = start_ping_copy(&dir_a, &name);
            let mut in_b = start_ping_copy(&dir_b, &name);
            // Let both images load before the walk.
            std::thread::sleep(Duration::from_millis(500));

            let code = stop_named_processes_in(dir_a.to_string_lossy().as_ref(), &[&name]);

            assert!(gone_within(&mut in_a, Duration::from_secs(5)));
            assert_eq!(code, EXIT_OK);
            assert!(
                in_b.0.try_wait().unwrap().is_none(),
                "the same-name process in another folder must keep running"
            );
            drop(in_a);
            drop(in_b);
            let _ = std::fs::remove_dir_all(&dir_a);
            let _ = std::fs::remove_dir_all(&dir_b);
        }

        #[test]
        fn a_copy_that_ended_before_its_turn_is_not_a_survivor() {
            let name = unique_name();
            let dir = fresh_dir("ended");
            let exe = install_ping(&dir, &name);
            let mut live = spawn(&exe);
            // Ended, but a handle is still open, so the process object remains and opens.
            let mut ended = spawn(&exe);
            std::thread::sleep(Duration::from_millis(500));
            end_now(&mut ended);
            let candidates = [candidate(&live, &name), candidate(&ended, &name)];

            let code = stop_candidates(
                &candidates,
                &[dir.to_string_lossy().as_ref()],
                &[&name],
                std::process::id(),
            );

            assert!(gone_within(&mut live, Duration::from_secs(5)));
            assert_eq!(code, EXIT_OK);
            drop(live);
            drop(ended);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_pid_that_no_longer_exists_is_not_a_survivor() {
            let name = unique_name();
            let dir = fresh_dir("vanished");
            let exe = install_ping(&dir, &name);
            let mut live = spawn(&exe);
            let mut vanished = spawn(&exe);
            std::thread::sleep(Duration::from_millis(500));
            let vanished_candidate = candidate(&vanished, &name);
            end_now(&mut vanished);
            // The last handle closes, so the PID no longer opens.
            drop(vanished);
            let candidates = [candidate(&live, &name), vanished_candidate];

            let code = stop_candidates(
                &candidates,
                &[dir.to_string_lossy().as_ref()],
                &[&name],
                std::process::id(),
            );

            assert!(gone_within(&mut live, Duration::from_secs(5)));
            assert_eq!(code, EXIT_OK);
            drop(live);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
