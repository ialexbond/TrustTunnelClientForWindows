//! Encrypted secret store: one DPAPI-protected file per secret (SEC-07, D-01).
//!
//! # Why a protected folder and not Credential Manager (D-01)
//!
//! Credential Manager entries are readable by every process of the same account, including a
//! non-elevated info-stealer. The files here live in [`protected_dir::secrets_dir`]
//! (`<root>\secrets\<account SID>`, owner and DACL limited to SYSTEM and Administrators), so the
//! folder ACL is the barrier. DPAPI (user scope) is the second layer: a copied backup or another
//! account cannot decrypt a file. It is NOT a barrier against a same-account process that can
//! already read the file: that process can call `CryptUnprotectData` too, which is why the ACL
//! comes first.
//!
//! # File format
//!
//! `<prefix>-<first 32 hex of sha256(key)>.tts`, prefix `vpn`, `vpnep`, `sshpw` or `sshkey`. Keys
//! never become path text. Content: `TTS1`, a version byte (1), a kind byte (1 vpn, 2 SSH password,
//! 3 SSH key, 4 the endpoint a VPN password belongs to), a reserved zero byte, then the
//! `CryptProtectData` blob. The blob is protected with
//! `CRYPTPROTECT_UI_FORBIDDEN` (never a prompt, never `CRYPTPROTECT_LOCAL_MACHINE`) and an entropy
//! of `"TrustTunnel secret v1" + NUL + kind byte + key`, so a file copied to another key or kind
//! does not decrypt.
//!
//! # Rules
//!
//! - D-04 read-back: [`put_verified`] returns `Ok` only after it read the file back, decrypted it
//!   and compared the bytes with the value. A caller strips or deletes its old copy only after
//!   that `Ok`. The encrypted bytes are decrypted and compared in memory before the write, so a
//!   DPAPI failure leaves the old file untouched. A failure after the write can replace the stored
//!   value: a file that does not decrypt to the value is removed, a file that cannot be read back
//!   is kept, and both return `SECRET_VERIFY_FAILED`, so the caller keeps its own copy.
//! - D-06 failure mapping: [`get`] returns [`Lookup::Unavailable`] for a bad header, a kind
//!   mismatch, a decrypt failure or an unsafe folder, and [`Lookup::Missing`] only when there is
//!   no file. A failed read is never turned into an empty value or an empty write (Phase 35 E-01).
//! - Values are stored and compared as exact UTF-8 bytes: no trimming, no normalisation. An empty
//!   value is refused (`SECRET_EMPTY`), so "no password" can never be written as a secret.
//! - Lock order: the profile lock first, then [`STORE_LOCK`], never the reverse. [`put_verified`],
//!   [`delete`] and [`sweep_orphans`] run under `STORE_LOCK`; nothing in this module takes any
//!   other lock while holding it except the protected folder's own repair lock.
//! - Files are written only through `protected_dir::write_atomic_in`, which never creates a
//!   folder (E-15): this module never creates a directory itself and never uses the manifest
//!   writer.
//!
//! # Error codes (D-29, E-10)
//!
//! Every error matches `^SECRET_[A-Z_]+(\|[A-Za-z]+\d*)?$` and carries no value, key, file name, SID
//! or path; the digits are the number of a Windows error. This module logs nothing.
//!
//! # Credential Manager (D-02, D-08)
//!
//! [`legacy_credentials`] lists the old `keyring` targets (`{user}.TrustTunnel`,
//! `{user}.trusttunnel-sshkey`) for migration and uninstall; [`delete_legacy_credential`] removes
//! exactly one of them and returns `Ok` only when a fresh listing no longer shows it.
//!
//! Every Credential Manager call of this process runs under [`lock_credential_manager`]: this
//! module's listing and delete take it themselves, and every `keyring` call elsewhere holds it
//! around its own call. When two threads of one process used Credential Manager at the same time,
//! an entry one thread had just deleted (`CredDeleteW` returned success and a listing no longer
//! showed it) was back in the vault afterwards; with every call serialised it never was. The lock
//! is a leaf: nothing takes another lock while holding it, so it may be taken under the profile
//! lock or `STORE_LOCK`. Never hold it while calling [`legacy_credentials`] or
//! [`delete_legacy_credential`], which take it themselves (a std mutex is not re-entrant).

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use sha2::{Digest, Sha256};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{LocalFree, ERROR_NOT_FOUND, HLOCAL};
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredEnumerateW, CredFree, CREDENTIALW, CRED_ENUMERATE_FLAGS, CRED_TYPE_GENERIC,
};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::protected_dir;

const MAGIC: [u8; 4] = *b"TTS1";
const FORMAT_VERSION: u8 = 1;
const HEADER_LEN: usize = 7;
const FILE_EXTENSION: &str = ".tts";
/// A value over this many bytes is refused (`SECRET_TOO_LARGE`).
const MAX_VALUE_BYTES: usize = 64 * 1024;
const ENTROPY_PREFIX: &[u8] = b"TrustTunnel secret v1";

const LEGACY_SSH_PASSWORD_SUFFIX: &str = ".TrustTunnel";
const LEGACY_SSH_KEY_SUFFIX: &str = ".trusttunnel-sshkey";

const EMPTY: &str = "SECRET_EMPTY";
const TOO_LARGE: &str = "SECRET_TOO_LARGE";
const FOLDER_UNSAFE: &str = "SECRET_FOLDER_UNSAFE";
const PROTECT_FAILED: &str = "SECRET_PROTECT_FAILED";
const WRITE_FAILED: &str = "SECRET_WRITE_FAILED";
const VERIFY_FAILED: &str = "SECRET_VERIFY_FAILED";
const DELETE_FAILED: &str = "SECRET_DELETE_FAILED";
const LIST_FAILED: &str = "SECRET_LIST_FAILED";
const CM_LIST_FAILED: &str = "SECRET_CM_LIST_FAILED";
const CM_DELETE_FAILED: &str = "SECRET_CM_DELETE_FAILED";
const CM_TARGET_REFUSED: &str = "SECRET_CM_TARGET_REFUSED";
const CM_READ_FAILED: &str = "SECRET_CM_READ_FAILED";
/// An old Credential Manager entry holds a different value than the store, so neither copy is
/// known to be the newer one and both are kept (D-04).
const CM_CONFLICT: &str = "SECRET_CM_CONFLICT";
/// The store holds a file for the key that cannot be read, so nothing is written over it (D-06).
const UNREADABLE: &str = "SECRET_UNREADABLE";
/// The head of the D-05 warning text (see [`take_secret_migration_warning`]).
const MIGRATION_INCOMPLETE: &str = "SECRET_MIGRATION_INCOMPLETE";
/// `CredDeleteW` succeeded but a listing under the same lock still shows the target.
const CM_DELETE_REMAINED: &str = "SECRET_CM_DELETE_FAILED|Remained";
/// The uninstaller erase (D-08): the folder is a link, is not a folder, or its path is unknown.
const ERASE_FAILED: &str = "SECRET_ERASE_FAILED";
const ERASE_REPARSE: &str = "SECRET_ERASE_FAILED|Reparse";
const ERASE_NOT_FOLDER: &str = "SECRET_ERASE_FAILED|NotFolder";
const ERASE_PATH: &str = "SECRET_ERASE_FAILED|Path";
const ERASE_UNSAFE: &str = "SECRET_ERASE_FAILED|Unsafe";

/// Serialises every write, delete and sweep of secret files. Taken after the profile lock.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Serialises every Credential Manager call of the process (see the module doc). A leaf lock.
static CM_LOCK: Mutex<()> = Mutex::new(());

/// What a stored secret belongs to. The discriminant is the kind byte of the file header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecretKind {
    VpnPassword = 1,
    SshPassword = 2,
    SshKey = 3,
    /// Not a secret itself: the endpoint the [`SecretKind::VpnPassword`] of the same key was
    /// stored for (SEC-BIND-01, `profile_store::endpoint_id`). It lies here because no process
    /// without elevation can change it here. A file of its own, so an earlier build, which does
    /// not know it, still reads the password next to it.
    VpnEndpoint = 4,
}

impl SecretKind {
    fn byte(self) -> u8 {
        self as u8
    }

    fn prefix(self) -> &'static str {
        match self {
            SecretKind::VpnPassword => "vpn",
            SecretKind::SshPassword => "sshpw",
            SecretKind::SshKey => "sshkey",
            SecretKind::VpnEndpoint => "vpnep",
        }
    }
}

/// Result of [`get`]. `Unavailable` is every failure that is not a clean "no file": the caller
/// treats it like a missing secret (D-06) and never writes anything over it.
#[derive(PartialEq, Eq)]
pub(crate) enum Lookup {
    Found(String),
    Missing,
    Unavailable,
}

/// Written by hand so `{:?}` of a lookup, such as a failed `assert_eq!`, never prints the secret
/// (D-29).
impl std::fmt::Debug for Lookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Lookup::Found(_) => f.write_str("Found(<redacted>)"),
            Lookup::Missing => f.write_str("Missing"),
            Lookup::Unavailable => f.write_str("Unavailable"),
        }
    }
}

fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hold this around every `keyring` call. Concurrent Credential Manager calls of one process can
/// bring back an entry another thread has just deleted (module doc).
pub(crate) fn lock_credential_manager() -> MutexGuard<'static, ()> {
    CM_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// `<prefix>-<first 32 hex chars of sha256(key)>.tts`. The key never reaches the path. Crate-visible
/// so a test of another module can damage one named entry.
pub(crate) fn file_name(kind: SecretKind, key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut name = String::with_capacity(48);
    name.push_str(kind.prefix());
    name.push('-');
    for byte in &digest[..16] {
        name.push_str(&format!("{byte:02x}"));
    }
    name.push_str(FILE_EXTENSION);
    name
}

fn entropy(kind: SecretKind, key: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(ENTROPY_PREFIX.len() + 2 + key.len());
    bytes.extend_from_slice(ENTROPY_PREFIX);
    bytes.push(0);
    bytes.push(kind.byte());
    bytes.extend_from_slice(key.as_bytes());
    bytes
}

fn blob_of(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    }
}

/// Copy a DPAPI output buffer, wipe it and release it with `LocalFree`.
///
/// # Safety
/// `out` must be the output blob of a successful `CryptProtectData`/`CryptUnprotectData` call
/// that has not been freed yet.
unsafe fn take_output(out: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if out.pbData.is_null() {
        return Vec::new();
    }
    let len = out.cbData as usize;
    // SAFETY: per the contract, `pbData` points at `cbData` readable and writable bytes that
    // the API allocated with LocalAlloc.
    unsafe {
        let copy = std::slice::from_raw_parts(out.pbData, len).to_vec();
        std::ptr::write_bytes(out.pbData, 0, len);
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut core::ffi::c_void)));
        copy
    }
}

fn protect(kind: SecretKind, key: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    let entropy = entropy(kind, key);
    let input = blob_of(plain);
    let entropy_blob = blob_of(&entropy);
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: `input` and `entropy_blob` point into live slices for the whole call; `out` is a
    // valid out-parameter; no prompt struct, no description, UI forbidden. DPAPI only reads
    // the input despite the `*mut` field type.
    let result = unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            Some(&entropy_blob as *const CRYPT_INTEGER_BLOB),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if result.is_err() {
        return Err(PROTECT_FAILED.to_string());
    }
    // SAFETY: the call succeeded, so `out` holds a LocalAlloc buffer that is freed exactly here.
    Ok(unsafe { take_output(&out) })
}

fn unprotect(kind: SecretKind, key: &str, blob: &[u8]) -> Option<Vec<u8>> {
    let entropy = entropy(kind, key);
    let input = blob_of(blob);
    let entropy_blob = blob_of(&entropy);
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: same contract as in `protect`; no description is requested.
    let result = unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy_blob as *const CRYPT_INTEGER_BLOB),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if result.is_err() {
        return None;
    }
    // SAFETY: the call succeeded, so `out` holds a LocalAlloc buffer that is freed exactly here.
    Some(unsafe { take_output(&out) })
}

fn encode(kind: SecretKind, key: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    let blob = protect(kind, key, plain)?;
    let mut bytes = Vec::with_capacity(HEADER_LEN + blob.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.push(FORMAT_VERSION);
    bytes.push(kind.byte());
    bytes.push(0);
    bytes.extend_from_slice(&blob);
    Ok(bytes)
}

/// Header check plus decrypt. `None` for every defect: short file, wrong magic, version, kind or
/// reserved byte, empty blob, or a blob that does not decrypt under this kind and key.
fn decode(kind: SecretKind, key: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let (head, blob) = bytes.split_at_checked(HEADER_LEN)?;
    let expected = [
        MAGIC[0],
        MAGIC[1],
        MAGIC[2],
        MAGIC[3],
        FORMAT_VERSION,
        kind.byte(),
        0,
    ];
    if head != expected || blob.is_empty() {
        return None;
    }
    unprotect(kind, key, blob)
}

fn io_code(prefix: &str, error: &std::io::Error) -> String {
    format!("{prefix}|{:?}", error.kind())
}

/// What a write into an empty slot did. No `Debug`: `Kept` holds a secret (D-29).
enum PutOutcome {
    /// The value was written and verified.
    Written,
    /// A value was already stored for the key, so nothing was written; this is that value.
    Kept(String),
}

fn put_verified_in(dir: &Path, kind: SecretKind, key: &str, value: &str) -> Result<(), String> {
    write_verified_in(dir, kind, key, value, false).map(|_| ())
}

/// [`put_verified_in`] that writes only while the store has no file for `(kind, key)`, checked
/// under [`STORE_LOCK`] right before the write. A readable stored value is returned in
/// [`PutOutcome::Kept`]; an unreadable file is never written over (`SECRET_UNREADABLE`, D-06).
fn put_if_missing_in(
    dir: &Path,
    kind: SecretKind,
    key: &str,
    value: &str,
) -> Result<PutOutcome, String> {
    write_verified_in(dir, kind, key, value, true)
}

fn write_verified_in(
    dir: &Path,
    kind: SecretKind,
    key: &str,
    value: &str,
    only_if_missing: bool,
) -> Result<PutOutcome, String> {
    if value.is_empty() {
        return Err(EMPTY.to_string());
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let _guard = lock_store();
    if only_if_missing {
        match get_in(dir, kind, key) {
            Lookup::Missing => {}
            Lookup::Found(stored) => return Ok(PutOutcome::Kept(stored)),
            Lookup::Unavailable => return Err(UNREADABLE.to_string()),
        }
    }
    let name = file_name(kind, key);
    let bytes = encode(kind, key, value.as_bytes())?;
    // Checked before the rename, while the old file is still intact: bytes that do not decrypt
    // back to the value never replace anything.
    if decode(kind, key, &bytes).as_deref() != Some(value.as_bytes()) {
        return Err(VERIFY_FAILED.to_string());
    }
    protected_dir::write_atomic_in(dir, &name, &bytes).map_err(|_| WRITE_FAILED.to_string())?;
    // The rename has replaced any old value, so a failure from here on can leave the store
    // without it. The call then returns `Err` and the caller keeps its own copy (D-04).
    let path = dir.join(&name);
    // A read error says nothing about the file, which holds the bytes checked above: it stays.
    let written = read_back(&path).map_err(|_| VERIFY_FAILED.to_string())?;
    if decode(kind, key, &written).as_deref() != Some(value.as_bytes()) {
        // The file does not hold the value: remove it, so it is never read as a good secret.
        let _ = std::fs::remove_file(&path);
        return Err(VERIFY_FAILED.to_string());
    }
    Ok(PutOutcome::Written)
}

#[cfg(not(test))]
fn read_back(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// A fault the next [`read_back`] of the current thread returns instead of reading.
#[cfg(test)]
#[derive(Clone, Copy)]
enum ReadBackFault {
    /// The read fails with an I/O error.
    Io,
    /// The read returns bytes that are not a secret file.
    Garbage,
}

#[cfg(test)]
thread_local! {
    static READ_BACK_FAULT: std::cell::Cell<Option<ReadBackFault>> =
        const { std::cell::Cell::new(None) };
}

/// Test build: honours a fault planted with [`READ_BACK_FAULT`] once, then reads normally.
#[cfg(test)]
fn read_back(path: &Path) -> std::io::Result<Vec<u8>> {
    match READ_BACK_FAULT.with(std::cell::Cell::take) {
        Some(ReadBackFault::Io) => Err(std::io::Error::other("planted read fault")),
        Some(ReadBackFault::Garbage) => Ok(b"garbage".to_vec()),
        None => std::fs::read(path),
    }
}

fn get_in(dir: &Path, kind: SecretKind, key: &str) -> Lookup {
    let bytes = match std::fs::read(dir.join(file_name(kind, key))) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Lookup::Missing,
        Err(_) => return Lookup::Unavailable,
    };
    match decode(kind, key, &bytes).map(String::from_utf8) {
        Some(Ok(value)) => Lookup::Found(value),
        _ => Lookup::Unavailable,
    }
}

fn delete_in(dir: &Path, kind: SecretKind, key: &str) -> Result<(), String> {
    let _guard = lock_store();
    match std::fs::remove_file(dir.join(file_name(kind, key))) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_code(DELETE_FAILED, &e)),
    }
}

fn sweep_orphans_in(dir: &Path, kind: SecretKind, live_keys: &[String]) -> Result<usize, String> {
    let _guard = lock_store();
    let prefix = format!("{}-", kind.prefix());
    // `protected_dir::write_atomic_in` names its temp file `<name>.tmp-<id>`. One left by a crash
    // between create and rename holds a DPAPI copy of a secret. No write of this process is in
    // flight while `STORE_LOCK` is held, so every such file is a leftover, whatever its key.
    let temp_marker = format!("{FILE_EXTENSION}.tmp-");
    // Collect first, delete second: a listing that fails halfway must delete nothing.
    let mut candidates = Vec::new();
    let mut leftovers = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| io_code(LIST_FAILED, &e))?;
    for entry in entries {
        #[cfg(test)]
        let entry = listing_fault(entry, candidates.len());
        let entry = entry.map_err(|e| io_code(LIST_FAILED, &e))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) {
            continue;
        }
        if name.ends_with(FILE_EXTENSION) {
            candidates.push(name.to_string());
        } else if name.contains(&temp_marker) {
            leftovers.push(name.to_string());
        }
    }
    let live: Vec<String> = live_keys.iter().map(|k| file_name(kind, k)).collect();
    let doomed = candidates
        .into_iter()
        .filter(|name| !live.contains(name))
        .chain(leftovers);
    let mut removed = 0;
    for name in doomed {
        match std::fs::remove_file(dir.join(&name)) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_code(DELETE_FAILED, &e)),
        }
    }
    Ok(removed)
}

#[cfg(test)]
thread_local! {
    /// Test seam: once the sweep of the current thread has collected this many store files, its
    /// folder listing yields an I/O error, as a listing that breaks off midway would.
    static LISTING_FAULT_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn listing_fault(
    entry: std::io::Result<std::fs::DirEntry>,
    collected: usize,
) -> std::io::Result<std::fs::DirEntry> {
    match LISTING_FAULT_AFTER.with(std::cell::Cell::get) {
        Some(after) if collected >= after => Err(std::io::Error::other("planted listing fault")),
        _ => entry,
    }
}

/// Encrypt `value` under `(kind, key)`, write it, read it back, decrypt and compare. `Ok` means
/// the stored copy decrypts to exactly `value` (D-04); the caller may then drop its old copy.
pub(crate) fn put_verified(kind: SecretKind, key: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(EMPTY.to_string());
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let dir = protected_dir::secrets_dir().map_err(|_| FOLDER_UNSAFE.to_string())?;
    put_verified_in(&dir, kind, key, value)
}

/// [`put_verified`] for a value copied from an old Credential Manager entry: written only while
/// the store has no file for the key, checked under [`STORE_LOCK`] right before the write. A save
/// that stored a new value after the caller's [`get`] returned `Missing` is kept and returned in
/// [`PutOutcome::Kept`], never written over with the old value.
fn put_if_missing(kind: SecretKind, key: &str, value: &str) -> Result<PutOutcome, String> {
    let dir = protected_dir::secrets_dir().map_err(|_| FOLDER_UNSAFE.to_string())?;
    put_if_missing_in(&dir, kind, key, value)
}

/// The stored secret, [`Lookup::Missing`] when there is no file, [`Lookup::Unavailable`] for
/// anything else that stops a clean read (D-06).
pub(crate) fn get(kind: SecretKind, key: &str) -> Lookup {
    match protected_dir::secrets_dir() {
        Ok(dir) => get_in(&dir, kind, key),
        Err(_) => Lookup::Unavailable,
    }
}

/// Remove the secret file; a missing file is `Ok`.
pub(crate) fn delete(kind: SecretKind, key: &str) -> Result<(), String> {
    let dir = protected_dir::secrets_dir().map_err(|_| FOLDER_UNSAFE.to_string())?;
    delete_in(&dir, kind, key)
}

/// Delete the files of `kind` whose key is not in `live_keys`, and every temp file of `kind` a
/// crashed write left behind; returns how many files were removed. A failed folder listing aborts with `SECRET_LIST_FAILED|<kind>` before anything is deleted
/// (E-19). The caller decides when it is safe to run (a half-known live set must not sweep).
pub(crate) fn sweep_orphans(kind: SecretKind, live_keys: &[String]) -> Result<usize, String> {
    let dir = protected_dir::secrets_dir().map_err(|_| FOLDER_UNSAFE.to_string())?;
    sweep_orphans_in(&dir, kind, live_keys)
}

/// Which kind of secret a failed migration step concerned (D-05).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MigrationKind {
    Vpn,
    Ssh,
}

/// Failures noted since the last [`take_secret_migration_warning`]: how many per kind, the code of
/// the first one (the earliest failure is the root cause, later ones usually repeat it) and the
/// number of the Windows error behind it, when it has one.
struct MigrationState {
    vpn: u32,
    ssh: u32,
    cause: Option<String>,
    os: Option<u32>,
}

/// A leaf lock: nothing is called while it is held, so it may be taken under any other lock.
static MIGRATION: Mutex<MigrationState> = Mutex::new(MigrationState {
    vpn: 0,
    ssh: 0,
    cause: None,
    os: None,
});

/// Serialises the tests that note or take a migration failure: the state is process-wide.
#[cfg(test)]
pub(crate) static MIGRATION_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Is `code` shaped like a stable error code, `^[A-Z][A-Z0-9_]*$` (and short)? Only such a
/// string may reach the warning text, so no name, path, SID or value can leak through it (D-29).
fn is_code_shaped(code: &str) -> bool {
    let mut chars = code.chars();
    code.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Note that a migration or protect step failed and the old copy was kept (D-04, D-05).
///
/// Of the class after the first `|` only the number of a Windows error is kept (see [`cm_code`]),
/// so `SECRET_CM_DELETE_FAILED|Remained` is noted as `SECRET_CM_DELETE_FAILED`. The part before it
/// is kept only when it has the shape of a stable code, otherwise `UNMAPPED` is kept: the caller
/// can never put a value, a name or a path into the warning by mistake. The first cause since the
/// last take is the one reported. Logs nothing (D-29).
pub(crate) fn note_migration_failure(kind: MigrationKind, cause_code: &str) {
    let mut state = MIGRATION.lock().unwrap_or_else(|e| e.into_inner());
    match kind {
        MigrationKind::Vpn => state.vpn = state.vpn.saturating_add(1),
        MigrationKind::Ssh => state.ssh = state.ssh.saturating_add(1),
    }
    if state.cause.is_none() {
        let (head, class) = cause_code.split_once('|').unwrap_or((cause_code, ""));
        let kept = if is_code_shaped(head) {
            head
        } else {
            "UNMAPPED"
        };
        state.cause = Some(kept.to_string());
        state.os = class.strip_prefix(OS_CLASS).and_then(|n| n.parse().ok());
    }
}

/// The D-05 warning for this app start, or `None` when no migration or protect step failed.
///
/// Returns `SECRET_MIGRATION_INCOMPLETE|vpn=<n>,ssh=<n>,cause=<CODE>` once, with `,os=<n>` after it
/// when a Windows error is behind the cause, and clears the state, so the next call is `None` until
/// a new failure is noted. The frontend asks once at start and shows the text (38-12); nothing but
/// numbers and a code-shaped cause is in the string.
#[tauri::command]
pub fn take_secret_migration_warning() -> Option<String> {
    let mut state = MIGRATION.lock().unwrap_or_else(|e| e.into_inner());
    let cause = state.cause.take()?;
    let os = state.os.take().map(|n| format!(",os={n}"));
    let text = format!(
        "{MIGRATION_INCOMPLETE}|vpn={},ssh={},cause={cause}{}",
        state.vpn,
        state.ssh,
        os.unwrap_or_default()
    );
    state.vpn = 0;
    state.ssh = 0;
    Some(text)
}

/// Classify a Credential Manager target written by `keyring` (`{user}.{service}`). Matching is
/// exact and case-sensitive, as `keyring` writes it. Returns the kind and the user part.
pub(crate) fn legacy_target_kind(target: &str) -> Option<(SecretKind, String)> {
    let (kind, user) = target
        .strip_suffix(LEGACY_SSH_PASSWORD_SUFFIX)
        .map(|user| (SecretKind::SshPassword, user))
        .or_else(|| {
            target
                .strip_suffix(LEGACY_SSH_KEY_SUFFIX)
                .map(|user| (SecretKind::SshKey, user))
        })?;
    (!user.is_empty()).then(|| (kind, user.to_string()))
}

/// The class of a code that carries the number of a Windows error: `Os5`.
const OS_CLASS: &str = "Os";

/// The code of a refused Credential Manager call with the number Windows gave: the Win32 error the
/// HRESULT wraps, or the whole HRESULT when it wraps none.
fn cm_code(prefix: &str, error: &windows::core::Error) -> String {
    const WIN32: u32 = 0x8007;
    let hresult = error.code().0 as u32;
    let number = if hresult >> 16 == WIN32 {
        hresult & 0xFFFF
    } else {
        hresult
    };
    format!("{prefix}|{OS_CLASS}{number}")
}

/// Every generic Credential Manager target name of the current account (NULL filter).
fn enumerate_targets() -> Result<Vec<String>, String> {
    let held = lock_credential_manager();
    enumerate_targets_held(&held)
}

/// [`enumerate_targets`] for a caller that already holds [`lock_credential_manager`]; the guard
/// argument proves it.
fn enumerate_targets_held(_held: &MutexGuard<'static, ()>) -> Result<Vec<String>, String> {
    let mut count: u32 = 0;
    let mut list: *mut *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: valid out-pointers; a NULL filter lists every credential of the account.
    let result = unsafe {
        CredEnumerateW(
            PCWSTR::null(),
            Some(CRED_ENUMERATE_FLAGS(0)),
            &mut count,
            &mut list,
        )
    };
    if let Err(e) = result {
        if e.code() == ERROR_NOT_FOUND.to_hresult() {
            return Ok(Vec::new());
        }
        return Err(cm_code(CM_LIST_FAILED, &e));
    }
    let mut targets = Vec::with_capacity(count as usize);
    if !list.is_null() {
        // SAFETY: on success `list` points at `count` valid CREDENTIALW pointers owned by the
        // API until the single CredFree below.
        unsafe {
            for credential in std::slice::from_raw_parts(list, count as usize) {
                let credential = &**credential;
                if credential.Type != CRED_TYPE_GENERIC || credential.TargetName.is_null() {
                    continue;
                }
                if let Ok(name) = credential.TargetName.to_string() {
                    targets.push(name);
                }
            }
            CredFree(list as *const core::ffi::c_void);
        }
    }
    Ok(targets)
}

/// Targets of the old `keyring` entries (SSH passwords and SSH keys) that migration takes over
/// and the uninstaller erases. `ERROR_NOT_FOUND` (an empty vault) is an empty list.
pub(crate) fn legacy_credentials() -> Result<Vec<String>, String> {
    Ok(enumerate_targets()?
        .into_iter()
        .filter(|target| legacy_target_kind(target).is_some())
        .collect())
}

fn delete_target(target: &str) -> Result<(), String> {
    if target.contains('\0') {
        return Err(CM_TARGET_REFUSED.to_string());
    }
    let wide = HSTRING::from(target);
    let held = lock_credential_manager();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that lives across the call.
    match unsafe { CredDeleteW(&wide, CRED_TYPE_GENERIC, None) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => {}
        Err(e) => return Err(cm_code(CM_DELETE_FAILED, &e)),
    }
    // `Ok` means the entry is gone: a caller drops its last other copy only after it (D-02).
    if enumerate_targets_held(&held)?.iter().any(|t| t == target) {
        return Err(CM_DELETE_REMAINED.to_string());
    }
    Ok(())
}

/// Delete exactly one legacy Credential Manager target. Only targets that
/// [`legacy_target_kind`] recognises are accepted; a missing target is `Ok`.
pub(crate) fn delete_legacy_credential(target: &str) -> Result<(), String> {
    if legacy_target_kind(target).is_none() {
        return Err(CM_TARGET_REFUSED.to_string());
    }
    delete_target(target)
}

/// One old Credential Manager entry (`keyring` service and user) to move into the store.
pub(crate) struct LegacyEntry {
    pub(crate) kind: SecretKind,
    /// The `keyring` user part, which is also the store key.
    pub(crate) user: String,
    /// The `keyring` service: the target is `{user}.{service}`.
    pub(crate) service: String,
}

/// The value of one old Credential Manager entry, `None` when there is none.
fn read_legacy_entry(service: &str, user: &str) -> Result<Option<String>, String> {
    let _cm = lock_credential_manager();
    let entry = keyring::Entry::new(service, user).map_err(|_| CM_READ_FAILED.to_string())?;
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err(CM_READ_FAILED.to_string()),
    }
}

/// Delete one old entry. `Ok` only when a fresh listing no longer shows it
/// ([`delete_legacy_credential`]), and only for the two legacy target shapes.
fn delete_legacy_entry(service: &str, user: &str) -> Result<(), String> {
    delete_legacy_credential(&format!("{user}.{service}"))
}

/// The store write of the read-through and the migration: [`put_if_missing`] in production, a
/// stand-in in tests.
type PutFn<'a> = &'a dyn Fn(SecretKind, &str, &str) -> Result<PutOutcome, String>;

/// Copy a legacy value into the store and delete the old entry only after the verified copy
/// (D-02, D-04). The error is the code of the step that failed; the old entry is kept then. When
/// the store gained a value for the key since the caller's [`get`], nothing is written or deleted
/// and that value comes back in [`PutOutcome::Kept`].
fn move_legacy_value(
    kind: SecretKind,
    key: &str,
    service: &str,
    value: &str,
    put: PutFn,
) -> Result<PutOutcome, String> {
    let outcome = put(kind, key, value)?;
    if let PutOutcome::Written = outcome {
        delete_legacy_entry(service, key)?;
    }
    Ok(outcome)
}

/// The stored secret for `key`, reading through to the old Credential Manager entry (D-02, E-05).
///
/// - Store `Found`: that value. An old entry that is still there never wins; the startup
///   migration removes it once it holds the same value, and keeps a different one (D-04).
/// - Store `Missing` and an old entry: copy it into the store, delete the old entry after the
///   verified copy, return the value. A failed step keeps the entry, notes the D-05 flag and still
///   returns the value, so a saved server keeps connecting. A save that stored a new value after
///   the store read wins: nothing is written or deleted and the stored value is returned.
/// - Store `Unavailable` (D-06): nothing is written over it. The old value, if any, is returned,
///   the entry stays and the D-05 flag is noted.
pub(crate) fn load_through_legacy(
    kind: SecretKind,
    key: &str,
    service: &str,
) -> Result<Option<String>, String> {
    load_through_legacy_with(kind, key, service, &put_if_missing)
}

fn load_through_legacy_with(
    kind: SecretKind,
    key: &str,
    service: &str,
    put: PutFn,
) -> Result<Option<String>, String> {
    let stored = get(kind, key);
    if let Lookup::Found(value) = &stored {
        return Ok(Some(value.clone()));
    }
    let Some(value) = read_legacy_entry(service, key)?.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let outcome = match stored {
        Lookup::Missing => move_legacy_value(kind, key, service, &value, put),
        _ => Err(UNREADABLE.to_string()),
    };
    match outcome {
        Ok(PutOutcome::Written) => {}
        // A save landed after the `get` above. Its value is the newer one; the old entry stays
        // for the startup migration to judge (D-04).
        Ok(PutOutcome::Kept(stored)) => return Ok(Some(stored)),
        Err(code) => note_migration_failure(MigrationKind::Ssh, &code),
    }
    Ok(Some(value))
}

/// Remove a secret from the store and its old Credential Manager entry, so a cleared record cannot
/// come back through the read-through. Both are tried; the first error is returned.
pub(crate) fn delete_with_legacy(kind: SecretKind, key: &str, service: &str) -> Result<(), String> {
    let from_store = delete(kind, key);
    let from_vault = delete_legacy_entry(service, key);
    from_store.and(from_vault)
}

/// Move old Credential Manager entries into the store (startup migration, D-02). Each entry is
/// deleted only after its own verified copy, or when the store already holds the same value; a
/// failure or a different stored value keeps that entry, is noted for the D-05 warning and does
/// not stop the others. Returns the number of failed entries.
pub(crate) fn migrate_legacy_entries(entries: &[LegacyEntry]) -> usize {
    migrate_legacy_entries_with(entries, &put_if_missing)
}

fn migrate_legacy_entries_with(entries: &[LegacyEntry], put: PutFn) -> usize {
    let mut failures = 0;
    for entry in entries {
        if let Err(code) = migrate_one(entry, put) {
            note_migration_failure(MigrationKind::Ssh, &code);
            failures += 1;
        }
    }
    failures
}

fn migrate_one(entry: &LegacyEntry, put: PutFn) -> Result<(), String> {
    let key = entry.user.as_str();
    let Some(value) = read_legacy_entry(&entry.service, key)? else {
        return Ok(());
    };
    if value.is_empty() {
        return Ok(());
    }
    match get(entry.kind, key) {
        // The store already holds this exact secret, so the old entry has its verified copy.
        Lookup::Found(stored) if stored == value => delete_legacy_entry(&entry.service, key),
        // A different value is not known to be the older one: 3.2.0 writes to Credential Manager
        // again after a downgrade (D-07), so the entry may hold a newer password or key. Both stay
        // and the loader keeps using the store; deleting the entry here could lose a secret.
        Lookup::Found(_) => Err(CM_CONFLICT.to_string()),
        Lookup::Missing => match move_legacy_value(entry.kind, key, &entry.service, &value, put)? {
            PutOutcome::Written => Ok(()),
            // A save landed after the `get` above and nothing was written or deleted. The entry
            // stays: the next start removes it when it holds the same value, and a different
            // value is a conflict now, as in the `Found` arm above.
            PutOutcome::Kept(stored) if stored == value => Ok(()),
            PutOutcome::Kept(_) => Err(CM_CONFLICT.to_string()),
        },
        Lookup::Unavailable => Err(UNREADABLE.to_string()),
    }
}

/// Uninstaller erase, folder part (D-08): removes this account's folders, the ones of the process
/// token's SID, and nothing else. Another account's folder is never named. They are the secret
/// folder and the one with the snapshot of the system DNS: left behind, the snapshot of a VPN that
/// was on at the uninstall would be put back into Windows by the next install (SEC-LINK-01). Both
/// are always tried; the first error is returned. For each:
///
/// - The path comes from `protected_dir`, which creates, validates and repairs nothing here, so a
///   folder about to be deleted is never made first.
/// - The two levels above it are checked first (see [`parents_are_trusted`]): a planted or
///   linked `<root>`, `secrets` or `dns` level is refused with `SECRET_ERASE_FAILED|Unsafe`.
/// - A missing folder, or a missing level above it, is `Ok`.
/// - A reparse point (junction or symlink) is refused with `SECRET_ERASE_FAILED|Reparse` and
///   nothing is deleted: the check reads the object itself through a handle opened with
///   `FILE_FLAG_OPEN_REPARSE_POINT` (research A4), not whatever a link points at.
/// - The copies of this folder that a repair set aside (`<SID>.tt_stale_<id>`, see
///   [`erase_set_aside_copies`]) hold the same DPAPI files and are removed with the same checks.
/// - Runs under [`STORE_LOCK`], so no write of this process lands in the middle of it.
///
/// Under over-the-shoulder elevation the token is the elevating administrator's, the same account
/// whose data folder the uninstaller's erase branch removes (known limit, recorded in 38-19).
/// Logs nothing and puts no path or SID into the error (D-29, E-10).
pub(crate) fn erase_account() -> Result<(), String> {
    let _guard = lock_store();
    let [secrets, dns] = account_folder_paths()?;
    let secrets = erase_with_copies(&secrets);
    let dns = erase_with_copies(&dns);
    secrets.and(dns)
}

fn erase_with_copies(dir: &Path) -> Result<(), String> {
    if !parents_are_trusted(dir)? {
        return Ok(());
    }
    let folder = erase_folder(dir);
    let copies = erase_set_aside_copies(dir);
    folder.and(copies)
}

/// Removes the copies of the account folder `dir` that `protected_dir::set_aside` moved out of
/// the way when a repair could not delete a damaged folder, and that it could not delete either.
/// They sit next to `dir` in the level that [`parents_are_trusted`] has checked, and
/// only a name of exactly that shape for this account's SID is touched
/// ([`protected_dir::is_set_aside_name`]), so another account's folder or copy is never named.
/// Each goes through [`erase_folder`]: a link is refused and never followed. Every copy is tried;
/// the first error is returned.
fn erase_set_aside_copies(dir: &Path) -> Result<(), String> {
    let level = dir.parent().ok_or_else(|| ERASE_PATH.to_string())?;
    let account = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ERASE_PATH.to_string())?;
    let entries = match std::fs::read_dir(level) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_code(ERASE_FAILED, &e)),
    };
    let mut first_error = None;
    for entry in entries {
        let name = match entry {
            Ok(entry) => entry.file_name(),
            Err(e) => {
                first_error.get_or_insert(io_code(ERASE_FAILED, &e));
                continue;
            }
        };
        let Some(name) = name.to_str() else {
            continue;
        };
        if !protected_dir::is_set_aside_name(name, account) {
            continue;
        }
        if let Err(code) = erase_folder(&level.join(name)) {
            first_error.get_or_insert(code);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Checks `<root>` and the level of the area below it (`secrets`, `dns`), outermost first, with
/// [`protected_dir::check_existing`] (trusted owner, protected DACL, no reparse point), creating
/// nothing. `Ok(false)`: a level is missing, so there is nothing to erase.
///
/// `FILE_FLAG_OPEN_REPARSE_POINT` covers only the last component of a path: Windows follows a
/// junction in any level above it. Any account can create `<root>` in ProgramData before the app
/// first runs (protected_dir Pitfall 2), so without this check a junction planted there
/// would steer the elevated delete at a folder with this SID's name somewhere else, such as the
/// account's DPAPI key folder.
fn parents_are_trusted(dir: &Path) -> Result<bool, String> {
    let area = dir.parent().ok_or_else(|| ERASE_PATH.to_string())?;
    let root = area.parent().ok_or_else(|| ERASE_PATH.to_string())?;
    for level in [root, area] {
        match protected_dir::check_existing(level) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(_) => return Err(ERASE_UNSAFE.to_string()),
        }
    }
    Ok(true)
}

/// This account's folders: the secrets and the snapshot of the system DNS.
#[cfg(not(test))]
fn account_folder_paths() -> Result<[std::path::PathBuf; 2], String> {
    let resolved =
        |path: Result<std::path::PathBuf, String>| path.map_err(|_| ERASE_PATH.to_string());
    Ok([
        resolved(protected_dir::secrets_dir_path())?,
        resolved(protected_dir::dns_dir_path())?,
    ])
}

/// Test build: the private folders of the living [`erase_fixture::EraseSandbox`]. Without one there
/// is nothing to erase, so a test never deletes the shared sandbox folders that parallel tests keep
/// their files in.
#[cfg(test)]
fn account_folder_paths() -> Result<[std::path::PathBuf; 2], String> {
    let scope = erase_fixture::SCOPE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (secrets, _) = scope.as_ref().ok_or_else(|| ERASE_PATH.to_string())?;
    let root = secrets.parent().and_then(Path::parent);
    let account = secrets.file_name();
    match (root, account) {
        (Some(root), Some(account)) => Ok([secrets.clone(), root.join("dns").join(account)]),
        _ => Err(ERASE_PATH.to_string()),
    }
}

fn erase_folder(dir: &Path) -> Result<(), String> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    let handle = match std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(7) // read | write | delete: this handle never blocks the delete below
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(dir)
    {
        Ok(handle) => handle,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_code(ERASE_FAILED, &e)),
    };
    let attributes = handle
        .metadata()
        .map_err(|e| io_code(ERASE_FAILED, &e))?
        .file_attributes();
    drop(handle);
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(ERASE_REPARSE.to_string());
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(ERASE_NOT_FOLDER.to_string());
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_code(ERASE_FAILED, &e)),
    }
}

/// Uninstaller erase, Credential Manager part (D-08): deletes every old `keyring` entry of this
/// account (targets ending in `.TrustTunnel` or `.trusttunnel-sshkey`, exactly what
/// [`legacy_credentials`] lists) and nothing else; [`delete_legacy_credential`] refuses any other
/// shape. Every target is tried; the first error is returned.
pub(crate) fn erase_legacy_credentials() -> Result<(), String> {
    let mut first_error = None;
    for target in erase_targets()? {
        if let Err(code) = delete_legacy_credential(&target) {
            first_error.get_or_insert(code);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// The targets the erase may delete. Production: every legacy-shaped entry of the account.
#[cfg(not(test))]
fn erase_targets() -> Result<Vec<String>, String> {
    legacy_credentials()
}

/// Test build: only legacy-shaped entries whose user part starts with the sandbox prefix, and none
/// at all without a sandbox, so a test can never delete a real saved credential of the developer.
#[cfg(test)]
fn erase_targets() -> Result<Vec<String>, String> {
    let scope = erase_fixture::SCOPE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some((_, prefix)) = scope.as_ref() else {
        return Ok(Vec::new());
    };
    Ok(legacy_credentials()?
        .into_iter()
        .filter(|target| target.starts_with(prefix.as_str()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_key() -> String {
        format!("vpn|test-{}.toml", uuid::Uuid::new_v4().simple())
    }

    fn store_dir() -> std::path::PathBuf {
        protected_dir::secrets_dir().expect("sandbox secrets dir")
    }

    /// A private plain folder for the tests that sweep a whole kind, so they never touch the
    /// files that parallel tests keep in the shared sandbox.
    struct PrivateDir(std::path::PathBuf);

    impl PrivateDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("tt-test-secret-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&path).unwrap();
            PrivateDir(path)
        }
    }

    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    // ----- D-08 erase -----

    fn is_reparse_point(path: &std::path::Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        std::fs::symlink_metadata(path)
            .map(|m| m.file_attributes() & 0x400 != 0)
            .unwrap_or(false)
    }

    #[test]
    fn erase_removes_this_accounts_folder_and_leaves_another_accounts_folder() {
        let sandbox = erase_fixture::EraseSandbox::new();
        assert!(sandbox.account_dir.join("vpn-a.tts").exists());
        // The pinned SSH server keys lie beside the secrets and go with them.
        std::fs::write(sandbox.account_dir.join("known_hosts.json"), b"{}").unwrap();

        assert_eq!(erase_account(), Ok(()));

        assert!(
            !sandbox.account_dir.exists(),
            "this account's folder is gone"
        );
        assert!(
            sandbox.sibling_dir.join("vpn-b.tts").exists(),
            "another account's folder and file stay"
        );
        // The snapshot of the system DNS: the next install would put it back into Windows.
        assert!(!sandbox.dns_account_dir().exists());
        assert!(sandbox.dns_sibling_dir().join("dns_snapshot.json").exists());
    }

    #[test]
    fn a_refused_folder_does_not_keep_the_other_one() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let target = sandbox.replace_account_dir_with_junction();
        assert_eq!(
            erase_account(),
            Err("SECRET_ERASE_FAILED|Reparse".to_string())
        );
        assert!(!sandbox.dns_account_dir().exists());
        sandbox.remove_junction_and(&target);
        drop(sandbox);

        let sandbox = erase_fixture::EraseSandbox::new();
        let behind_the_link = sandbox.replace_dns_dir_with_junction();
        assert_eq!(
            erase_account(),
            Err("SECRET_ERASE_FAILED|Unsafe".to_string())
        );
        assert!(!sandbox.account_dir.exists());
        assert!(behind_the_link.join("keep.txt").exists());
    }

    #[test]
    fn erase_of_a_missing_folder_is_ok_and_creates_nothing() {
        let sandbox = erase_fixture::EraseSandbox::new();
        std::fs::remove_dir_all(&sandbox.account_dir).unwrap();

        assert_eq!(erase_account(), Ok(()));

        assert!(!sandbox.account_dir.exists(), "nothing was created");
        let names: Vec<_> = std::fs::read_dir(&sandbox.secrets_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![sandbox.sibling_dir.file_name().unwrap().to_owned()]
        );
    }

    #[test]
    fn erase_with_no_secrets_level_is_ok_and_creates_nothing() {
        let sandbox = erase_fixture::EraseSandbox::new();
        std::fs::remove_dir_all(&sandbox.secrets_dir).unwrap();

        assert_eq!(erase_account(), Ok(()));

        assert!(!sandbox.secrets_dir.exists(), "nothing was created");
    }

    /// A junction at the `secrets` level is followed by the path walk even though the SID folder
    /// is opened with FILE_FLAG_OPEN_REPARSE_POINT, so the level itself must be checked.
    #[test]
    fn erase_refuses_a_junction_at_the_secrets_level_and_keeps_the_target() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let target = sandbox.replace_secrets_dir_with_junction();
        let lookalike = target.join(sandbox.account_dir.file_name().unwrap());

        let result = erase_account();

        assert_eq!(result, Err("SECRET_ERASE_FAILED|Unsafe".to_string()));
        assert!(
            is_reparse_point(&sandbox.secrets_dir),
            "the link is untouched"
        );
        assert!(
            lookalike.join("keep.txt").exists(),
            "the folder with this SID's name behind the link survives"
        );
        sandbox.remove_secrets_junction_and(&target);
    }

    #[test]
    fn erase_refuses_a_root_that_is_not_protected_and_deletes_nothing() {
        let sandbox = erase_fixture::EraseSandbox::new();
        sandbox.replace_root_with_plain_folder();

        let result = erase_account();

        assert_eq!(result, Err("SECRET_ERASE_FAILED|Unsafe".to_string()));
        assert!(sandbox.account_dir.join("keep.txt").exists());
    }

    #[test]
    fn erase_refuses_a_reparse_point_and_deletes_nothing() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let target = sandbox.replace_account_dir_with_junction();

        let result = erase_account();

        assert!(
            matches!(&result, Err(e) if e.starts_with("SECRET_ERASE_FAILED")),
            "{result:?}"
        );
        assert!(
            is_reparse_point(&sandbox.account_dir),
            "the link is untouched"
        );
        assert!(target.join("keep.txt").exists(), "the target is untouched");
        sandbox.remove_junction_and(&target);
    }

    /// A folder of this account that `protected_dir::set_aside` moved out of the way holds the
    /// same DPAPI files, so the erase removes it too. Another account's copy and names that only
    /// start like this account's copy stay.
    #[test]
    fn erase_removes_this_accounts_set_aside_copies_and_nothing_else() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let own = [
            sandbox.set_aside_copy(&sandbox.account_dir),
            sandbox.set_aside_copy(&sandbox.account_dir),
        ];
        let other = sandbox.set_aside_copy(&sandbox.sibling_dir);
        let account = sandbox.account_dir.file_name().unwrap().to_str().unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let lookalikes: Vec<std::path::PathBuf> = [
            // Another account whose SID only starts with this one.
            format!("{account}0.tt_stale_{id}"),
            format!("{account}.tt_stale_not-a-set-aside-id"),
            format!("{account}.tt_stale_{id}.keep"),
            format!("{account}.tt_stale_{}", &id[..31]),
            format!("{account}.tt_stale_{}", id.to_ascii_uppercase()),
        ]
        .iter()
        .map(|name| {
            let path = sandbox.secrets_dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("keep.txt"), b"precious").unwrap();
            path
        })
        .collect();

        assert_eq!(erase_account(), Ok(()));

        assert!(
            !sandbox.account_dir.exists(),
            "this account's folder is gone"
        );
        for copy in &own {
            assert!(!copy.exists(), "this account's set-aside copy is gone");
        }
        assert!(
            other.join("vpn-old.tts").exists(),
            "another account's set-aside copy stays"
        );
        assert!(sandbox.sibling_dir.join("vpn-b.tts").exists());
        for path in &lookalikes {
            assert!(
                path.join("keep.txt").exists(),
                "a name that only looks like a set-aside copy stays: {path:?}"
            );
        }
    }

    /// The copies are erased even when the account folder itself is already gone, which is the
    /// usual state after a repair that could not delete the damaged folder and the app then
    /// never ran again.
    #[test]
    fn erase_removes_a_set_aside_copy_when_the_account_folder_is_missing() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let copy = sandbox.set_aside_copy(&sandbox.account_dir);
        std::fs::remove_dir_all(&sandbox.account_dir).unwrap();

        assert_eq!(erase_account(), Ok(()));

        assert!(!copy.exists(), "the set-aside copy is gone");
        assert!(!sandbox.account_dir.exists(), "nothing was created");
    }

    /// A set-aside name that is a link gets the account folder's treatment: refused, never
    /// followed, and the folder behind it keeps its content.
    #[test]
    fn erase_refuses_a_set_aside_link_and_keeps_its_target() {
        let sandbox = erase_fixture::EraseSandbox::new();
        let (link, target) = sandbox.set_aside_junction();

        let result = erase_account();

        assert_eq!(result, Err("SECRET_ERASE_FAILED|Reparse".to_string()));
        assert!(
            !sandbox.account_dir.exists(),
            "the real folder is still erased"
        );
        assert!(is_reparse_point(&link), "the link is untouched");
        assert!(target.join("keep.txt").exists(), "the target is untouched");
        let _ = std::fs::remove_dir(&link);
    }

    /// The parent checks run before the copies are looked for: an untrusted root deletes no
    /// set-aside copy either.
    #[test]
    fn erase_with_an_untrusted_root_keeps_the_set_aside_copies() {
        let sandbox = erase_fixture::EraseSandbox::new();
        sandbox.replace_root_with_plain_folder();
        let copy = sandbox.set_aside_copy(&sandbox.account_dir);

        assert_eq!(
            erase_account(),
            Err("SECRET_ERASE_FAILED|Unsafe".to_string())
        );

        assert!(copy.join("vpn-old.tts").exists());
    }

    #[test]
    fn erase_removes_only_trusttunnel_credential_manager_entries() {
        let _live = live_cm_test();
        let sandbox = erase_fixture::EraseSandbox::new();
        let password_user = sandbox.user("pw");
        let key_user = sandbox.user("key");
        let other_user = sandbox.user("other");
        let other_service = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
        // A failed erase must not leave these two in the vault either.
        let _password = legacy_fixture::Cleanup::new("TrustTunnel", &password_user);
        let _key = legacy_fixture::Cleanup::new("trusttunnel-sshkey", &key_user);
        legacy_fixture::put("TrustTunnel", &password_user, "pw");
        legacy_fixture::put("trusttunnel-sshkey", &key_user, "pem");
        let other_target = format!("{other_user}.{other_service}");
        let _cleanup = EntryCleanup(other_target.clone());
        legacy_fixture::put(&other_service, &other_user, "keep");

        assert_eq!(erase_legacy_credentials(), Ok(()));

        let listed = enumerate_targets().unwrap();
        assert!(!listed.contains(&format!("{password_user}.TrustTunnel")));
        assert!(!listed.contains(&format!("{key_user}.trusttunnel-sshkey")));
        assert!(
            listed.contains(&other_target),
            "an entry with another suffix stays"
        );
    }

    #[test]
    fn the_erase_never_runs_against_the_real_vault_without_a_test_scope() {
        let _live = live_cm_test();
        let _no_sandbox = erase_fixture::exclusive();
        assert_eq!(erase_targets(), Ok(Vec::new()));
    }

    #[test]
    fn a_stored_secret_reads_back_and_the_file_hides_it() {
        let key = unique_key();
        put_verified(SecretKind::VpnPassword, &key, "p@ss").unwrap();
        assert_eq!(
            get(SecretKind::VpnPassword, &key),
            Lookup::Found("p@ss".to_string())
        );
        let path = store_dir().join(file_name(SecretKind::VpnPassword, &key));
        let bytes = std::fs::read(path).expect("secret file exists");
        assert!(bytes.starts_with(b"TTS1"));
        assert!(!contains_subslice(&bytes, b"p@ss"));
        assert!(!contains_subslice(&bytes, key.as_bytes()));
        delete(SecretKind::VpnPassword, &key).unwrap();
    }

    #[test]
    fn the_file_name_is_a_prefix_and_32_hex_of_the_key_hash() {
        let name = file_name(SecretKind::VpnPassword, "vpn|home.toml");
        let hex = name
            .strip_prefix("vpn-")
            .and_then(|rest| rest.strip_suffix(".tts"))
            .expect("prefix and extension");
        assert_eq!(hex.len(), 32);
        assert!(hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert!(!name.contains("home"));
        assert!(file_name(SecretKind::SshPassword, "k").starts_with("sshpw-"));
        assert!(file_name(SecretKind::SshKey, "k").starts_with("sshkey-"));
        assert_ne!(
            file_name(SecretKind::VpnPassword, "a"),
            file_name(SecretKind::VpnPassword, "b")
        );
    }

    #[test]
    fn the_debug_text_of_a_lookup_never_shows_the_secret() {
        let text = format!("{:?}", Lookup::Found("pw".to_string()));
        assert!(!text.contains("pw"), "{text}");
        assert_eq!(text, "Found(<redacted>)");
        assert_eq!(
            format!("{:#?}", Lookup::Found("s3cret-value".to_string())),
            "Found(<redacted>)"
        );
        assert_eq!(format!("{:?}", Lookup::Missing), "Missing");
        assert_eq!(format!("{:?}", Lookup::Unavailable), "Unavailable");
    }

    #[test]
    fn a_key_that_was_never_written_is_missing() {
        assert_eq!(get(SecretKind::VpnPassword, &unique_key()), Lookup::Missing);
    }

    #[test]
    fn awkward_text_round_trips_byte_for_byte() {
        let key = unique_key();
        let value = "пароль \"q\" \\ \n '''";
        put_verified(SecretKind::SshPassword, &key, value).unwrap();
        assert_eq!(
            get(SecretKind::SshPassword, &key),
            Lookup::Found(value.to_string())
        );
        let padded = "  spaced  ";
        put_verified(SecretKind::SshPassword, &key, padded).unwrap();
        assert_eq!(
            get(SecretKind::SshPassword, &key),
            Lookup::Found(padded.to_string())
        );
        delete(SecretKind::SshPassword, &key).unwrap();
    }

    #[test]
    fn an_empty_or_oversized_value_is_refused_and_stores_nothing() {
        let key = unique_key();
        assert_eq!(
            put_verified(SecretKind::VpnPassword, &key, ""),
            Err("SECRET_EMPTY".to_string())
        );
        assert!(!store_dir()
            .join(file_name(SecretKind::VpnPassword, &key))
            .exists());
        let too_big = "a".repeat(65 * 1024 + 1);
        assert_eq!(too_big.len(), 66_561);
        assert_eq!(
            put_verified(SecretKind::VpnPassword, &key, &too_big),
            Err("SECRET_TOO_LARGE".to_string())
        );
        let just_over = "a".repeat(65_537);
        assert_eq!(
            put_verified(SecretKind::VpnPassword, &key, &just_over),
            Err("SECRET_TOO_LARGE".to_string())
        );
        let at_limit = "a".repeat(65_536);
        put_verified(SecretKind::VpnPassword, &key, &at_limit).unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &key), Lookup::Found(at_limit));
        delete(SecretKind::VpnPassword, &key).unwrap();
    }

    #[test]
    fn a_file_copied_to_another_key_or_kind_is_unavailable() {
        let key = unique_key();
        let other = unique_key();
        put_verified(SecretKind::VpnPassword, &key, "secret").unwrap();
        let dir = store_dir();
        let original = dir.join(file_name(SecretKind::VpnPassword, &key));
        // Same kind, another key: the entropy differs.
        std::fs::copy(
            &original,
            dir.join(file_name(SecretKind::VpnPassword, &other)),
        )
        .unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &other), Lookup::Unavailable);
        // Another kind under the same key: header kind byte and entropy differ.
        std::fs::copy(
            &original,
            dir.join(file_name(SecretKind::SshPassword, &key)),
        )
        .unwrap();
        assert_eq!(get(SecretKind::SshPassword, &key), Lookup::Unavailable);
        for (kind, k) in [
            (SecretKind::VpnPassword, &key),
            (SecretKind::VpnPassword, &other),
            (SecretKind::SshPassword, &key),
        ] {
            delete(kind, k).unwrap();
        }
    }

    #[test]
    fn a_damaged_header_or_truncated_file_is_unavailable() {
        let key = unique_key();
        put_verified(SecretKind::VpnPassword, &key, "secret").unwrap();
        let path = store_dir().join(file_name(SecretKind::VpnPassword, &key));
        let good = std::fs::read(&path).unwrap();
        for index in 0..HEADER_LEN {
            let mut bad = good.clone();
            bad[index] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(
                get(SecretKind::VpnPassword, &key),
                Lookup::Unavailable,
                "header byte {index}"
            );
        }
        std::fs::write(&path, &good[..good.len() / 2]).unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &key), Lookup::Unavailable);
        std::fs::write(&path, &good[..HEADER_LEN]).unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &key), Lookup::Unavailable);
        std::fs::write(&path, b"TT").unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &key), Lookup::Unavailable);
        let mut flipped = good.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0xff;
        std::fs::write(&path, &flipped).unwrap();
        assert_eq!(get(SecretKind::VpnPassword, &key), Lookup::Unavailable);
        delete(SecretKind::VpnPassword, &key).unwrap();
    }

    #[test]
    fn delete_removes_the_file_and_a_missing_key_is_ok() {
        let key = unique_key();
        put_verified(SecretKind::SshKey, &key, "-----KEY-----").unwrap();
        let path = store_dir().join(file_name(SecretKind::SshKey, &key));
        assert!(path.exists());
        delete(SecretKind::SshKey, &key).unwrap();
        assert!(!path.exists());
        assert_eq!(get(SecretKind::SshKey, &key), Lookup::Missing);
        assert_eq!(delete(SecretKind::SshKey, &key), Ok(()));
    }

    #[test]
    fn writing_twice_leaves_the_second_value() {
        let key = unique_key();
        put_verified(SecretKind::VpnPassword, &key, "first").unwrap();
        put_verified(SecretKind::VpnPassword, &key, "second").unwrap();
        assert_eq!(
            get(SecretKind::VpnPassword, &key),
            Lookup::Found("second".to_string())
        );
        // Only this key's temp files: parallel tests keep their own writes in flight.
        let own_name = file_name(SecretKind::VpnPassword, &key);
        let leftovers = std::fs::read_dir(store_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with(&own_name) && name.contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0, "no temp file stays behind");
        delete(SecretKind::VpnPassword, &key).unwrap();
    }

    #[test]
    fn a_missing_folder_fails_the_write_without_creating_it() {
        let private = PrivateDir::new();
        let missing = private.0.join("nope");
        let result = put_verified_in(&missing, SecretKind::VpnPassword, "k", "v");
        assert_eq!(result, Err("SECRET_WRITE_FAILED".to_string()));
        assert!(!missing.exists(), "the store never creates a folder (E-15)");
    }

    #[test]
    fn a_failed_read_back_keeps_the_written_file_and_fails() {
        let private = PrivateDir::new();
        let dir = &private.0;
        put_verified_in(dir, SecretKind::VpnPassword, "k", "old").unwrap();
        READ_BACK_FAULT.with(|f| f.set(Some(ReadBackFault::Io)));
        let result = put_verified_in(dir, SecretKind::VpnPassword, "k", "new");
        READ_BACK_FAULT.with(|f| f.set(None));
        assert_eq!(result, Err("SECRET_VERIFY_FAILED".to_string()));
        // The rename replaced the old value; the file holds the checked new bytes and stays.
        assert_eq!(
            get_in(dir, SecretKind::VpnPassword, "k"),
            Lookup::Found("new".to_string())
        );
    }

    #[test]
    fn a_read_back_that_does_not_decrypt_removes_the_file_and_fails() {
        let private = PrivateDir::new();
        let dir = &private.0;
        put_verified_in(dir, SecretKind::VpnPassword, "k", "old").unwrap();
        READ_BACK_FAULT.with(|f| f.set(Some(ReadBackFault::Garbage)));
        let result = put_verified_in(dir, SecretKind::VpnPassword, "k", "new");
        READ_BACK_FAULT.with(|f| f.set(None));
        assert_eq!(result, Err("SECRET_VERIFY_FAILED".to_string()));
        // A failed verify after the write can lose the old value: the caller keeps its copy.
        assert_eq!(get_in(dir, SecretKind::VpnPassword, "k"), Lookup::Missing);
    }

    #[test]
    fn concurrent_writers_of_one_key_leave_a_valid_value() {
        let key = unique_key();
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let key = key.clone();
                std::thread::spawn(move || {
                    for n in 0..5 {
                        put_verified(SecretKind::VpnPassword, &key, &format!("v{i}-{n}")).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(matches!(
            get(SecretKind::VpnPassword, &key),
            Lookup::Found(v) if v.starts_with('v')
        ));
        delete(SecretKind::VpnPassword, &key).unwrap();
    }

    #[test]
    fn sweep_removes_only_orphans_of_its_own_kind() {
        let private = PrivateDir::new();
        let dir = &private.0;
        for key in ["a", "b", "c"] {
            put_verified_in(dir, SecretKind::VpnPassword, key, "x").unwrap();
        }
        put_verified_in(dir, SecretKind::SshPassword, "b", "y").unwrap();
        // `vpnep` starts like `vpn`: neither sweep may take the files of the other.
        put_verified_in(dir, SecretKind::VpnEndpoint, "b", "z").unwrap();
        let live = vec!["a".to_string(), "c".to_string()];
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnPassword, &live), Ok(1));
        assert!(dir.join(file_name(SecretKind::VpnEndpoint, "b")).exists());
        assert!(dir.join(file_name(SecretKind::VpnPassword, "a")).exists());
        assert!(!dir.join(file_name(SecretKind::VpnPassword, "b")).exists());
        assert!(dir.join(file_name(SecretKind::VpnPassword, "c")).exists());
        assert!(dir.join(file_name(SecretKind::SshPassword, "b")).exists());
        // A second run finds nothing more to remove.
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnPassword, &live), Ok(0));
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnEndpoint, &live), Ok(1));
        assert!(!dir.join(file_name(SecretKind::VpnEndpoint, "b")).exists());
        assert!(dir.join(file_name(SecretKind::VpnPassword, "a")).exists());
    }

    /// The endpoint of a password and the password itself share a key. One can never be read as the
    /// other, not even when its file is copied over the other's name.
    #[test]
    fn the_endpoint_entry_and_the_password_entry_of_one_key_are_apart() {
        let private = PrivateDir::new();
        let dir = &private.0;
        put_verified_in(dir, SecretKind::VpnPassword, "k", "pw").unwrap();
        put_verified_in(dir, SecretKind::VpnEndpoint, "k", "v1:aa").unwrap();
        let of = |kind| dir.join(file_name(kind, "k"));
        assert_eq!(
            get_in(dir, SecretKind::VpnEndpoint, "k"),
            Lookup::Found("v1:aa".to_string())
        );
        std::fs::copy(of(SecretKind::VpnPassword), of(SecretKind::VpnEndpoint)).unwrap();
        assert_eq!(
            get_in(dir, SecretKind::VpnEndpoint, "k"),
            Lookup::Unavailable
        );
        assert_eq!(
            get_in(dir, SecretKind::VpnPassword, "k"),
            Lookup::Found("pw".to_string())
        );
    }

    #[test]
    fn sweep_removes_temp_files_a_crashed_write_left_even_for_a_live_key() {
        let private = PrivateDir::new();
        let dir = &private.0;
        put_verified_in(dir, SecretKind::VpnPassword, "live", "x").unwrap();
        // The names `protected_dir::write_atomic_in` gives its temp files.
        let live_temp = format!(
            "{}.tmp-0123abcd",
            file_name(SecretKind::VpnPassword, "live")
        );
        let orphan_temp = format!(
            "{}.tmp-4567ef01",
            file_name(SecretKind::VpnPassword, "gone")
        );
        let other_kind_temp = format!("{}.tmp-89ab", file_name(SecretKind::SshKey, "gone"));
        for name in [&live_temp, &orphan_temp, &other_kind_temp] {
            std::fs::write(dir.join(name), b"dpapi copy").unwrap();
        }
        let live = vec!["live".to_string()];
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnPassword, &live), Ok(2));
        assert!(!dir.join(&live_temp).exists());
        assert!(!dir.join(&orphan_temp).exists());
        assert!(
            dir.join(&other_kind_temp).exists(),
            "another kind is not swept"
        );
        assert_eq!(
            get_in(dir, SecretKind::VpnPassword, "live"),
            Lookup::Found("x".to_string())
        );
    }

    #[test]
    fn sweep_ignores_files_that_are_not_store_files() {
        let private = PrivateDir::new();
        let dir = &private.0;
        std::fs::write(dir.join("vpn-notes.txt"), b"keep").unwrap();
        std::fs::write(dir.join("other.tts"), b"keep").unwrap();
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnPassword, &[]), Ok(0));
        assert!(dir.join("vpn-notes.txt").exists());
        assert!(dir.join("other.tts").exists());
    }

    #[test]
    fn a_folder_that_cannot_be_listed_fails_the_sweep() {
        let private = PrivateDir::new();
        let dir = &private.0;
        // A file, not a folder.
        let not_a_dir = dir.join("file.bin");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let result = sweep_orphans_in(&not_a_dir, SecretKind::VpnPassword, &[]);
        assert!(
            matches!(&result, Err(e) if e.starts_with("SECRET_LIST_FAILED|")),
            "{result:?}"
        );
        let missing = dir.join("gone");
        let result = sweep_orphans_in(&missing, SecretKind::VpnPassword, &[]);
        assert!(
            matches!(&result, Err(e) if e.starts_with("SECRET_LIST_FAILED|")),
            "{result:?}"
        );
        assert!(!missing.exists(), "the sweep creates nothing");
    }

    #[test]
    fn a_listing_that_fails_midway_aborts_the_sweep_before_deleting_anything() {
        let private = PrivateDir::new();
        let dir = &private.0;
        // Two orphans, so an entry is still due after the first one is collected, in any order.
        for key in ["a", "b"] {
            put_verified_in(dir, SecretKind::VpnPassword, key, "x").unwrap();
        }
        LISTING_FAULT_AFTER.with(|f| f.set(Some(1)));
        let result = sweep_orphans_in(dir, SecretKind::VpnPassword, &[]);
        LISTING_FAULT_AFTER.with(|f| f.set(None));
        assert_eq!(result, Err("SECRET_LIST_FAILED|Other".to_string()));
        for key in ["a", "b"] {
            assert!(
                dir.join(file_name(SecretKind::VpnPassword, key)).exists(),
                "an orphan collected before the failure stays"
            );
        }
        // Without the fault the same sweep removes both, so the folder held real candidates.
        assert_eq!(sweep_orphans_in(dir, SecretKind::VpnPassword, &[]), Ok(2));
    }

    #[test]
    fn the_public_sweep_resolves_the_protected_folder_and_fails_closed() {
        // The public sweep must never run for real here: a whole-kind sweep of the shared
        // sandbox deletes the files that parallel tests keep in it. The thread-local forced
        // failure proves the wrapper resolves its folder through `protected_dir` and refuses an
        // unsafe folder before listing or deleting anything. The sweep itself is covered by the
        // `sweep_orphans_in` tests on private folders.
        let key = unique_key();
        put_verified(SecretKind::SshKey, &key, "k").unwrap();
        protected_dir::force_failure_for_test(Some("acl"));
        let result = sweep_orphans(SecretKind::SshKey, &[]);
        protected_dir::force_failure_for_test(None);
        assert_eq!(result, Err("SECRET_FOLDER_UNSAFE".to_string()));
        assert!(matches!(get(SecretKind::SshKey, &key), Lookup::Found(_)));
        delete(SecretKind::SshKey, &key).unwrap();
    }

    #[test]
    fn tests_never_run_the_public_sweep_on_the_shared_sandbox() {
        // Regression guard: a real whole-kind sweep of the shared sandbox deletes the files of
        // parallel tests. A test may call the public sweep only on the line right after forcing
        // the protected folder to fail on its own thread.
        let source = include_str!("secret_store.rs").replace("\r\n", "\n");
        let tests = source
            .split("#[cfg(test)]\nmod tests {")
            .nth(1)
            .expect("test part");
        // Built from pieces so this test's own lines do not match.
        let call = concat!("sweep_orphans", "(");
        let lines: Vec<&str> = tests.lines().collect();
        let mut calls = 0;
        for (index, line) in lines.iter().enumerate() {
            if !line.contains(call) || line.trim_start().starts_with("//") {
                continue;
            }
            calls += 1;
            let forced = index > 0 && lines[index - 1].contains("force_failure_for_test(Some(");
            assert!(
                forced,
                "public sweep without a forced failure: {}",
                line.trim()
            );
        }
        assert!(calls > 0, "the scan found the fail-closed test's call");
    }

    #[test]
    fn legacy_targets_are_classified_by_exact_suffix() {
        assert_eq!(
            legacy_target_kind("ssh|h=x|p=22|u=root.TrustTunnel"),
            Some((SecretKind::SshPassword, "ssh|h=x|p=22|u=root".to_string()))
        );
        assert_eq!(
            legacy_target_kind("vpn.example.com.trusttunnel-sshkey"),
            Some((SecretKind::SshKey, "vpn.example.com".to_string()))
        );
        assert_eq!(legacy_target_kind("foo.Other"), None);
        assert_eq!(legacy_target_kind("x.trusttunnel"), None);
        assert_eq!(legacy_target_kind("x.TRUSTTUNNEL"), None);
        assert_eq!(legacy_target_kind("x.TrustTunnel-sshkey"), None);
        assert_eq!(legacy_target_kind("TrustTunnel"), None);
        assert_eq!(legacy_target_kind(".TrustTunnel"), None);
        assert_eq!(legacy_target_kind(""), None);
    }

    /// Lists only targets with the given suffix, so a test never looks at anything else.
    fn enumerate_targets_with_suffix(suffix: &str) -> Vec<String> {
        enumerate_targets()
            .expect("enumerate")
            .into_iter()
            .filter(|t| t.ends_with(suffix))
            .collect()
    }

    use super::legacy_fixture::{live_cm_test, EntryCleanup};

    #[test]
    fn a_credential_manager_entry_is_listed_and_can_be_deleted() {
        // Declared before the cleanup guard, so the guard's delete still runs under it.
        let _live = live_cm_test();
        let service = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
        let user = "someone";
        let target = format!("{user}.{service}");
        let _cleanup = EntryCleanup(target.clone());
        {
            let _cm = lock_credential_manager();
            let entry = keyring::Entry::new(&service, user).expect("entry");
            entry.set_password("pw").expect("write entry");
        }

        let suffix = format!(".{service}");
        assert_eq!(enumerate_targets_with_suffix(&suffix), vec![target.clone()]);
        // It is not a legacy shape, so the legacy list and the legacy delete leave it alone.
        assert!(!legacy_credentials().unwrap().contains(&target));
        assert_eq!(
            delete_legacy_credential(&target),
            Err("SECRET_CM_TARGET_REFUSED".to_string())
        );
        assert_eq!(enumerate_targets_with_suffix(&suffix).len(), 1);

        delete_target(&target).unwrap();
        assert!(enumerate_targets_with_suffix(&suffix).is_empty());
        // Deleting what is gone is fine.
        assert_eq!(delete_target(&target), Ok(()));
    }

    #[test]
    fn a_legacy_shaped_entry_is_found_and_removed_by_the_legacy_calls() {
        let _live = live_cm_test();
        // Unique user part, so the test cannot touch any real saved credential.
        let user = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
        let target = format!("{user}.TrustTunnel");
        let _cleanup = EntryCleanup(target.clone());
        {
            let _cm = lock_credential_manager();
            keyring::Entry::new("TrustTunnel", &user)
                .expect("entry")
                .set_password("pw")
                .expect("write entry");
        }

        assert!(legacy_credentials().unwrap().contains(&target));
        delete_legacy_credential(&target).unwrap();
        assert!(!legacy_credentials().unwrap().contains(&target));
        assert_eq!(delete_legacy_credential(&target), Ok(()));
        assert_eq!(
            delete_legacy_credential("evil\0.TrustTunnel"),
            Err("SECRET_CM_TARGET_REFUSED".to_string())
        );
    }

    /// Lines in `src` that open a `keyring` entry without taking the Credential Manager lock on
    /// the line right before.
    fn unlocked_keyring_calls(src: &str) -> Vec<String> {
        // Built from pieces so this helper's own lines do not match.
        let call = concat!("Entry::", "new(");
        let lock = concat!("lock_credential_", "manager()");
        let lines: Vec<&str> = src.lines().collect();
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(call) && !line.trim_start().starts_with("//"))
            .filter(|(index, _)| *index == 0 || !lines[index - 1].contains(lock))
            .map(|(_, line)| line.trim().to_string())
            .collect()
    }

    fn production_part(source: &str) -> String {
        let source = source.replace("\r\n", "\n");
        source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn every_keyring_call_holds_the_credential_manager_lock() {
        // Concurrent Credential Manager calls of one process brought deleted entries back (module
        // doc), so every production `keyring` call in the crate must hold the lock.
        let mut pending = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut calls = 0;
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let src = production_part(&std::fs::read_to_string(&path).unwrap());
            calls += src.matches(concat!("Entry::", "new(")).count();
            let unlocked = unlocked_keyring_calls(&src);
            assert!(unlocked.is_empty(), "{}: {unlocked:?}", path.display());
        }
        // The SSH password and PEM helpers moved to the store (38-13): only the legacy reader in
        // secret_store.rs still opens a keyring entry. The scan must still find it.
        assert!(calls >= 1, "the scan found the keyring helpers: {calls}");
    }

    #[test]
    fn the_keyring_lock_scan_has_teeth() {
        let unlocked = "fn f() {\n    let entry = keyring::Entry::new(\"s\", \"u\")?;\n}";
        assert_eq!(unlocked_keyring_calls(unlocked).len(), 1);
        let locked = "fn f() {\n    let _cm = crate::secret_store::lock_credential_manager();\n    let entry = keyring::Entry::new(\"s\", \"u\")?;\n}";
        assert!(unlocked_keyring_calls(locked).is_empty());
        let first_line = "let entry = Entry::new(KEYRING_SERVICE, &key)?;";
        assert_eq!(unlocked_keyring_calls(first_line).len(), 1);
    }

    /// The production code without comment lines, so a doc sentence that names a forbidden call
    /// does not trip the scans.
    fn production_source() -> String {
        // The working tree may hold CRLF line endings (autocrlf), the split marker uses LF.
        include_str!("secret_store.rs")
            .replace("\r\n", "\n")
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("production part")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Log-style calls in `src`. This module must have none: a value, key, file name, SID or
    /// path must never reach a log line (E-10, D-29).
    fn log_calls(src: &str) -> Vec<String> {
        [
            "log_app(",
            "eprintln!(",
            "println!(",
            "dbg!(",
            "tracing::",
            "log::",
        ]
        .iter()
        .filter(|needle| src.contains(*needle))
        .map(|needle| needle.to_string())
        .collect()
    }

    /// Every string literal that starts with `SECRET_`, up to the end of the code shape.
    fn secret_code_literals(src: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut rest = src;
        while let Some(at) = rest.find("\"SECRET_") {
            let after = &rest[at + 1..];
            let end = after.find('"').expect("closed literal");
            found.push(after[..end].to_string());
            rest = &after[end + 1..];
        }
        found
    }

    fn matches_code_shape(literal: &str) -> bool {
        let (code, suffix) = match literal.split_once('|') {
            Some((code, suffix)) => (code, Some(suffix)),
            None => (literal, None),
        };
        code.starts_with("SECRET_")
            && code.len() > "SECRET_".len()
            && code.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            && suffix.is_none_or(|s| {
                let word = s.trim_end_matches(|c: char| c.is_ascii_digit());
                !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic())
            })
    }

    #[test]
    fn the_module_logs_nothing_and_every_error_code_has_the_stable_shape() {
        let src = production_source();
        assert!(log_calls(&src).is_empty(), "{:?}", log_calls(&src));
        let literals = secret_code_literals(&src);
        assert!(
            literals.len() >= 10,
            "the scan found the codes: {literals:?}"
        );
        for literal in &literals {
            assert!(matches_code_shape(literal), "bad code shape: {literal}");
        }
        // Dynamic suffixes are built only from an io kind or the number of a Windows error.
        assert!(src.contains("format!(\"{prefix}|{:?}\", error.kind())"));
        assert!(src.contains("format!(\"{prefix}|{OS_CLASS}{number}\")"));
    }

    #[test]
    fn the_scan_helpers_have_teeth() {
        assert!(log_calls("eprintln!(\"secret {}\", value);").contains(&"eprintln!(".to_string()));
        assert!(log_calls("log_app(&format!(\"{key}\"));").contains(&"log_app(".to_string()));
        assert!(log_calls("let x = 1;").is_empty());
        assert!(secret_code_literals("a \"SECRET_X|Y\" b \"SECRET_Z\"").len() == 2);
        assert!(matches_code_shape("SECRET_EMPTY"));
        assert!(matches_code_shape("SECRET_LIST_FAILED|NotFound"));
        assert!(matches_code_shape("SECRET_CM_LIST_FAILED|Os1312"));
        assert!(!matches_code_shape("SECRET_empty"));
        assert!(!matches_code_shape("SECRET_X|12"));
        assert!(!matches_code_shape("SECRET_X|"));
        assert!(!matches_code_shape("SECRET_"));
        assert!(!matches_code_shape("OTHER_X"));
    }

    #[test]
    fn the_store_never_creates_folders_or_uses_the_manifest_writer() {
        let src = production_source();
        for forbidden in [
            "create_dir_all",
            "create_dir(",
            "atomic_write",
            "note_expected_write",
            "CRYPTPROTECT_LOCAL_MACHINE",
        ] {
            assert!(
                !src.contains(forbidden),
                "forbidden in the store: {forbidden}"
            );
        }
        assert!(src.contains("protected_dir::write_atomic_in"));
        assert!(src.contains("CRYPTPROTECT_UI_FORBIDDEN"));
    }

    // ── migration warning (38-09: D-05, T-38-27) ─────────────────────────────────────────

    fn migration_lock() -> MutexGuard<'static, ()> {
        MIGRATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn the_warning_is_none_until_a_failure_is_noted_then_once() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        assert_eq!(take_secret_migration_warning(), None);
        note_migration_failure(MigrationKind::Vpn, "SECRET_FOLDER_UNSAFE");
        note_migration_failure(MigrationKind::Vpn, "SECRET_WRITE_FAILED");
        note_migration_failure(MigrationKind::Ssh, "SECRET_VERIFY_FAILED");
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=2,ssh=1,cause=SECRET_FOLDER_UNSAFE"),
            "counts per kind and the first cause"
        );
        assert_eq!(take_secret_migration_warning(), None, "once per take");
    }

    #[test]
    fn a_cause_that_is_not_code_shaped_becomes_unmapped() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let shape = regex::Regex::new(r"^[A-Z][A-Z0-9_]*$").unwrap();
        for bad in [
            "",
            "lower",
            r"C:\Users\someone\secret.toml",
            "lower|Kind",
            "|SECRET_X",
            "S-1-5-21-1",
            "has space",
            "pa$$word",
            "9STARTS_WITH_DIGIT",
        ] {
            note_migration_failure(MigrationKind::Vpn, bad);
            let text = take_secret_migration_warning().expect("a failure was noted");
            assert_eq!(
                text, "SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=0,cause=UNMAPPED",
                "{bad:?}"
            );
            assert!(!text.contains(bad) || bad.is_empty());
        }
        note_migration_failure(MigrationKind::Vpn, "PROTECTED_DIR_UNSAFE");
        let text = take_secret_migration_warning().unwrap();
        let cause = text.rsplit("cause=").next().unwrap();
        assert!(shape.is_match(cause), "{text}");
        let overlong = "A".repeat(65);
        note_migration_failure(MigrationKind::Vpn, &overlong);
        assert!(take_secret_migration_warning()
            .unwrap()
            .ends_with("UNMAPPED"));
    }

    #[test]
    fn a_cause_with_a_class_suffix_keeps_its_code() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        note_migration_failure(MigrationKind::Ssh, "SECRET_CM_DELETE_FAILED|Remained");
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_DELETE_FAILED")
        );
        note_migration_failure(MigrationKind::Ssh, CM_DELETE_REMAINED);
        note_migration_failure(MigrationKind::Ssh, "SECRET_CM_LIST_FAILED|Os5");
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=2,cause=SECRET_CM_DELETE_FAILED"),
            "the first cause wins and its class is dropped"
        );
        // Only the head counts: a suffix never reaches the text, whatever it holds.
        note_migration_failure(MigrationKind::Vpn, r"SECRET_X|C:\Users\someone");
        let text = take_secret_migration_warning().unwrap();
        assert!(text.ends_with("cause=SECRET_X"), "{text}");
        assert!(!text.contains("someone"), "{text}");
    }

    #[test]
    fn the_warning_text_has_one_fixed_shape() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let shape = regex::Regex::new(
            r"^SECRET_MIGRATION_INCOMPLETE\|vpn=\d+,ssh=\d+,cause=[A-Z][A-Z0-9_]*(,os=\d+)?$",
        )
        .unwrap();
        for code in ["SECRET_CM_DELETE_FAILED", "SECRET_CM_LIST_FAILED|Os1312"] {
            note_migration_failure(MigrationKind::Ssh, code);
            let text = take_secret_migration_warning().unwrap();
            assert!(shape.is_match(&text), "{text}");
        }
    }

    /// SECRETS-NOTICE-01: three starts told the user that his passwords were not protected, and
    /// nothing said what Windows had answered.
    #[test]
    fn the_number_of_the_windows_error_reaches_the_warning() {
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_NO_SUCH_LOGON_SESSION, E_FAIL,
        };
        let code = |hresult| cm_code(CM_LIST_FAILED, &windows::core::Error::from_hresult(hresult));
        assert_eq!(
            code(ERROR_ACCESS_DENIED.to_hresult()),
            "SECRET_CM_LIST_FAILED|Os5"
        );
        assert_eq!(code(E_FAIL), "SECRET_CM_LIST_FAILED|Os2147500037");
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        note_migration_failure(
            MigrationKind::Ssh,
            &code(ERROR_NO_SUCH_LOGON_SESSION.to_hresult()),
        );
        note_migration_failure(MigrationKind::Ssh, &code(ERROR_ACCESS_DENIED.to_hresult()));
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=2,cause=SECRET_CM_LIST_FAILED,os=1312"),
            "the first error, as for the cause"
        );
        // The number belongs to its own cause and to one take.
        note_migration_failure(MigrationKind::Ssh, "SECRET_CM_CONFLICT");
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_CONFLICT")
        );
    }
    // ── legacy read-through and migration (38-13: D-02, D-04, E-05) ───────────────────────

    /// A service whose targets have the legacy shape (`{user}.…TrustTunnel`), so the production
    /// delete accepts them, and whose users are unique, so a test never touches a real entry.
    const TEST_SERVICE: &str = "tt-test.TrustTunnel";

    fn legacy_user() -> String {
        format!("tt-test-{}", uuid::Uuid::new_v4().simple())
    }

    fn put_that_fails(_: SecretKind, _: &str, _: &str) -> Result<PutOutcome, String> {
        Err("SECRET_WRITE_FAILED".to_string())
    }

    /// A put whose call races a save: the save of `newer` lands between the caller's `get` and
    /// the production put-if-missing, as a concurrent "save password" would.
    fn put_after_a_save(
        newer: &str,
    ) -> impl Fn(SecretKind, &str, &str) -> Result<PutOutcome, String> {
        let newer = newer.to_string();
        move |kind, key, value| {
            put_verified(kind, key, &newer).unwrap();
            put_if_missing(kind, key, value)
        }
    }

    #[test]
    fn put_if_missing_writes_only_into_an_empty_slot() {
        let private = PrivateDir::new();
        let dir = &private.0;
        let kind = SecretKind::SshPassword;
        assert!(matches!(
            put_if_missing_in(dir, kind, "k", "first"),
            Ok(PutOutcome::Written)
        ));
        assert!(matches!(
            put_if_missing_in(dir, kind, "k", "second"),
            Ok(PutOutcome::Kept(stored)) if stored == "first"
        ));
        assert_eq!(get_in(dir, kind, "k"), Lookup::Found("first".to_string()));
        // D-06: a file that cannot be read is never written over.
        let path = dir.join(file_name(kind, "u"));
        std::fs::write(&path, b"garbage").unwrap();
        assert!(matches!(
            put_if_missing_in(dir, kind, "u", "v"),
            Err(code) if code == "SECRET_UNREADABLE"
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"garbage");
    }

    #[test]
    fn a_save_during_the_read_through_wins_over_the_old_entry() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "old-value");
        let put = put_after_a_save("new-value");

        let loaded = load_through_legacy_with(SecretKind::SshPassword, &user, TEST_SERVICE, &put);

        assert_eq!(loaded, Ok(Some("new-value".to_string())));
        assert_eq!(
            get(SecretKind::SshPassword, &user),
            Lookup::Found("new-value".to_string()),
            "the old value is not written over the new one"
        );
        assert_eq!(
            read_legacy_entry(TEST_SERVICE, &user),
            Ok(Some("old-value".to_string())),
            "the old entry is not deleted without a copy of its own value"
        );
        assert_eq!(take_secret_migration_warning(), None);
        delete(SecretKind::SshPassword, &user).unwrap();
    }

    #[test]
    fn a_save_during_the_migration_wins_and_keeps_the_old_entry() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "old-value");
        let entries = [LegacyEntry {
            kind: SecretKind::SshPassword,
            user: user.clone(),
            service: TEST_SERVICE.to_string(),
        }];
        let put = put_after_a_save("new-value");

        assert_eq!(migrate_legacy_entries_with(&entries, &put), 1);

        assert_eq!(
            get(SecretKind::SshPassword, &user),
            Lookup::Found("new-value".to_string())
        );
        assert!(legacy_fixture::exists(TEST_SERVICE, &user));
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_CONFLICT")
        );
        delete(SecretKind::SshPassword, &user).unwrap();
    }

    #[test]
    fn a_failed_store_write_keeps_the_old_entry_notes_the_failure_and_returns_the_value() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "old-value");

        let loaded = load_through_legacy_with(
            SecretKind::SshPassword,
            &user,
            TEST_SERVICE,
            &put_that_fails,
        );

        assert_eq!(loaded, Ok(Some("old-value".to_string())));
        assert!(legacy_fixture::exists(TEST_SERVICE, &user));
        assert_eq!(get(SecretKind::SshPassword, &user), Lookup::Missing);
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_WRITE_FAILED")
        );
    }

    #[test]
    fn nothing_anywhere_loads_as_none_without_a_failure() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        assert_eq!(
            load_through_legacy(SecretKind::SshKey, &user, TEST_SERVICE),
            Ok(None)
        );
        assert_eq!(take_secret_migration_warning(), None);
    }

    #[test]
    fn migration_deletes_only_the_entries_whose_copy_succeeded() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let good = legacy_user();
        let bad = legacy_user();
        let _c1 = legacy_fixture::Cleanup::new(TEST_SERVICE, &good);
        let _c2 = legacy_fixture::Cleanup::new(TEST_SERVICE, &bad);
        legacy_fixture::put(TEST_SERVICE, &good, "good-value");
        legacy_fixture::put(TEST_SERVICE, &bad, "bad-value");
        let entries = [
            LegacyEntry {
                kind: SecretKind::SshPassword,
                user: good.clone(),
                service: TEST_SERVICE.to_string(),
            },
            LegacyEntry {
                kind: SecretKind::SshPassword,
                user: bad.clone(),
                service: TEST_SERVICE.to_string(),
            },
        ];
        let failing = bad.clone();
        let put = move |kind: SecretKind, key: &str, value: &str| {
            if key == failing {
                Err("SECRET_WRITE_FAILED".to_string())
            } else {
                put_if_missing(kind, key, value)
            }
        };

        assert_eq!(migrate_legacy_entries_with(&entries, &put), 1);

        assert_eq!(
            get(SecretKind::SshPassword, &good),
            Lookup::Found("good-value".to_string())
        );
        assert!(!legacy_fixture::exists(TEST_SERVICE, &good));
        assert!(
            legacy_fixture::exists(TEST_SERVICE, &bad),
            "the entry without a verified copy stays"
        );
        assert_eq!(get(SecretKind::SshPassword, &bad), Lookup::Missing);
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_WRITE_FAILED")
        );
        delete(SecretKind::SshPassword, &good).unwrap();
    }

    #[test]
    fn migration_removes_an_old_entry_whose_value_the_store_already_holds() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "same-value");
        put_verified(SecretKind::SshPassword, &user, "same-value").unwrap();
        let entries = [LegacyEntry {
            kind: SecretKind::SshPassword,
            user: user.clone(),
            service: TEST_SERVICE.to_string(),
        }];

        assert_eq!(migrate_legacy_entries(&entries), 0);

        assert_eq!(
            get(SecretKind::SshPassword, &user),
            Lookup::Found("same-value".to_string())
        );
        assert!(!legacy_fixture::exists(TEST_SERVICE, &user));
        assert_eq!(take_secret_migration_warning(), None);
        delete(SecretKind::SshPassword, &user).unwrap();
    }

    /// D-04: an old entry is never deleted without a verified copy of its own value. After a
    /// downgrade to 3.2.0 and back (D-07) the entry can hold a newer secret than the store.
    #[test]
    fn migration_keeps_an_old_entry_whose_value_differs_from_the_store() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "entry-value");
        put_verified(SecretKind::SshPassword, &user, "store-value").unwrap();
        let entries = [LegacyEntry {
            kind: SecretKind::SshPassword,
            user: user.clone(),
            service: TEST_SERVICE.to_string(),
        }];

        assert_eq!(migrate_legacy_entries(&entries), 1);

        assert_eq!(
            read_legacy_entry(TEST_SERVICE, &user),
            Ok(Some("entry-value".to_string())),
            "the old entry and its value stay"
        );
        assert_eq!(
            get(SecretKind::SshPassword, &user),
            Lookup::Found("store-value".to_string()),
            "the store is not written over"
        );
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_CM_CONFLICT")
        );
        delete(SecretKind::SshPassword, &user).unwrap();
    }

    #[test]
    fn migration_never_writes_over_an_unreadable_store_entry() {
        let _g = migration_lock();
        let _ = take_secret_migration_warning();
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "old");
        // A file that is not a secret file: `get` reports it as unavailable, never as missing.
        let path = store_dir().join(file_name(SecretKind::SshPassword, &user));
        std::fs::write(&path, b"garbage").unwrap();
        let entries = [LegacyEntry {
            kind: SecretKind::SshPassword,
            user: user.clone(),
            service: TEST_SERVICE.to_string(),
        }];

        assert_eq!(migrate_legacy_entries(&entries), 1);

        assert_eq!(std::fs::read(&path).unwrap(), b"garbage");
        assert!(legacy_fixture::exists(TEST_SERVICE, &user));
        assert_eq!(
            take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1,cause=SECRET_UNREADABLE")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deleting_with_the_legacy_entry_removes_both() {
        let user = legacy_user();
        let _cleanup = legacy_fixture::Cleanup::new(TEST_SERVICE, &user);
        legacy_fixture::put(TEST_SERVICE, &user, "old");
        put_verified(SecretKind::SshKey, &user, "new").unwrap();

        delete_with_legacy(SecretKind::SshKey, &user, TEST_SERVICE).unwrap();

        assert_eq!(get(SecretKind::SshKey, &user), Lookup::Missing);
        assert!(!legacy_fixture::exists(TEST_SERVICE, &user));
    }
}

/// Credential Manager fixtures for the tests of every module that reads through to old entries.
/// Kept outside `mod tests` so the scans of the production part never see its vault write.
#[cfg(test)]
pub(crate) mod legacy_fixture {
    use super::*;

    /// Write an old-style entry. `service` must give a legacy-shaped target
    /// (`{user}.…TrustTunnel` or `{user}.…trusttunnel-sshkey`) and `user` must be unique.
    pub(crate) fn put(service: &str, user: &str, value: &str) {
        let _cm = lock_credential_manager();
        let entry = keyring::Entry::new(service, user).expect("entry");
        entry.set_password(value).expect("write the test entry");
    }

    pub(crate) fn exists(service: &str, user: &str) -> bool {
        read_legacy_entry(service, user)
            .expect("read the test entry")
            .is_some()
    }

    /// Runs the live Credential Manager tests of every module one at a time. Run in parallel,
    /// they left real entries in the developer account's vault.
    static LIVE_CM_TESTS: Mutex<()> = Mutex::new(());

    pub(crate) fn live_cm_test() -> MutexGuard<'static, ()> {
        LIVE_CM_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Deletes one target of any shape on every exit path, including a failed assertion, and
    /// fails the test when the target is still listed afterwards. For a test entry that is not
    /// legacy-shaped, which [`Cleanup`] cannot delete.
    pub(crate) struct EntryCleanup(pub(crate) String);

    impl Drop for EntryCleanup {
        fn drop(&mut self) {
            // delete_target re-lists under the Credential Manager lock: Ok means it is gone.
            let result = delete_target(&self.0);
            if !std::thread::panicking() {
                assert_eq!(
                    result,
                    Ok(()),
                    "a test entry was left in Credential Manager"
                );
            }
        }
    }

    /// Deletes its entry on every exit path, including a failed assertion, and fails the test
    /// when the entry is still listed afterwards. Only for legacy-shaped targets: the legacy
    /// delete refuses any other, so a guard over one would leave a real entry in the vault.
    pub(crate) struct Cleanup {
        service: String,
        user: String,
    }

    impl Cleanup {
        pub(crate) fn new(service: &str, user: &str) -> Self {
            Cleanup {
                service: service.to_string(),
                user: user.to_string(),
            }
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let result = delete_legacy_entry(&self.service, &self.user);
            if !std::thread::panicking() {
                assert_eq!(
                    result,
                    Ok(()),
                    "a test entry was left in Credential Manager"
                );
            }
        }
    }
}

/// Credential Manager targets of the account, for the tests of other modules.
#[cfg(test)]
pub(crate) fn enumerate_targets_for_test() -> Vec<String> {
    enumerate_targets().expect("enumerate")
}

/// Sandbox for the tests of the uninstaller erase (D-08). The erase deletes a folder and every
/// legacy-shaped Credential Manager entry of the account, so a test never lets it see the real
/// ones: the folder is a private temp folder and the entries are limited to a unique user prefix.
#[cfg(test)]
pub(crate) mod erase_fixture {
    use super::*;
    use std::path::PathBuf;

    /// What the erase may touch while a sandbox lives: the account folder and the user prefix of
    /// the Credential Manager targets. Process-wide, hence the lock below.
    pub(super) static SCOPE: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
    static SANDBOX_LOCK: Mutex<()> = Mutex::new(());

    /// Held by a test that needs "no sandbox active", so none starts meanwhile.
    pub(crate) fn exclusive() -> MutexGuard<'static, ()> {
        SANDBOX_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) struct EraseSandbox {
        _lock: MutexGuard<'static, ()>,
        /// The private temp folder everything below lives in.
        base: PathBuf,
        /// `<base>\root`, protected like the production root.
        pub(crate) root: PathBuf,
        /// `<root>\secrets`, protected like the production secrets level.
        pub(crate) secrets_dir: PathBuf,
        pub(crate) account_dir: PathBuf,
        pub(crate) sibling_dir: PathBuf,
        prefix: String,
    }

    const ACCOUNT_SID: &str = "S-1-5-21-1-2-3-1001";

    /// `mklink /J link target`.
    fn junction(link: &std::path::Path, target: &std::path::Path) {
        let made = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .expect("cmd runs");
        assert!(made.status.success(), "mklink /J must succeed");
    }

    impl EraseSandbox {
        /// `<this account>` and `<another account>` below `<root>\secrets` and `<root>\dns`, one
        /// file each, with `<root>` and the two levels created with the protected descriptor (test
        /// policy).
        pub(crate) fn new() -> Self {
            let lock = exclusive();
            let id = uuid::Uuid::new_v4().simple().to_string();
            let base = std::env::temp_dir().join(format!("tt-test-erase-{id}"));
            std::fs::create_dir_all(&base).unwrap();
            let root = base.join("root");
            let secrets_dir = root.join("secrets");
            protected_dir::create_protected_for_test(&root);
            protected_dir::create_protected_for_test(&secrets_dir);
            let account_dir = secrets_dir.join(ACCOUNT_SID);
            let sibling_dir = secrets_dir.join("S-1-5-21-1-2-3-1002");
            std::fs::create_dir_all(&account_dir).unwrap();
            std::fs::create_dir_all(&sibling_dir).unwrap();
            std::fs::write(account_dir.join("vpn-a.tts"), b"a").unwrap();
            std::fs::write(sibling_dir.join("vpn-b.tts"), b"b").unwrap();
            let prefix = format!("tt-erase-{id}");
            *SCOPE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((account_dir.clone(), prefix.clone()));
            let sandbox = EraseSandbox {
                _lock: lock,
                base,
                root,
                secrets_dir,
                account_dir,
                sibling_dir,
                prefix,
            };
            protected_dir::create_protected_for_test(&sandbox.root.join("dns"));
            for folder in [sandbox.dns_account_dir(), sandbox.dns_sibling_dir()] {
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join("dns_snapshot.json"), b"[]").unwrap();
            }
            sandbox
        }

        /// `<root>\dns\<this account>`.
        pub(crate) fn dns_account_dir(&self) -> PathBuf {
            self.beside_the_secrets(&self.account_dir)
        }

        /// `<root>\dns\<another account>`.
        pub(crate) fn dns_sibling_dir(&self) -> PathBuf {
            self.beside_the_secrets(&self.sibling_dir)
        }

        fn beside_the_secrets(&self, account: &std::path::Path) -> PathBuf {
            self.root.join("dns").join(account.file_name().unwrap())
        }

        /// Turns the `secrets` level into a junction to a plain folder that holds a folder with
        /// this account's SID name and `keep.txt` in it; returns that plain folder.
        pub(crate) fn replace_secrets_dir_with_junction(&self) -> PathBuf {
            self.replace_level_with_junction(&self.secrets_dir)
        }

        /// The same for the `dns` level; returns the folder with the SID name behind the link.
        pub(crate) fn replace_dns_dir_with_junction(&self) -> PathBuf {
            self.replace_level_with_junction(&self.root.join("dns"))
                .join(ACCOUNT_SID)
        }

        fn replace_level_with_junction(&self, level: &std::path::Path) -> PathBuf {
            std::fs::remove_dir_all(level).unwrap();
            let target = self.base.join("elsewhere");
            std::fs::create_dir_all(target.join(ACCOUNT_SID)).unwrap();
            std::fs::write(target.join(ACCOUNT_SID).join("keep.txt"), b"precious").unwrap();
            junction(level, &target);
            target
        }

        /// Rebuilds `<root>` as a plain folder (inherited, unprotected DACL), as another account
        /// would pre-create it in ProgramData, with this account's folder and a file below it.
        pub(crate) fn replace_root_with_plain_folder(&self) {
            std::fs::remove_dir_all(&self.root).unwrap();
            std::fs::create_dir_all(&self.account_dir).unwrap();
            std::fs::write(self.account_dir.join("keep.txt"), b"precious").unwrap();
        }

        /// A Credential Manager user part that the erase may touch in this sandbox.
        pub(crate) fn user(&self, tag: &str) -> String {
            format!("{}-{tag}", self.prefix)
        }

        /// Turns the account folder into a junction to a folder holding `keep.txt`; returns that
        /// target folder.
        pub(crate) fn replace_account_dir_with_junction(&self) -> PathBuf {
            std::fs::remove_dir_all(&self.account_dir).unwrap();
            let target = self.base.join("junction-target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), b"precious").unwrap();
            junction(&self.account_dir, &target);
            target
        }

        /// Removes the link itself first, so the cleanup never walks into the target.
        pub(crate) fn remove_junction_and(&self, target: &std::path::Path) {
            let _ = std::fs::remove_dir(&self.account_dir);
            let _ = std::fs::remove_dir_all(target);
        }

        /// The same for a junction made by [`Self::replace_secrets_dir_with_junction`].
        pub(crate) fn remove_secrets_junction_and(&self, target: &std::path::Path) {
            let _ = std::fs::remove_dir(&self.secrets_dir);
            let _ = std::fs::remove_dir_all(target);
        }

        /// A copy of `folder` under the name `protected_dir::set_aside` gives it,
        /// `<name>.tt_stale_<32 hex>`, holding one file; returns its path. The shape is spelled
        /// here on purpose: copies already on users' disks carry it, so a change of the name
        /// rule has to fail these tests rather than strand those copies.
        pub(crate) fn set_aside_copy(&self, folder: &std::path::Path) -> PathBuf {
            let name = folder.file_name().unwrap().to_str().unwrap();
            let copy = self
                .secrets_dir
                .join(format!("{name}.tt_stale_{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&copy).unwrap();
            std::fs::write(copy.join("vpn-old.tts"), b"old").unwrap();
            copy
        }

        /// A set-aside name of this account that is a junction to a folder holding `keep.txt`;
        /// returns the link and its target.
        pub(crate) fn set_aside_junction(&self) -> (PathBuf, PathBuf) {
            let link = self.secrets_dir.join(format!(
                "{ACCOUNT_SID}.tt_stale_{}",
                uuid::Uuid::new_v4().simple()
            ));
            let target = self.base.join("set-aside-target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("keep.txt"), b"precious").unwrap();
            junction(&link, &target);
            (link, target)
        }
    }

    impl Drop for EraseSandbox {
        fn drop(&mut self) {
            *SCOPE.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let _ = std::fs::remove_dir(&self.account_dir);
            let _ = std::fs::remove_dir(&self.secrets_dir);
            let _ = std::fs::remove_dir(self.root.join("dns"));
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }
}
