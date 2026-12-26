//! What the app settles about its own process before anything else in it runs.
//!
//! The app has administrator rights, and its environment comes from the signed-in user: whatever a
//! program without such rights has written under `HKCU\Environment` is in it, also when the logon
//! task starts the app without a question. Some of those variables name code that is then loaded
//! with the rights of the app. They are put right once, before WebView2 and before the first
//! program that the app starts, because those programs get the same environment.

use std::ffi::OsString;
use std::path::Path;

/// How the names begin that are taken out, in capitals: Windows does not tell names apart by case.
///
/// * `WEBVIEW2_`: the folder of the browser that WebView2 loads, its command line, its profile.
/// * `COR_` and `COMPLUS_`: .NET loads a profiler or another runtime from there, and PowerShell is
///   a .NET program.
const TAKEN_OUT: [&str; 3] = ["WEBVIEW2_", "COR_", "COMPLUS_"];

/// What has to change in an environment with these `names`: a name without a value goes.
///
/// The folders of Windows come from Windows itself. PowerShell looks for modules in the Documents
/// folder of the user first, so an empty `PSModulePath` would not do.
fn changes(
    names: impl IntoIterator<Item = OsString>,
    windows: Option<&Path>,
) -> Vec<(OsString, Option<OsString>)> {
    let mut changes: Vec<(OsString, Option<OsString>)> = names
        .into_iter()
        .filter(|name| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            TAKEN_OUT.iter().any(|start| name.starts_with(start))
        })
        .map(|name| (name, None))
        .collect();
    let Some(windows) = windows else {
        return changes;
    };
    let system = windows.join("System32");
    let mut set = |name: &str, value: OsString| changes.push((name.into(), Some(value)));
    set("SystemRoot", windows.into());
    set("windir", windows.into());
    set("ComSpec", system.join("cmd.exe").into());
    set(
        "PSModulePath",
        system.join(r"WindowsPowerShell\v1.0\Modules").into(),
    );
    changes
}

/// Once, first thing in `main()`: nothing else runs yet that could read the environment.
pub(crate) fn settle() {
    let names: Vec<OsString> = std::env::vars_os().map(|(name, _)| name).collect();
    let windows = crate::commands::config_folder::windows_dir();
    for (name, value) in changes(names, windows.as_deref()) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    leave_the_priority_of_the_scheduler();
}

/// A logon task that says nothing about it gets a priority one step below the usual one, and every
/// program that the app starts, the core too, would get the same. The tasks that earlier versions
/// registered say nothing.
fn leave_the_priority_of_the_scheduler() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetPriorityClass, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS,
    };
    // SAFETY: the handle of the own process is a constant that is never closed.
    unsafe {
        let own = GetCurrentProcess();
        if GetPriorityClass(own) == BELOW_NORMAL_PRIORITY_CLASS {
            SetPriorityClass(own, NORMAL_PRIORITY_CLASS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_that_names_code_to_load_is_taken_out() {
        let foreign = [
            "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
            "webview2_additional_browser_arguments",
            "COR_ENABLE_PROFILING",
            "Cor_Profiler_Path",
            "COMPlus_InstallRoot",
        ];
        let kept = ["Path", "CORNER", "MY_WEBVIEW2_NOTE", "TEMP"];
        let found = changes(foreign.iter().chain(&kept).map(OsString::from), None);
        let gone: Vec<_> = found
            .iter()
            .map(|(name, value)| (name.to_str().unwrap(), value.is_none()))
            .collect();
        assert_eq!(gone, foreign.map(|name| (name, true)));
    }

    #[test]
    fn the_folders_of_windows_come_from_windows_and_no_module_from_the_user() {
        let found = changes([], Some(Path::new(r"D:\Win")));
        let of = |name: &str| {
            let (_, value) = found.iter().find(|(n, _)| n == name).expect(name);
            value.clone().unwrap().into_string().unwrap()
        };
        assert_eq!(of("SystemRoot"), r"D:\Win");
        assert_eq!(of("windir"), r"D:\Win");
        assert_eq!(of("ComSpec"), r"D:\Win\System32\cmd.exe");
        assert_eq!(
            of("PSModulePath"),
            r"D:\Win\System32\WindowsPowerShell\v1.0\Modules"
        );
    }

    #[test]
    fn it_is_settled_before_webview2_and_every_powershell_is_the_one_of_windows() {
        let main = include_str!("main.rs");
        let settled = main.find("trusttunnel_lib::settle_own_process()").unwrap();
        assert!(
            settled
                < main
                    .find("trusttunnel_lib::init_data_root_early()")
                    .unwrap()
        );
        assert!(settled < main.find("trusttunnel_lib::run()").unwrap());
        for source in [
            include_str!("dns_guard.rs"),
            include_str!("diagnostics.rs"),
            include_str!("commands/updater.rs"),
        ] {
            assert!(!source.contains("Command::new(\"powershell"));
        }
    }
}
