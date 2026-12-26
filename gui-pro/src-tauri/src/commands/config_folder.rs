//! «Открыть папку» for one saved connection (D-01, E-05).
//!
//! The webview used to hand a folder path to the shell plugin, which forced the plugin's open
//! scope to accept drive paths. That made "open any local path" a primitive of a compromised
//! webview. The scope is now https-only, and this command is the one legitimate way to show a
//! local folder: the webview names a connection id, Rust looks it up in the manifest, confines
//! the file to the data root and opens only the folder that holds it.
//!
//! Errors are bare stable codes. A path never travels in an error string or a log line.

use std::path::{Component, Path, PathBuf};

use crate::commands::manifest::read_manifest;
use crate::commands::paths::validate_app_path_canonical;
use crate::ssh::user_data_dir;

/// The id is not in the manifest, or its file resolves outside the data root.
pub const CONFIG_NOT_FOUND: &str = "CONFIG_NOT_FOUND";
/// The connection is known but the folder that held its file is gone.
pub const CONFIG_FOLDER_MISSING: &str = "CONFIG_FOLDER_MISSING";
/// The folder exists, but Explorer did not start (IN-05).
pub const CONFIG_FOLDER_OPEN_FAILED: &str = "CONFIG_FOLDER_OPEN_FAILED";

/// Resolve the canonical folder that holds the connection `config_id`.
///
/// The id is looked up in the manifest, the entry's file is confined to the data root
/// (`..` and junctions resolve before the comparison), and only its parent is returned.
pub fn config_folder_for(config_id: &str) -> Result<PathBuf, &'static str> {
    let manifest = read_manifest(&user_data_dir()).map_err(|_| CONFIG_NOT_FOUND)?;
    let entry = manifest
        .configs
        .iter()
        .find(|c| c.id == config_id)
        .ok_or(CONFIG_NOT_FOUND)?;

    let canonical = match validate_app_path_canonical(&entry.path) {
        Ok(c) => c,
        // The validator refuses a path whose file AND folder are gone, with the same message
        // it uses for a path outside the root, so the reason is decided here.
        Err(_) if folder_gone_inside_root(&entry.path) => return Err(CONFIG_FOLDER_MISSING),
        Err(_) => return Err(CONFIG_NOT_FOUND),
    };

    let folder = canonical.parent().ok_or(CONFIG_NOT_FOUND)?;
    if !folder.is_dir() {
        return Err(CONFIG_FOLDER_MISSING);
    }
    Ok(folder.to_path_buf())
}

/// True when `raw` is an absolute path without `..` whose nearest existing ancestor lies in
/// the data root: the folder was there once and has been removed. The path is only compared,
/// never opened, and the ancestor is canonicalized, so a junction cannot fake "inside".
fn folder_gone_inside_root(raw: &str) -> bool {
    let path = Path::new(raw);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    let root = user_data_dir();
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    path.ancestors()
        .skip(1)
        .find_map(|a| std::fs::canonicalize(a).ok())
        .is_some_and(|a| a.starts_with(&root))
}

/// Explorer wants a plain `C:\...` path; `canonicalize` yields the `\\?\C:\...` verbatim form.
/// A UNC verbatim path (`\\?\UNC\...`) is left alone.
#[cfg(any(windows, test))]
fn explorer_path(folder: &Path) -> String {
    let text = folder.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text.to_string(),
    }
}

/// Explorer by full path under the Windows folder (fallback `C:\Windows`). The app runs elevated
/// (requireAdministrator), so a bare `explorer` resolved through PATH or the working directory
/// could start a planted binary with administrator rights.
#[cfg(windows)]
fn explorer_exe() -> PathBuf {
    explorer_exe_in(windows_dir())
}

/// Separate from `explorer_exe` so the fallback is testable without the OS lookup.
#[cfg(windows)]
fn explorer_exe_in(windows_dir: Option<PathBuf>) -> PathBuf {
    windows_dir
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("explorer.exe")
}

/// The Windows folder as the OS reports it (FOLDERID_Windows). Not `%SystemRoot%`: an elevated
/// process inherits the user's environment, so a variable set under HKCU\Environment could move
/// a path built from it into a folder the user controls.
#[cfg(windows)]
pub(crate) fn windows_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Windows, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: valid GUID and out pointers; a null token means the current user. The shell
    // allocates `raw`, which must be freed with CoTaskMemFree even when the call fails.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_Windows,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut raw,
        )
    };
    let dir = if hr >= 0 && !raw.is_null() {
        // SAFETY: on success `raw` is a NUL-terminated UTF-16 string owned until freed below.
        let wide = unsafe {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            std::slice::from_raw_parts(raw, len)
        };
        Some(PathBuf::from(std::ffi::OsString::from_wide(wide)))
    } else {
        None
    };
    // SAFETY: `raw` is null or the shell's allocation; CoTaskMemFree accepts both.
    unsafe { CoTaskMemFree(raw as *const core::ffi::c_void) };
    dir.filter(|d| d.is_absolute())
}

/// Start `exe` on `folder`. A launch failure is its own code: the folder was resolved and
/// exists, so reporting it as missing would send the user looking for the wrong problem (IN-05).
#[cfg(windows)]
fn launch_explorer(exe: &Path, folder: &Path) -> Result<(), &'static str> {
    // `spawn` only: explorer exits non-zero even when it opens the folder, so its exit
    // status says nothing. One `.arg()` means no shell and no quoting for spaces or Cyrillic.
    std::process::Command::new(exe)
        .arg(explorer_path(folder))
        .spawn()
        .map(|_| ())
        .map_err(|_| CONFIG_FOLDER_OPEN_FAILED)
}

/// Open the folder that holds the connection `config_id` in the file explorer.
///
/// The webview supplies only the id. Errors are bare codes; the folder path is never part of
/// an error string and is not logged (E-05, D-29).
#[tauri::command]
pub fn open_config_folder(config_id: String) -> Result<(), String> {
    let folder = config_folder_for(&config_id).map_err(str::to_string)?;
    #[cfg(windows)]
    launch_explorer(&explorer_exe(), &folder).map_err(str::to_string)?;
    #[cfg(not(windows))]
    let _ = folder;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::manifest::{read_manifest, write_manifest_atomic, ConfigEntry};
    use crate::ssh::user_data_dir;
    use std::path::Path;
    use std::sync::Mutex;

    /// The tests drive the sandbox data root's real `configs.json`; serialize them.
    static DATA_DIR_TESTS: Mutex<()> = Mutex::new(());

    /// Puts the sandbox manifest back the way it was when the test ends.
    struct ManifestRestore(Option<Vec<u8>>);

    impl ManifestRestore {
        fn capture() -> Self {
            Self(std::fs::read(user_data_dir().join("configs.json")).ok())
        }
    }

    impl Drop for ManifestRestore {
        fn drop(&mut self) {
            let path = user_data_dir().join("configs.json");
            match &self.0 {
                Some(bytes) => {
                    let _ = std::fs::write(&path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    fn entry(id: &str, path: &Path) -> ConfigEntry {
        ConfigEntry {
            id: id.to_string(),
            name: id.to_string(),
            path: path.to_string_lossy().to_string(),
            order: 0,
            last_used: false,
            copy: false,
        }
    }

    fn publish(entries: Vec<ConfigEntry>) {
        let dir = user_data_dir();
        let mut manifest = read_manifest(&dir).unwrap();
        manifest.configs = entries;
        write_manifest_atomic(&dir, &manifest).unwrap();
    }

    fn unique(tag: &str) -> String {
        format!("{tag}-{}", std::process::id())
    }

    #[test]
    fn folder_with_cyrillic_name_and_a_space_resolves() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        let folder = user_data_dir().join(unique("Папка пользователя"));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("германия.toml");
        std::fs::write(&file, "hostname = \"x\"\n").unwrap();
        publish(vec![entry("cf-cyrillic", &file)]);

        let resolved = config_folder_for("cf-cyrillic").unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&folder).unwrap());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn unknown_id_is_not_found() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        publish(vec![]);
        assert_eq!(config_folder_for("nope"), Err("CONFIG_NOT_FOUND"));
        assert_eq!(config_folder_for(""), Err("CONFIG_NOT_FOUND"));
    }

    #[test]
    fn entry_whose_folder_is_gone_reports_a_missing_folder() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        let gone = user_data_dir().join(unique("gone-folder")).join("a.toml");
        assert!(!gone.parent().unwrap().exists());
        publish(vec![entry("cf-gone", &gone)]);
        assert_eq!(config_folder_for("cf-gone"), Err("CONFIG_FOLDER_MISSING"));
    }

    #[test]
    fn entry_outside_the_data_root_is_refused_as_not_found() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        let outside = std::env::temp_dir().join(unique("tt-config-folder-outside"));
        std::fs::create_dir_all(&outside).unwrap();
        let file = outside.join("x.toml");
        std::fs::write(&file, "x").unwrap();
        publish(vec![entry("cf-outside", &file)]);

        assert_eq!(config_folder_for("cf-outside"), Err("CONFIG_NOT_FOUND"));
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn parent_segments_cannot_leave_the_data_root() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        let root = user_data_dir();
        let inside = root.join(unique("cf-dotdot"));
        std::fs::create_dir_all(&inside).unwrap();
        let outside = std::env::temp_dir().join(unique("tt-config-folder-dotdot"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x.toml"), "x").unwrap();

        // An existing target reached through `..`, and a missing one that only looks inside.
        let escaping = inside
            .join("..")
            .join("..")
            .join(outside.file_name().unwrap())
            .join("x.toml");
        let lexically_inside = inside.join("..").join("not-there").join("x.toml");
        publish(vec![
            entry("cf-escape", &escaping),
            entry("cf-lexical", &lexically_inside),
        ]);

        assert_eq!(config_folder_for("cf-escape"), Err("CONFIG_NOT_FOUND"));
        assert_eq!(config_folder_for("cf-lexical"), Err("CONFIG_NOT_FOUND"));
        let _ = std::fs::remove_dir_all(&inside);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn explorer_path_drops_only_the_verbatim_drive_prefix() {
        assert_eq!(
            explorer_path(Path::new(r"\\?\C:\Users\Иван Петров\a")),
            r"C:\Users\Иван Петров\a"
        );
        assert_eq!(explorer_path(Path::new(r"C:\plain")), r"C:\plain");
        assert_eq!(
            explorer_path(Path::new(r"\\?\UNC\srv\share")),
            r"\\?\UNC\srv\share"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_explorer_start_is_not_reported_as_a_missing_folder() {
        // IN-05: the folder exists; only the launch failed, so the code says that.
        let folder = std::env::temp_dir();
        let missing_exe = folder.join("no-such-dir-35").join("explorer.exe");
        assert_eq!(
            launch_explorer(&missing_exe, &folder),
            Err(CONFIG_FOLDER_OPEN_FAILED)
        );
    }

    #[test]
    fn explorer_is_started_by_full_path_under_the_windows_folder() {
        // IN-04: the app runs elevated, so a bare `explorer` must never be resolved through PATH.
        // When the OS cannot name the Windows folder the fallback is C:\Windows.
        let exe = explorer_exe_in(None);
        assert_eq!(exe, PathBuf::from(r"C:\Windows").join("explorer.exe"));
        assert!(exe.is_absolute());
        let live = explorer_exe();
        assert!(live.is_absolute());
        assert_eq!(live.file_name().unwrap(), "explorer.exe");
        assert!(
            live.is_file(),
            "the OS-reported Windows folder holds explorer.exe"
        );
        let custom = explorer_exe_in(Some(PathBuf::from(r"D:\Win")));
        assert_eq!(custom.file_name().unwrap(), "explorer.exe");
        assert_eq!(custom.parent().unwrap(), Path::new(r"D:\Win"));
        // An empty value is treated like an unknown one.
        assert_eq!(explorer_exe_in(Some(PathBuf::new())), exe);
    }

    #[test]
    fn explorer_path_never_comes_from_the_environment() {
        // WR-03 (phase 35 review): an elevated process inherits the user's environment, so a
        // `SystemRoot` set under HKCU\Environment would move a path built from it into a folder
        // the user controls. The Windows folder must come from the OS (FOLDERID_Windows).
        let src = include_str!("config_folder.rs");
        let production = src.split("#[cfg(test)]").next().unwrap();
        for needle in [
            "var_os(\"SystemRoot\")",
            "var(\"SystemRoot\")",
            "var_os(\"windir\")",
            "var(\"windir\")",
        ] {
            assert!(
                !production.contains(needle),
                "production code reads {needle}"
            );
        }
        assert!(production.contains("FOLDERID_Windows"));
    }

    /// SEC-01 / D-02: the webview may ask the shell plugin to open https links only. The
    /// plugin wraps this string in `^...$` (tauri-plugin-shell `open_scope`), compiles it with
    /// `regex::Regex` at startup and panics on a bad one, so the test builds the same wrapped
    /// regex from the exact value in the shipped config with the same crate.
    #[test]
    fn shell_open_scope_allows_only_https() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        let pattern = conf["plugins"]["shell"]["open"].as_str().unwrap();
        let wrapped = format!("^{pattern}$");
        let re = regex::Regex::new(&wrapped).expect("the shell scope must compile");

        for ok in ["https://github.com/x", "HTTPS://example.org/a"] {
            assert!(re.is_match(ok), "should be allowed: {ok}");
        }
        for bad in [
            "http://a.b",
            "file:///C:/x",
            r"C:\Windows",
            "C:/Windows",
            "javascript:alert(1)",
            " https://a.b",
            "https://a.b ",
            "https://a.b\n",
            "https://a\nC:\\x",
        ] {
            assert!(!re.is_match(bad), "should be refused: {bad:?}");
        }
    }

    #[test]
    fn error_codes_never_carry_a_path() {
        let _serial = DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = ManifestRestore::capture();
        let gone = user_data_dir().join(unique("secret-folder")).join("a.toml");
        publish(vec![entry("cf-leak", &gone)]);
        let err = config_folder_for("cf-leak").unwrap_err();
        assert!(!err.contains("secret-folder"));
        assert!(!err.contains(std::path::MAIN_SEPARATOR));
        assert!(err == CONFIG_NOT_FOUND || err == CONFIG_FOLDER_MISSING);
    }
}
