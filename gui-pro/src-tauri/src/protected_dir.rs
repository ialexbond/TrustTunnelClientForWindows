#![cfg(windows)]
//! The one folder tree only SYSTEM and Administrators can write (phase 38, D-10, SEC-05).
//!
//! Everything the app must keep out of reach of the signed-in standard user lives under it:
//! the update run folders (`updates`), the runtime configuration copies (`runtime`), export
//! staging (`staging`), the per-account secret store with the pinned SSH server keys (`secrets`),
//! the per-account restore record of the shared hotspot (`hotspot`) and the per-account snapshot
//! of the system DNS (`dns`). The app runs elevated
//! (`requireAdministrator`) while the user's own processes do not, so a folder only the
//! elevated side can write is the boundary that stops a same-account process from swapping a
//! file between the moment it is checked and the moment an elevated process uses it.
//!
//! The rules this module exists to keep, each one a measured fact from the phase research:
//!
//! * **The owner decides (Pitfall 1).** An owner holds implicit `READ_CONTROL` and `WRITE_DAC`,
//!   so a folder a standard user created is never trusted, whatever its DACL says: the owner
//!   re-grants itself access in one call. A passing owner check also proves an elevated
//!   creator, because a medium-integrity token cannot assign Administrators as owner.
//! * **`%ProgramData%` is not private (Pitfall 2).** Any local account can create a sub-folder
//!   or a junction there before the app runs, so an existing folder is untrusted input: it is
//!   opened by handle and its owner, DACL and reparse state are checked before first use.
//! * **The root is never read from the environment (Pitfall 8).** A non-elevated parent
//!   controls the environment of the elevated child, so the production root comes from
//!   `SHGetKnownFolderPath(FOLDERID_ProgramData)`, and only when that answer is the
//!   `ProgramData` folder of the drive `FOLDERID_Windows` names: the ProgramData answer is
//!   expanded from `%SystemDrive%` in the caller's environment, the Windows one is not (see
//!   `trusted_program_data`).
//! * **Folders are created with their descriptor, never created and then restricted (E-15).**
//!   `CreateDirectoryW` takes the security descriptor, so there is no window with an inherited
//!   ACL. `create_dir_all` and the manifest writer are never used on these paths: either would
//!   silently create an unprotected folder when one is missing.
//! * **No path, SID or OS error text leaves this module (D-29).** Errors are the stable codes
//!   `PROTECTED_DIR_UNSAFE|<class>`; a log line may name an area and a class, nothing more.
//!
//! Tests run with a medium token, which cannot create an Administrators-owned folder
//! (Pitfall 11). The `cfg(test)` build therefore uses a sandbox root and a policy that also
//! trusts the current account; the production policy is exercised through the pure functions
//! (`production_sddl`, `evaluate`) and the owner's elevated live test.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_NOT_ALL_ASSIGNED, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HANDLE, HLOCAL, LUID,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, GetAce, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, LookupPrivilegeValueW, RevertToSelf, SecurityImpersonation,
    TokenImpersonation, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION,
    INHERIT_ONLY_ACE, LUID_AND_ATTRIBUTES, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SE_BACKUP_NAME, SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, SetThreadToken};

use crate::logging::log_app;

/// The security descriptor every protected folder is created with: owner and group
/// Administrators, DACL protected (no inheritance from the parent), full control for SYSTEM and
/// Administrators only, flowing to children (`OICI`). `BA` and `SY` are SDDL aliases, so the
/// string holds no localised account name.
pub(crate) const PRODUCTION_SDDL: &str = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

const SID_SYSTEM: &str = "S-1-5-18";
const SID_ADMINISTRATORS: &str = "S-1-5-32-544";

/// Owners whose folder may have its DACL reset in place instead of being rebuilt (see
/// `repair_action`). A fixed set, deliberately NOT the active policy's owner list, so the
/// `cfg(test)` policy that also trusts the current account can never widen it.
const IN_PLACE_REPAIR_OWNERS: [&str; 2] = [SID_SYSTEM, SID_ADMINISTRATORS];

/// The plain ACCESS_ALLOWED_ACE type, the only allow layout this module reads a SID from.
const ACE_TYPE_ACCESS_ALLOWED: u32 = 0;
/// Deny ACE types (plain, object, callback, callback object). Ignoring a deny can only make
/// the check stricter, and reasoning about deny-before-allow order here would be a second,
/// subtler place to get the security answer wrong.
const DENY_ACE_TYPES: [u32; 4] = [1, 6, 10, 12];

/// Serialises every create, validate and repair so two threads never interleave a delete and a
/// recreate of the same folder.
static REPAIR_LOCK: Mutex<()> = Mutex::new(());

/// Who may own a protected folder, who may hold an ACE on it, and the descriptor new folders
/// are created with.
pub(crate) struct TrustPolicy {
    owners: Vec<String>,
    ace_sids: Vec<String>,
    sddl: String,
}

/// One DACL entry reduced to plain data so the trust decision is a pure function.
#[derive(Clone, Debug)]
pub(crate) struct AceEntry {
    pub(crate) sid: String,
    pub(crate) ace_type: u32,
    pub(crate) flags: u32,
    #[allow(dead_code)] // kept for tests and diagnostics: the trust decision ignores the mask
    pub(crate) mask: u32,
}

/// Why a folder was not trusted, and who owned it (empty when that could not be read).
#[derive(Debug)]
struct Failed {
    class: &'static str,
    owner: String,
    /// The folder could not be opened or its attributes or security could not be read, so
    /// nothing is known about it. Such a folder is never deleted on that basis (see `repair`).
    unreadable: bool,
}

fn failed(class: &'static str) -> Failed {
    Failed {
        class,
        owner: String::new(),
        unreadable: false,
    }
}

/// Untrusted because it could not be read: class `acl`, owner unknown.
fn unreadable() -> Failed {
    Failed {
        unreadable: true,
        ..failed("acl")
    }
}

/// The stable error code for a failure class.
fn unsafe_code(class: &str) -> String {
    format!("PROTECTED_DIR_UNSAFE|{class}")
}

fn production_sddl() -> &'static str {
    PRODUCTION_SDDL
}

fn production_policy() -> TrustPolicy {
    TrustPolicy {
        owners: vec![SID_SYSTEM.to_string(), SID_ADMINISTRATORS.to_string()],
        ace_sids: vec![SID_SYSTEM.to_string(), SID_ADMINISTRATORS.to_string()],
        sddl: production_sddl().to_string(),
    }
}

#[cfg(not(test))]
fn active_policy() -> Result<TrustPolicy, &'static str> {
    Ok(production_policy())
}

/// Test policy: the production sets plus the current account, because a medium token cannot
/// make Administrators the owner of a folder it creates.
#[cfg(test)]
fn active_policy() -> Result<TrustPolicy, &'static str> {
    let sid = crate::task_scheduler::current_user_id()
        .map_err(|_| "root")?
        .sid;
    let mut policy = production_policy();
    policy.owners.push(sid.clone());
    policy.ace_sids.push(sid.clone());
    policy.sddl = format!("O:{sid}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})");
    Ok(policy)
}

/// The decision, as a pure function of what was read off the folder handle.
///
/// `Err` carries the failure class: `owner` (not a trusted owner) or `acl` (no DACL, DACL not
/// protected, or an ALLOW ACE for a SID outside the trusted set).
fn evaluate(
    owner_sid: &str,
    dacl_present: bool,
    dacl_protected: bool,
    entries: &[AceEntry],
    policy: &TrustPolicy,
) -> Result<(), &'static str> {
    if !policy.owners.iter().any(|o| o == owner_sid) {
        return Err("owner");
    }
    // A NULL DACL grants everyone full access and reads as an empty ACE list, the one input
    // that would sail through the loop below untouched.
    if !dacl_present || !dacl_protected {
        return Err("acl");
    }
    for entry in entries {
        if DENY_ACE_TYPES.contains(&entry.ace_type) {
            continue;
        }
        // INHERIT_ONLY entries do not apply to this folder, they are a template for children.
        if entry.flags & INHERIT_ONLY_ACE.0 != 0 {
            continue;
        }
        // Every other ACE type is treated as an allow. Only the plain allow type has a layout
        // this module reads a SID from; any other type carries an empty SID and fails below.
        let trusted = entry.ace_type == ACE_TYPE_ACCESS_ALLOWED
            && policy.ace_sids.iter().any(|s| s == &entry.sid);
        if !trusted {
            return Err("acl");
        }
    }
    Ok(())
}

fn to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Render a SID as `S-1-...`, or `None` when the platform refuses.
///
/// # Safety
/// `sid` must point at a valid security identifier that outlives this call.
unsafe fn sid_text(sid: PSID) -> Option<String> {
    let mut raw = PWSTR::null();
    // SAFETY: the caller guarantees `sid`; the platform allocates `raw` with LocalAlloc and
    // the single free below releases it on the only path that reaches it.
    unsafe {
        ConvertSidToStringSidW(sid, &mut raw).ok()?;
        if raw.is_null() {
            return None;
        }
        let text = raw.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(raw.0 as *mut core::ffi::c_void)));
        text
    }
}

/// The production root: `<ProgramData>\<product folder>`, from the known-folder API and never
/// from an environment variable (Pitfall 8).
#[cfg(not(test))]
fn root() -> Result<PathBuf, &'static str> {
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramData, FOLDERID_Windows};

    let reported = known_folder(&FOLDERID_ProgramData).ok_or("root")?;
    let windows_dir = known_folder(&FOLDERID_Windows).ok_or("root")?;
    trusted_program_data(&reported, &windows_dir)
        .map(|base| base.join(crate::ssh::PRODUCT_DATA_FOLDER))
        .ok_or("root")
}

/// `<drive>:\ProgramData` when the known-folder answer for ProgramData is exactly the
/// `ProgramData` folder of the drive Windows is installed on, else `None`.
///
/// `FOLDERID_ProgramData` is stored as `%SystemDrive%\ProgramData` and expanded from the CALLING
/// process's environment: a child started with `SystemDrive` pointing at a user folder gets
/// `<that folder>\ProgramData` back, so whoever starts the app could pick the root, plant a
/// parent they control above it, or steer a repair at another folder. `FOLDERID_Windows` does
/// not read the environment (a child with `SystemDrive`, `SystemRoot` or `windir` overridden
/// still gets the real folder), so its drive is the trusted one. The returned path is built
/// from that drive, never copied from the ProgramData answer. A ProgramData moved elsewhere
/// (not supported by Windows) fails closed with `root`.
fn trusted_program_data(reported: &Path, windows_dir: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};

    if !windows_dir.is_absolute() {
        return None;
    }
    let drive = match windows_dir.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) => char::from(letter).to_ascii_uppercase(),
            _ => return None,
        },
        _ => return None,
    };
    let expected = format!("{drive}:\\ProgramData");
    let reported = reported.to_str()?.trim_end_matches('\\');
    reported
        .eq_ignore_ascii_case(&expected)
        .then(|| PathBuf::from(expected))
}

/// Test root: a per-process sandbox, so a test binary never touches real data.
#[cfg(test)]
fn root() -> Result<PathBuf, &'static str> {
    Ok(std::env::temp_dir().join(format!("tt-test-protected-{}", std::process::id())))
}

/// A known folder as the OS reports it. Same shape as the `FOLDERID_Windows` lookup in
/// `commands::config_folder`.
#[cfg(not(test))]
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: valid GUID and out pointers; a null token means the current user. The shell
    // allocates `raw`, which must be freed with CoTaskMemFree even when the call fails.
    let hr =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut raw) };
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

/// Create one folder level with the policy descriptor applied at creation.
///
/// `Ok(true)`: created here. `Ok(false)`: it already existed, which is NOT success, only a
/// signal that the caller must validate what is there.
fn create_protected(path: &Path, policy: &TrustPolicy) -> Result<bool, &'static str> {
    let wide_path = to_wide(path);
    let wide_sddl = to_wide_str(&policy.sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the calls. The descriptor is
    // allocated by the platform and is freed exactly once below, after the call that reads it,
    // on every path (the result is bound before the free).
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide_sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
        .map_err(|_| "create")?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let created = CreateDirectoryW(PCWSTR(wide_path.as_ptr()), Some(&attributes));
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        match created {
            Ok(()) => Ok(true),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(false),
            Err(_) => Err("create"),
        }
    }
}

/// What was read off an opened folder handle.
struct Snapshot {
    is_dir: bool,
    reparse: bool,
    owner: String,
    dacl_present: bool,
    dacl_protected: bool,
    entries: Vec<AceEntry>,
}

/// Read the folder's facts through ONE handle opened without following reparse points, so the
/// object that was checked is the object that was read.
fn snapshot(path: &Path) -> Result<Snapshot, Failed> {
    let wide = to_wide(path);
    // SAFETY: `wide` is NUL-terminated UTF-16 that outlives the call. The handle is closed
    // below on every path, the read result being bound before the close.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|e| {
        let code = e.code();
        if code == ERROR_FILE_NOT_FOUND.to_hresult() || code == ERROR_PATH_NOT_FOUND.to_hresult() {
            failed("missing")
        } else {
            // Not readable by us: untrusted, and the owner is unknown.
            unreadable()
        }
    })?;
    // SAFETY: `handle` is a live handle opened above.
    let result = unsafe { read_handle(handle) };
    // SAFETY: closing the handle opened above, once.
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

/// # Safety
/// `handle` must be a live handle opened with `READ_CONTROL | FILE_READ_ATTRIBUTES`.
unsafe fn read_handle(handle: windows::Win32::Foundation::HANDLE) -> Result<Snapshot, Failed> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is live (caller) and `info` is a valid out buffer.
    unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|_| unreadable())?;
    let reparse = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let is_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    if reparse || !is_dir {
        return Ok(Snapshot {
            is_dir,
            reparse,
            owner: String::new(),
            dacl_present: false,
            dacl_protected: false,
            entries: Vec::new(),
        });
    }

    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: out pointers are valid locals. On success the descriptor (which owns the owner
    // SID and the DACL) is platform-allocated and freed exactly once at the end of this block,
    // after everything has been copied into owned values.
    unsafe {
        let rc = GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        );
        if rc != ERROR_SUCCESS {
            return Err(unreadable());
        }

        let answer = {
            let owner_text = if owner.0.is_null() {
                String::new()
            } else {
                sid_text(owner).unwrap_or_default()
            };
            let mut control = 0u16;
            let mut revision = 0u32;
            let protected = GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)
                .is_ok()
                && control & SE_DACL_PROTECTED.0 != 0;
            let mut entries = Vec::new();
            let present = !dacl.is_null();
            if present {
                for index in 0..u32::from((*dacl).AceCount) {
                    let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                    if GetAce(dacl, index, &mut ace).is_err() || ace.is_null() {
                        // An ACE that cannot be read is untrusted (empty SID, plain allow).
                        entries.push(AceEntry {
                            sid: String::new(),
                            ace_type: ACE_TYPE_ACCESS_ALLOWED,
                            flags: 0,
                            mask: 0,
                        });
                        continue;
                    }
                    let header = &*(ace as *const ACE_HEADER);
                    let ace_type = u32::from(header.AceType);
                    let flags = u32::from(header.AceFlags);
                    // The plain allow and deny layouts are identical: header, mask, SID.
                    let (sid, mask) = if ace_type == 0 || ace_type == 1 {
                        let typed = ace as *mut ACCESS_ALLOWED_ACE;
                        let sid_ptr = PSID(&mut (*typed).SidStart as *mut u32 as *mut _);
                        (sid_text(sid_ptr).unwrap_or_default(), (*typed).Mask)
                    } else {
                        (String::new(), 0)
                    };
                    entries.push(AceEntry {
                        sid,
                        ace_type,
                        flags,
                        mask,
                    });
                }
            }
            Snapshot {
                is_dir,
                reparse,
                owner: owner_text,
                dacl_present: present,
                dacl_protected: protected,
                entries,
            }
        };
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        Ok(answer)
    }
}

/// Open `path` by handle and decide whether it can be trusted.
fn validate(path: &Path, policy: &TrustPolicy) -> Result<(), Failed> {
    let snap = snapshot(path)?;
    if snap.reparse {
        return Err(failed("reparse"));
    }
    if !snap.is_dir {
        return Err(failed("create"));
    }
    evaluate(
        &snap.owner,
        snap.dacl_present,
        snap.dacl_protected,
        &snap.entries,
        policy,
    )
    .map_err(|class| Failed {
        class,
        owner: snap.owner.clone(),
        unreadable: false,
    })
}

/// The protected sub-folders.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Area {
    /// Update run folders (`tt_update_<uuid>`).
    Updates,
    /// Runtime configuration copies handed to the core.
    Runtime,
    /// Export staging.
    Staging,
    /// The per-account secret store, and the pinned SSH server keys.
    Secrets,
    /// The per-account restore record of the shared hotspot (phase 41, D-21).
    Hotspot,
    /// The per-account snapshot of the system DNS from before the VPN (phase 43.1, D-11).
    Dns,
    /// Test-only folder for the tests that plant a junction or a file where a protected folder
    /// belongs and wipe it. They must not do that to a folder other tests use at the same time
    /// (the staging folder is used by the export, copy and sweep tests since 38-11).
    #[cfg(test)]
    Probe,
}

impl Area {
    fn folder(self) -> &'static str {
        match self {
            Area::Updates => "updates",
            Area::Runtime => "runtime",
            Area::Staging => "staging",
            Area::Secrets => "secrets",
            Area::Hotspot => "hotspot",
            Area::Dns => "dns",
            #[cfg(test)]
            Area::Probe => "probe",
        }
    }

    /// Areas that hold a folder of their own for each account.
    fn per_account(self) -> bool {
        matches!(self, Area::Secrets | Area::Hotspot | Area::Dns)
    }
}

#[cfg(test)]
thread_local! {
    static FORCED: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Test seam: make `ensure` fail with `PROTECTED_DIR_UNSAFE|<class>` on this thread.
#[cfg(test)]
pub(crate) fn force_failure_for_test(class: Option<&'static str>) {
    FORCED.with(|f| f.set(class));
}

/// Serialises tests that assert on the exact content of the updates folder (a sweep from one
/// test would delete the run folder another is looking at).
#[cfg(test)]
pub(crate) static UPDATES_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Serialises the tests that plant something at the runtime area path, and every test that writes a
/// copy there (a repair test replaces the folder, which would delete the copy under that test).
#[cfg(test)]
pub(crate) static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

/// The same for the folder of the hotspot's restore record.
#[cfg(test)]
pub(crate) static HOTSPOT_TEST_LOCK: Mutex<()> = Mutex::new(());

/// How a folder that failed validation is put right.
#[derive(Debug, PartialEq)]
enum RepairAction {
    /// Keep the folder, replace its DACL with the protected descriptor's DACL.
    ResetDaclInPlace,
    /// Remove the folder (without following links) and create it again.
    Recreate,
}

/// The one repair rule (research Pattern 1 "Repair", Pitfall 1).
///
/// Delete and recreate is the default, for two reasons. An owner keeps implicit `READ_CONTROL`
/// and `WRITE_DAC`, so a folder owned by anyone but SYSTEM or Administrators can have its DACL
/// changed back by that owner at any time: resetting it in place would only look repaired. And
/// NT access checks happen at open time, so a handle a standard user opened before a DACL
/// change keeps its access afterwards; only a new folder drops such handles.
///
/// A folder already owned by SYSTEM or Administrators could only have been created by an
/// elevated process, so resetting just its DACL is safe. The owner set is the fixed
/// [`IN_PLACE_REPAIR_OWNERS`], never the active policy's owner list: the `cfg(test)` policy also
/// trusts the current account, and that must not widen the in-place rule.
fn repair_action(owner_sid: &str, class: &str) -> RepairAction {
    if class == "acl" && IN_PLACE_REPAIR_OWNERS.contains(&owner_sid) {
        RepairAction::ResetDaclInPlace
    } else {
        RepairAction::Recreate
    }
}

/// Replace the DACL of an existing, trusted-owner folder with the policy descriptor's DACL
/// (protected, so nothing is inherited).
fn reset_dacl_in_place(path: &Path, policy: &TrustPolicy) -> Result<(), &'static str> {
    let wide_path = to_wide(path);
    let wide_sddl = to_wide_str(&policy.sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the calls. The descriptor is
    // platform-allocated and freed once, after the DACL it owns was applied; the handle is
    // closed once. The result is bound before either release, so no path skips them.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide_sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
        .map_err(|_| "repair")?;
        let outcome = (|| {
            let mut present = BOOL::default();
            let mut defaulted = BOOL::default();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
                .map_err(|_| "repair")?;
            if !present.as_bool() || dacl.is_null() {
                return Err("repair");
            }
            let handle = CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                READ_CONTROL.0 | WRITE_DAC.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|_| "repair")?;
            let rc = SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            );
            let _ = CloseHandle(handle);
            if rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err("repair")
            }
        })();
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        outcome
    }
}

/// Remove whatever sits at `path` without following a link out of the tree (research
/// assumption A4): a reparse point (junction or symlink) is removed as the link itself, a real
/// folder with its content, a file as a file. A path that is already gone counts as removed.
fn remove_without_following(path: &Path) -> Result<(), &'static str> {
    use std::os::windows::fs::MetadataExt;

    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("repair"),
    };
    let result = if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))
    } else if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    result.map_err(|_| "repair")
}

/// Last resort when the entry at `path` cannot be deleted, typically a folder another account
/// created with a DACL that shuts Administrators out (D-10): an Administrators token can
/// neither list nor delete it, so a delete-and-recreate alone would fail on every run. Move it
/// out of the way under a fresh `<name>.tt_stale_<uuid>` name in the same parent instead. That
/// needs only delete-child and add-subfolder rights on the parent, which Administrators hold on
/// `ProgramData` and on the protected root, and it moves the object itself, so a handle its
/// creator kept open now refers to the set-aside entry, never to the folder created next. The
/// set-aside entry is deleted when that is possible and left in place otherwise; nothing ever
/// reads or trusts it. The uninstaller erase removes a left `secrets\<SID>` copy of its own
/// account (see [`is_set_aside_name`]).
fn set_aside(path: &Path) -> Result<(), &'static str> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or("repair")?;
    let aside = path.with_file_name(format!(
        "{name}{SET_ASIDE_MARK}{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::rename(path, &aside).map_err(|_| "repair")?;
    let _ = remove_without_following(&aside);
    Ok(())
}

/// What [`set_aside`] puts between the original name and the fresh id.
const SET_ASIDE_MARK: &str = ".tt_stale_";

/// Whether `name` is a name [`set_aside`] gives an entry first called `original`: `original`,
/// the mark, then exactly the 32 lower-case hex digits of `Uuid::simple`. Whitelist first
/// (SAFETY-01): a name that only starts like one, such as another SID with more digits or a
/// longer suffix, does not match.
pub(crate) fn is_set_aside_name(name: &str, original: &str) -> bool {
    name.strip_prefix(original)
        .and_then(|rest| rest.strip_prefix(SET_ASIDE_MARK))
        .is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Clears the impersonation of the current thread when dropped, so `with_backup_privilege`
/// returns the thread to the process token on every path, a panic included.
struct RevertOnDrop;

impl Drop for RevertOnDrop {
    fn drop(&mut self) {
        // SAFETY: plain calls on the current thread. SetThreadToken with no token is the
        // documented second way to stop impersonating, used only if RevertToSelf fails.
        unsafe {
            if RevertToSelf().is_err() {
                let _ = SetThreadToken(None, None);
            }
        }
    }
}

/// Run `work` on this thread with `SeBackupPrivilege` enabled, so a folder whose DACL shuts
/// Administrators out can still be READ (attributes, owner, DACL) through the
/// `FILE_FLAG_BACKUP_SEMANTICS` handle `snapshot` opens.
///
/// The privilege is enabled on a copy of the process token that only this thread impersonates,
/// never on the process token, so no other thread of the app reads past a DACL, and the thread
/// is back on the process token before this returns. Backup only grants reading; nothing run
/// here can write past a DACL. `Err(())` when the token does not hold the privilege (any
/// non-elevated process, the test runner included); `work` has not run then.
fn with_backup_privilege<T>(work: impl FnOnce() -> T) -> Result<T, ()> {
    let mut process_token = HANDLE::default();
    // SAFETY: the pseudo handle of the current process and a valid out pointer.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut process_token,
        )
    }
    .map_err(|_| ())?;
    let mut thread_token = HANDLE::default();
    // SAFETY: `process_token` was opened above with TOKEN_DUPLICATE; it is closed once, right
    // after the copy is made, on both outcomes.
    let copied = unsafe {
        let copied = DuplicateTokenEx(
            process_token,
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY | TOKEN_IMPERSONATE,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut thread_token,
        );
        let _ = CloseHandle(process_token);
        copied
    };
    copied.map_err(|_| ())?;
    let outcome = enable_backup_privilege(thread_token).and_then(|()| {
        // SAFETY: `thread_token` is a live impersonation token with TOKEN_IMPERSONATE.
        unsafe { SetThreadToken(None, Some(thread_token)) }.map_err(|_| ())?;
        let _revert = RevertOnDrop;
        Ok(work())
    });
    // SAFETY: closing the copy made above, once; the thread no longer impersonates it.
    unsafe {
        let _ = CloseHandle(thread_token);
    }
    outcome
}

/// Enable `SeBackupPrivilege` on `token`; `Err(())` when the token does not hold it.
fn enable_backup_privilege(token: HANDLE) -> Result<(), ()> {
    let mut luid = LUID::default();
    // SAFETY: a static NUL-terminated name and a valid out pointer.
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), SE_BACKUP_NAME, &mut luid) }.map_err(|_| ())?;
    let state = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token` is live with TOKEN_ADJUST_PRIVILEGES and `state` outlives the call. The
    // call succeeds even when the token lacks the privilege; only the last error tells.
    unsafe {
        AdjustTokenPrivileges(token, false, Some(&state), 0, None, None).map_err(|_| ())?;
        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            return Err(());
        }
    }
    Ok(())
}

/// What to make of a folder that could not be read: read it again with backup rights.
///
/// Every protected folder grants Administrators full control, so a folder the elevated app
/// cannot read was not left that way by this module. It may still hold the secret store, so
/// it is never deleted without having been seen: `Ok(Some(_))` is the verdict of a successful
/// second read, `Ok(None)` means that read found nothing wrong (the first failure was
/// transient), and `Err` means it still could not be read, or the privilege is not available,
/// and the caller fails closed leaving the folder as it is.
fn reread_with_backup(path: &Path, policy: &TrustPolicy) -> Result<Option<Failed>, &'static str> {
    match with_backup_privilege(|| validate(path, policy)) {
        Ok(Ok(())) => Ok(None),
        Ok(Err(seen)) if !seen.unreadable => Ok(Some(seen)),
        _ => {
            log_app(
                "warn",
                "[protected] a folder could not be read and was left untouched (acl)",
            );
            Err("acl")
        }
    }
}

/// One fixed log line per repair outcome. The text is a literal on purpose (D-29): a path, a
/// SID or an OS error never reaches the log, and neither does a variable.
fn log_repair(action: &RepairAction, class: &str) {
    let line = match (action, class) {
        (RepairAction::ResetDaclInPlace, _) => {
            "[protected] a folder's permissions were reset in place (acl)"
        }
        (RepairAction::Recreate, "reparse") => "[protected] a folder was rebuilt (reparse)",
        (RepairAction::Recreate, "owner") => "[protected] a folder was rebuilt (owner)",
        (RepairAction::Recreate, "acl") => "[protected] a folder was rebuilt (acl)",
        (RepairAction::Recreate, _) => "[protected] a folder was rebuilt",
    };
    log_app("warn", line);
}

/// Put a folder that failed validation right, then require that it passes. Runs under
/// `REPAIR_LOCK` (taken by `ensure`). Only paths under the root this module resolved are ever
/// repaired (Pitfall 8). A folder that could not be read is read again with backup rights
/// before anything is decided, and left as it is when that fails too (`reread_with_backup`);
/// a folder that must be rebuilt but cannot be deleted is moved aside (`set_aside`).
fn repair(
    path: &Path,
    root: &Path,
    policy: &TrustPolicy,
    cause: Failed,
) -> Result<(), &'static str> {
    if !path.starts_with(root) {
        return Err("repair");
    }
    let cause = if cause.unreadable {
        match reread_with_backup(path, policy)? {
            Some(seen) => seen,
            // Readable and sound with backup rights: trust it only once a plain read agrees.
            None => return validate(path, policy).map_err(|_| "acl"),
        }
    } else {
        cause
    };
    let action = repair_action(&cause.owner, cause.class);
    match action {
        RepairAction::ResetDaclInPlace => reset_dacl_in_place(path, policy)?,
        RepairAction::Recreate => {
            if remove_without_following(path).is_err() {
                set_aside(path)?;
            }
            create_protected(path, policy).map_err(|_| "repair")?;
        }
    }
    validate(path, policy).map_err(|_| "repair")?;
    log_repair(&action, cause.class);
    Ok(())
}

/// `^S-1(-\d+)+$`: the only shape a SID may have before it becomes a path segment (SAFETY-01,
/// whitelist first).
fn is_valid_sid_segment(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    rest.split('-')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The SID of the process token, as a validated path segment. Asked once: the account of a process
/// does not change, and the question also looks the account's name up, which can take long in a
/// domain.
fn account_sid_segment() -> Result<String, &'static str> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid.clone());
    }
    let sid = crate::task_scheduler::current_user_id()
        .map_err(|_| "root")?
        .sid;
    if is_valid_sid_segment(&sid) {
        Ok(SID.get_or_init(|| sid).clone())
    } else {
        Err("root")
    }
}

/// `[A-Za-z0-9_.-]{1,96}`, and not made of dots only (`.` and `..` would walk the tree).
fn is_valid_file_name(name: &str) -> bool {
    (1..=96).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !name.bytes().all(|b| b == b'.')
}

pub(crate) fn runtime_dir() -> Result<PathBuf, String> {
    ensure(Area::Runtime)
}

pub(crate) fn staging_dir() -> Result<PathBuf, String> {
    ensure(Area::Staging)
}

/// `<root>\secrets\<SID of the process token>`: the per-account secret folder, created and
/// validated. Under over-the-shoulder elevation the token is the supplying administrator's,
/// consistent with the data root and with DPAPI's account.
pub(crate) fn secrets_dir() -> Result<PathBuf, String> {
    ensure(Area::Secrets)
}

/// The same per-account path, resolved WITHOUT creating, validating or repairing anything: the
/// uninstaller erase must not create a folder it is about to delete. The erase checks the levels
/// above it with [`check_existing`] before it deletes anything.
pub(crate) fn secrets_dir_path() -> Result<PathBuf, String> {
    account_dir_path(Area::Secrets)
}

/// `<root>\<area>\<SID of the process token>` as a path only.
fn account_dir_path(area: Area) -> Result<PathBuf, String> {
    let root = root().map_err(unsafe_code)?;
    let sid = account_sid_segment().map_err(unsafe_code)?;
    Ok(root.join(area.folder()).join(sid))
}

/// `<root>\hotspot\<SID of the process token>`: this account's folder for the restore record of
/// the shared hotspot, created and validated.
pub(crate) fn hotspot_dir() -> Result<PathBuf, String> {
    ensure(Area::Hotspot)
}

/// The same per-account path, resolved WITHOUT creating, validating or repairing anything: every
/// start of the app and every uninstall asks whether a record is there. A caller that then opens or
/// deletes something checks each level with [`check_existing`] first.
pub(crate) fn hotspot_dir_path() -> Result<PathBuf, String> {
    account_dir_path(Area::Hotspot)
}

/// `<root>\dns\<SID of the process token>`: this account's folder for the snapshot of the system
/// DNS, created and validated.
pub(crate) fn dns_dir() -> Result<PathBuf, String> {
    ensure(Area::Dns)
}

/// The same per-account path, creating nothing: whether the folder is there says whether this
/// build has looked for the snapshot of an earlier one (`dns_guard::snapshot_dir`).
pub(crate) fn dns_dir_path() -> Result<PathBuf, String> {
    account_dir_path(Area::Dns)
}

/// Whether the existing folder `path` passes the handle check (trusted owner, protected DACL, no
/// reparse point), creating, repairing and deleting nothing. `Ok(false)` when it does not exist;
/// `Err(PROTECTED_DIR_UNSAFE|<class>)` when it exists and is not trusted.
///
/// For a caller that must not create or repair (the uninstaller erase, the reader of the hotspot's
/// restore record) but still must not walk through a level another account could have planted
/// (Pitfall 2).
pub(crate) fn check_existing(path: &Path) -> Result<bool, String> {
    let policy = active_policy().map_err(unsafe_code)?;
    match validate(path, &policy) {
        Ok(()) => Ok(true),
        Err(cause) if cause.class == "missing" => Ok(false),
        Err(cause) => Err(unsafe_code(cause.class)),
    }
}

/// Test seam: one folder level created with the active (test) policy's descriptor, as `ensure`
/// creates it, for fixtures that build a protected tree outside the shared sandbox root.
#[cfg(test)]
pub(crate) fn create_protected_for_test(path: &Path) {
    let policy = active_policy().expect("test policy");
    assert_eq!(
        create_protected(path, &policy),
        Ok(true),
        "a new protected level"
    );
}

/// Create the single folder `name` inside the validated protected folder `parent`, with the
/// protected descriptor. Never creates more than one level and never reuses an existing name.
pub(crate) fn create_child_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    if !is_valid_file_name(name) {
        return Err(unsafe_code("name"));
    }
    let policy = active_policy().map_err(unsafe_code)?;
    validate(parent, &policy).map_err(|f| unsafe_code(f.class))?;
    let child = parent.join(name);
    match create_protected(&child, &policy) {
        Ok(true) => Ok(child),
        Ok(false) | Err(_) => Err(unsafe_code("create")),
    }
}

/// Write `bytes` to `dir\file_name` with temp file + `sync_all` + rename inside `dir`.
///
/// `dir` must already exist and have been validated by the caller: this function NEVER creates a
/// folder (E-15), because a folder it created would carry an inherited ACL. The temp file is
/// removed on any failure.
pub(crate) fn write_atomic_in(dir: &Path, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    if !is_valid_file_name(file_name) {
        return Err(unsafe_code("name"));
    }
    if !dir.is_dir() {
        return Err(unsafe_code("missing"));
    }
    let temp = dir.join(format!("{file_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    if write_then_rename(&temp, &dir.join(file_name), bytes).is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(unsafe_code("write"));
    }
    Ok(())
}

fn write_then_rename(temp: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, target)
}

/// Create one level with the descriptor, then require that what is there passes the handle
/// check; a folder that fails it is repaired (see [`repair_action`]) or the call fails closed.
/// An existing folder is never trusted on sight.
fn ensure_level(path: &Path, root: &Path, policy: &TrustPolicy) -> Result<(), &'static str> {
    create_protected(path, policy)?;
    match validate(path, policy) {
        Ok(()) => Ok(()),
        Err(cause) => repair(path, root, policy, cause),
    }
}

/// Return the protected folder for `area`, creating and validating the root and the area
/// folder first. The path is returned only after the validation passed; nothing is cached, so
/// every call re-checks the folder. The whole call runs under `REPAIR_LOCK`, so two threads
/// never interleave a delete and a recreate of the same folder.
pub(crate) fn ensure(area: Area) -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(class) = FORCED.with(|f| f.get()) {
        return Err(unsafe_code(class));
    }
    let _guard = REPAIR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let policy = active_policy().map_err(unsafe_code)?;
    let root = root().map_err(unsafe_code)?;
    ensure_level(&root, &root, &policy).map_err(unsafe_code)?;
    let mut leaf = root.join(area.folder());
    ensure_level(&leaf, &root, &policy).map_err(unsafe_code)?;
    if area.per_account() {
        leaf = leaf.join(account_sid_segment().map_err(unsafe_code)?);
        ensure_level(&leaf, &root, &policy).map_err(unsafe_code)?;
    }
    Ok(leaf)
}

/// The folder an update run is staged in (D-11).
pub(crate) fn updates_dir() -> Result<PathBuf, String> {
    ensure(Area::Updates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::OBJECT_SECURITY_INFORMATION;

    const SY: &str = "S-1-5-18";
    const BA: &str = "S-1-5-32-544";
    const USERS: &str = "S-1-5-32-545";
    const FILE_GENERIC_READ: u32 = 0x0012_0089;
    const INHERIT_ONLY: u32 = 0x08;

    fn allow(sid: &str, flags: u32, mask: u32) -> AceEntry {
        AceEntry {
            sid: sid.into(),
            ace_type: 0,
            flags,
            mask,
        }
    }

    fn good_entries() -> Vec<AceEntry> {
        vec![allow(SY, 0x03, 0x1F01FF), allow(BA, 0x03, 0x1F01FF)]
    }

    #[test]
    fn production_sddl_is_the_documented_string() {
        assert_eq!(
            production_sddl(),
            "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        );
    }

    #[test]
    fn the_root_base_is_only_the_windows_drive_program_data() {
        let win = Path::new(r"C:\WINDOWS");
        let want = Some(PathBuf::from(r"C:\ProgramData"));
        assert_eq!(
            trusted_program_data(Path::new(r"C:\ProgramData"), win),
            want
        );
        assert_eq!(
            trusted_program_data(Path::new(r"c:\programdata\"), Path::new(r"c:\Windows")),
            want
        );
        assert_eq!(
            trusted_program_data(Path::new(r"D:\ProgramData"), Path::new(r"D:\Windows")),
            Some(PathBuf::from(r"D:\ProgramData"))
        );
        // What a `%SystemDrive%` override in the caller's environment produces.
        for steered in [
            r"C:\Users\someone\x\ProgramData",
            r"D:\ProgramData",
            r"C:\ProgramData\..\Users\someone",
            r"C:\ProgramDataX",
            r"\\?\C:\ProgramData",
            r"\\server\share\ProgramData",
            r"ProgramData",
            "",
        ] {
            assert_eq!(
                trusted_program_data(Path::new(steered), win),
                None,
                "{steered:?}"
            );
        }
        // The Windows folder must itself be an absolute path on a lettered drive.
        for bad_win in [
            r"WINDOWS",
            r"C:WINDOWS",
            r"\\server\share\WINDOWS",
            r"\\?\C:\WINDOWS",
        ] {
            assert_eq!(
                trusted_program_data(Path::new(r"C:\ProgramData"), Path::new(bad_win)),
                None,
                "{bad_win:?}"
            );
        }
    }

    #[test]
    fn verdict_accepts_admin_and_system_owned_protected_folders() {
        let p = production_policy();
        assert_eq!(evaluate(BA, true, true, &good_entries(), &p), Ok(()));
        assert_eq!(evaluate(SY, true, true, &good_entries(), &p), Ok(()));
    }

    #[test]
    fn verdict_rejects_a_foreign_owner() {
        let p = production_policy();
        assert_eq!(
            evaluate("S-1-5-21-1-2-3-1001", true, true, &good_entries(), &p),
            Err("owner")
        );
    }

    #[test]
    fn verdict_rejects_missing_or_unprotected_dacl() {
        let p = production_policy();
        assert_eq!(evaluate(BA, false, false, &[], &p), Err("acl"));
        assert_eq!(evaluate(BA, true, false, &good_entries(), &p), Err("acl"));
    }

    #[test]
    fn verdict_rejects_an_extra_allow_ace_at_any_mask() {
        let p = production_policy();
        let mut e = good_entries();
        e.push(allow(USERS, 0, FILE_GENERIC_READ));
        assert_eq!(evaluate(BA, true, true, &e, &p), Err("acl"));
    }

    #[test]
    fn verdict_ignores_inherit_only_allow_and_deny_aces() {
        let p = production_policy();
        let mut e = good_entries();
        e.push(allow(USERS, INHERIT_ONLY, FILE_GENERIC_READ));
        e.push(AceEntry {
            sid: USERS.into(),
            ace_type: 1,
            flags: 0,
            mask: 0x1F01FF,
        });
        assert_eq!(evaluate(BA, true, true, &e, &p), Ok(()));
    }

    #[test]
    fn updates_dir_is_a_validated_folder_under_the_sandbox_root() {
        let _g = UPDATES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = updates_dir().expect("updates folder");
        assert!(dir.is_dir());
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("updates"));
        validate(&dir, &active_policy().expect("policy")).expect("handle check passes");
        assert_eq!(updates_dir().expect("second call"), dir);
    }

    #[test]
    fn forced_failure_returns_a_coded_error() {
        force_failure_for_test(Some("repair"));
        let r = updates_dir();
        force_failure_for_test(None);
        assert_eq!(r, Err("PROTECTED_DIR_UNSAFE|repair".to_string()));
    }

    // ── repair rules, secrets folder, atomic writer (Task 2) ────────────────────────────────

    fn policy() -> TrustPolicy {
        active_policy().expect("policy")
    }

    /// A folder a link or a plain `create_dir` left behind: removed without following links.
    fn remove_anything(path: &Path) {
        if std::fs::remove_dir(path).is_err() {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    /// Give an existing folder exactly the DACL in `sddl` (nothing inherited is merged in),
    /// through a handle opened with `WRITE_DAC`, which the caller must still hold.
    fn set_exact_dacl(path: &Path, sddl: &str) {
        apply_security(path, sddl, WRITE_DAC.0, DACL_SECURITY_INFORMATION);
    }

    /// A plain folder owned by the current account. A process that always runs elevated, such as
    /// a CI runner, creates folders owned by Administrators, and those are repaired in place, not
    /// rebuilt, so the tests of the rebuild name the owner themselves.
    fn create_dir_owned_by_me(path: &Path) {
        use windows::Win32::Storage::FileSystem::WRITE_OWNER;
        std::fs::create_dir(path).expect("pre-create");
        let me = crate::task_scheduler::current_user_id().expect("sid").sid;
        apply_security(
            path,
            &format!("O:{me}"),
            WRITE_OWNER.0,
            OWNER_SECURITY_INFORMATION,
        );
    }

    /// Set the part of a folder's security that `part` names from `sddl`, through a handle
    /// opened with just `access`.
    fn apply_security(path: &Path, sddl: &str, access: u32, part: OBJECT_SECURITY_INFORMATION) {
        use windows::Win32::Security::SetKernelObjectSecurity;
        let wide_path = to_wide(path);
        let wide_sddl = to_wide_str(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: NUL-terminated buffers that outlive the calls; the descriptor and the handle
        // are released once, after the call that uses them.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide_sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .expect("sddl");
            let handle = CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .expect("open to change the security");
            let set = SetKernelObjectSecurity(handle, part, descriptor);
            let _ = CloseHandle(handle);
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            set.expect("set the security");
        }
    }

    /// Hand a folder this test shut itself out of back to the current account, then remove it.
    fn give_back_and_remove(path: &Path) {
        let me = crate::task_scheduler::current_user_id().expect("sid").sid;
        set_exact_dacl(path, &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{me})"));
        remove_anything(path);
    }

    /// Root entries a repair set aside under `<area>.tt_stale_<uuid>`.
    fn set_aside_entries(area: &str) -> Vec<PathBuf> {
        let prefix = format!("{area}.tt_stale_");
        std::fs::read_dir(root().expect("root"))
            .expect("list root")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect()
    }

    #[test]
    fn an_unreadable_folder_is_never_deleted_without_being_read() {
        let _g = RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure(Area::Updates).expect("root exists");
        let runtime = root().expect("root").join("runtime");
        remove_anything(&runtime);
        create_dir_owned_by_me(&runtime);
        std::fs::write(runtime.join("marker.txt"), b"keep").expect("marker");
        // OWNER RIGHTS replaces the owner's implicit READ_CONTROL: this account (the owner)
        // keeps list, delete-child and WRITE_DAC but can no longer read the security, the way
        // an Administrators token faces a folder whose DACL shuts it out.
        set_exact_dacl(&runtime, "D:P(A;;FA;;;SY)(A;;0x140041;;;OW)");
        assert!(
            validate(&runtime, &policy()).unwrap_err().unreadable,
            "the plain read must fail"
        );

        let result = ensure(Area::Runtime);
        if with_backup_privilege(|| ()).is_ok() {
            // Elevated run: backup rights read it (an ACE outside the trusted set), so it is
            // rebuilt like any other untrusted folder.
            assert_eq!(result, Ok(runtime.clone()));
            assert!(!runtime.join("marker.txt").exists());
        } else {
            // Not readable even once: fail closed and touch nothing.
            assert_eq!(result, Err("PROTECTED_DIR_UNSAFE|acl".to_string()));
            assert_eq!(
                std::fs::read(runtime.join("marker.txt")).expect("still there"),
                b"keep"
            );
            assert!(set_aside_entries("runtime").is_empty(), "nothing moved");
            give_back_and_remove(&runtime);
        }
        for stale in set_aside_entries("runtime") {
            give_back_and_remove(&stale);
        }
    }

    #[test]
    fn a_folder_that_cannot_be_deleted_is_set_aside_and_rebuilt() {
        let _g = RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure(Area::Updates).expect("root exists");
        let runtime = root().expect("root").join("runtime");
        remove_anything(&runtime);
        create_dir_owned_by_me(&runtime);
        std::fs::write(runtime.join("marker.txt"), b"planted").expect("marker");
        // Readable (OWNER RIGHTS keeps READ_CONTROL) but neither listable nor emptiable: the
        // shape of a folder another account created with a DACL that shuts Administrators out.
        set_exact_dacl(&runtime, "D:P(A;;FA;;;SY)(A;;0x160000;;;OW)");
        assert_eq!(validate(&runtime, &policy()).unwrap_err().class, "acl");
        assert!(
            remove_without_following(&runtime).is_err(),
            "cannot be deleted"
        );

        let got = ensure(Area::Runtime).expect("set aside and rebuilt");
        assert_eq!(got, runtime);
        validate(&runtime, &policy()).expect("now protected");
        assert!(!runtime.join("marker.txt").exists(), "a new, empty folder");
        let stale = set_aside_entries("runtime");
        assert_eq!(stale.len(), 1, "the old folder was moved aside, not lost");
        for entry in stale {
            // The uninstaller erase finds a set-aside copy by this predicate.
            let name = entry.file_name().unwrap().to_str().unwrap().to_string();
            assert!(is_set_aside_name(&name, "runtime"), "{name}");
            give_back_and_remove(&entry);
        }
    }

    #[test]
    fn a_set_aside_name_matches_only_its_own_original_and_shape() {
        let id = "0123456789abcdef0123456789abcdef";
        let sid = "S-1-5-21-1-2-3-1001";
        assert!(is_set_aside_name(&format!("{sid}.tt_stale_{id}"), sid));
        let fresh = uuid::Uuid::new_v4().simple().to_string();
        assert!(is_set_aside_name(&format!("{sid}.tt_stale_{fresh}"), sid));
        for name in [
            sid.to_string(),
            format!("{sid}0.tt_stale_{id}"),
            format!("S-1-5-21-1-2-3-1002.tt_stale_{id}"),
            format!("{sid}.tt_stale_{}", &id[..31]),
            format!("{sid}.tt_stale_{id}0"),
            format!("{sid}.tt_stale_{id}.tts"),
            format!("{sid}.tt_stale_{}", id.to_ascii_uppercase()),
            format!("{sid}.tt_stale_{}", "g".repeat(32)),
            format!("{sid}.tt_stale_..\\{}", &id[..29]),
            format!("x{sid}.tt_stale_{id}"),
        ] {
            assert!(!is_set_aside_name(&name, sid), "{name}");
        }
    }

    #[test]
    fn in_place_repair_only_for_system_or_administrators_with_a_bad_dacl() {
        assert_eq!(repair_action(BA, "acl"), RepairAction::ResetDaclInPlace);
        assert_eq!(repair_action(SY, "acl"), RepairAction::ResetDaclInPlace);
        // The test policy trusts the current account as owner; the in-place rule must not.
        let me = crate::task_scheduler::current_user_id().expect("sid").sid;
        assert_eq!(repair_action(&me, "acl"), RepairAction::Recreate);
        assert_eq!(
            repair_action("S-1-5-21-1-2-3-1001", "acl"),
            RepairAction::Recreate
        );
        for owner in [BA, SY, me.as_str(), ""] {
            assert_eq!(repair_action(owner, "reparse"), RepairAction::Recreate);
            assert_eq!(repair_action(owner, "owner"), RepairAction::Recreate);
            assert_eq!(repair_action(owner, "create"), RepairAction::Recreate);
        }
        assert_eq!(repair_action("", "acl"), RepairAction::Recreate);
    }

    #[test]
    fn a_folder_pre_created_by_the_user_is_recreated_not_trusted() {
        let _g = RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure(Area::Updates).expect("root exists");
        let runtime = root().expect("root").join("runtime");
        remove_anything(&runtime);
        // A plain folder inherits an unprotected DACL.
        create_dir_owned_by_me(&runtime);
        std::fs::write(runtime.join("marker.txt"), b"planted").expect("marker");
        assert_eq!(validate(&runtime, &policy()).unwrap_err().class, "acl");

        let got = ensure(Area::Runtime).expect("recreated");
        assert_eq!(got, runtime);
        assert!(
            !runtime.join("marker.txt").exists(),
            "planted content must be gone"
        );
        validate(&runtime, &policy()).expect("now protected");
    }

    #[test]
    fn a_junction_in_place_of_a_folder_is_removed_without_touching_its_target() {
        ensure(Area::Updates).expect("root exists");
        let staging = root().expect("root").join("probe");
        remove_anything(&staging);
        let target =
            std::env::temp_dir().join(format!("tt-junction-target-{}", std::process::id()));
        std::fs::create_dir_all(&target).expect("target");
        std::fs::write(target.join("keep.txt"), b"precious").expect("file");
        let status = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&staging)
            .arg(&target)
            .output()
            .expect("cmd runs");
        assert!(status.status.success(), "mklink /J must succeed");
        assert_eq!(validate(&staging, &policy()).unwrap_err().class, "reparse");

        let got = ensure(Area::Probe).expect("rebuilt");
        assert_eq!(got, staging);
        let meta = std::fs::symlink_metadata(&staging).expect("meta");
        assert!(meta.is_dir(), "a real folder now");
        assert_eq!(
            std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400,
            0,
            "no reparse point left"
        );
        assert!(
            target.join("keep.txt").exists(),
            "the junction target must survive"
        );
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn two_threads_preparing_the_same_folder_both_succeed_with_the_same_path() {
        let _g = UPDATES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let handles: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(|| ensure(Area::Updates)))
            .collect();
        let paths: Vec<PathBuf> = handles
            .into_iter()
            .map(|h| h.join().expect("thread").expect("ensure"))
            .collect();
        assert!(paths.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn calling_updates_dir_twice_keeps_files_already_inside() {
        let _g = UPDATES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = updates_dir().expect("first");
        let file = dir.join("idempotent.txt");
        std::fs::write(&file, b"still here").expect("write");
        assert_eq!(updates_dir().expect("second"), dir);
        assert_eq!(std::fs::read(&file).expect("kept"), b"still here");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn the_secrets_folder_is_per_account_sid() {
        let sid = crate::task_scheduler::current_user_id().expect("sid").sid;
        let expected = root().expect("root").join("secrets").join(&sid);
        assert_eq!(ensure(Area::Secrets).expect("secrets"), expected);
        assert_eq!(secrets_dir().expect("accessor"), expected);
        assert_eq!(secrets_dir_path().expect("path only"), expected);
        validate(&expected, &policy()).expect("protected");
    }

    #[test]
    fn the_hotspot_folder_is_per_account_sid() {
        let _g = HOTSPOT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sid = crate::task_scheduler::current_user_id().expect("sid").sid;
        let expected = root().expect("root").join("hotspot").join(&sid);
        assert_eq!(hotspot_dir_path().expect("path only"), expected);
        assert_eq!(hotspot_dir().expect("accessor"), expected);
        validate(&expected, &policy()).expect("protected");
    }

    #[test]
    fn the_dns_folder_is_per_account_sid() {
        let sid = crate::task_scheduler::current_user_id().expect("sid").sid;
        let expected = root().expect("root").join("dns").join(&sid);
        assert_eq!(dns_dir_path().expect("path only"), expected);
    }

    #[test]
    fn a_sid_path_segment_is_whitelisted() {
        assert!(is_valid_sid_segment("S-1-5-21-1-2-3-1001"));
        assert!(is_valid_sid_segment("S-1-5-18"));
        for bad in [
            "",
            "S-1",
            "S-1-5-x",
            "..\\x",
            "S-1-5-18\\evil",
            "s-1-5-18",
            "S-1-5-18 ",
        ] {
            assert!(!is_valid_sid_segment(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn write_atomic_in_writes_inside_an_existing_folder_only() {
        let _g = UPDATES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let updates = updates_dir().expect("updates");
        let dir = create_child_dir(&updates, "tt_test_atomic_dir").expect("child");
        validate(&dir, &policy()).expect("child is protected");

        write_atomic_in(&dir, "a.bin", b"hello").expect("write");
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"hello");
        write_atomic_in(&dir, "a.bin", b"second").expect("overwrite");
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"second");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.bin".to_string()], "no temp file may be left");

        let missing = updates.join("tt_test_atomic_missing");
        assert_eq!(
            write_atomic_in(&missing, "a.bin", b"x"),
            Err("PROTECTED_DIR_UNSAFE|missing".to_string())
        );
        assert!(!missing.exists(), "no folder is ever created by the writer");

        let long = "a".repeat(97);
        for bad in ["", ".", "..", "../x", "a b", "a/b", "a\\b", long.as_str()] {
            assert_eq!(
                write_atomic_in(&dir, bad, b"x"),
                Err("PROTECTED_DIR_UNSAFE|name".to_string()),
                "{bad:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_child_dir_refuses_bad_names_and_untrusted_parents() {
        let _g = UPDATES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let updates = updates_dir().expect("updates");
        assert_eq!(
            create_child_dir(&updates, "../escape"),
            Err("PROTECTED_DIR_UNSAFE|name".to_string())
        );
        // A plain temp folder is not protected: its DACL is inherited, not protected.
        let plain = std::env::temp_dir().join(format!("tt-plain-parent-{}", std::process::id()));
        std::fs::create_dir_all(&plain).expect("plain");
        assert_eq!(
            create_child_dir(&plain, "child"),
            Err("PROTECTED_DIR_UNSAFE|acl".to_string())
        );
        assert!(!plain.join("child").exists());
        let _ = std::fs::remove_dir_all(&plain);
    }

    #[test]
    fn every_error_has_the_stable_shape() {
        let shape = regex::Regex::new(r"^PROTECTED_DIR_UNSAFE\|[a-z-]+$").unwrap();
        let mut errors = Vec::new();
        for class in ["root", "create", "owner", "acl", "reparse", "repair"] {
            force_failure_for_test(Some(class));
            errors.push(ensure(Area::Updates).unwrap_err());
            force_failure_for_test(None);
        }
        let missing = std::env::temp_dir().join("tt-never-created-dir");
        errors.push(write_atomic_in(&missing, "a.bin", b"x").unwrap_err());
        errors.push(write_atomic_in(&missing, "../a", b"x").unwrap_err());
        errors.push(create_child_dir(&missing, "child").unwrap_err());
        for e in errors {
            assert!(shape.is_match(&e), "unexpected error shape: {e}");
        }
    }

    #[test]
    fn log_lines_in_this_module_never_interpolate_a_variable() {
        let source = include_str!("./protected_dir.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("production part");
        for macro_call in ["log_app(", "eprintln!(", "println!("] {
            for chunk in production.split(macro_call).skip(1) {
                let call = chunk.split(");").next().unwrap_or("");
                assert!(
                    !call.contains('{'),
                    "{macro_call} must not interpolate (D-29): {call}"
                );
            }
        }
    }
}
