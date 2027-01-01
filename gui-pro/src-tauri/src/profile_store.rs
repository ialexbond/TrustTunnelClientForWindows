//! Locked accessor for connection profile files (`*.toml` in the data dir).
//!
//! Every profile writer goes through here so that two saves of one file can never interleave
//! (SEC-04) and a failed read can never turn into an empty document that then overwrites the
//! file (E-01). A writer changes only the keys it owns: it re-reads the file under the lock and
//! edits that text, so keys the editor never sent, comments, the `[listener.tun]` routing block
//! and hand edits made in Notepad before the save all survive (E-02).
//!
//! # Rules
//!
//! - Lock order is `lifecycle_flow` -> `MANIFEST_LOCK` -> profile lock, never the reverse.
//! - Never `.await` while a profile lock is held.
//! - Never call `sync_entry_name_from_file` or any other `MANIFEST_LOCK` taker inside an edit
//!   closure; call it after the store function has returned (the profile lock is released then).
//! - The closure re-reads the file under the lock, so a hand edit saved before the lock is taken
//!   is kept. An external write during the few milliseconds the closure runs is not protected
//!   (accepted: the app is single-instance, see `lib.rs`).
//! - Locks are poison-tolerant: a panicking closure must not block later saves of that file.
//! - Code that must read, compute and write as one step holds a [`ProfileGuard`] (see [`lock`]).
//!   While it is alive, use only the guard's methods for that path: the lock is not re-entrant.
//! - A new profile is created only through [`create_new_in`] or [`write_new`]: the first
//!   publishes the finished file under its name with a hard link and never replaces a file, so
//!   an import or a copy cannot damage a connection that already exists (WR-01).
//! - SEC-07: every writer whose destination is a profile directly in the data root runs
//!   [`protect_text`], so the VPN password is stored in the protected store and never lands in the
//!   file; [`absorb_all_profiles`] (startup), [`absorb_password`] (the configs watcher) and every
//!   read through the resolver move a plain-text password that is already there. Migrate-before-
//!   strip: the file is stripped only after the stored copy was read back and compared.
//! - SEC-BIND-01: a stored password goes only to the endpoint it was stored for. Any process of the
//!   account can edit the file, so a digest of what decides where the password goes
//!   ([`endpoint_id`]) lies next to the password in the protected store. [`resolve_doc`] is the one
//!   check, and connect, failover, export, copy and the reveal all pass it. Only a write that
//!   carries a password binds, so an ordinary save never approves an edit made outside the app. The
//!   one edit of the app itself that changes an endpoint goes through
//!   [`ProfileGuard::write_text_moving_binding`].
//! - A source-scan test (`no_profile_writer_bypasses_the_store`) fails when a profile or rules
//!   writer in the files that own one skips this module. A deliberate non-profile writer is added
//!   to its allow-list by function name.
//!
//! # Error codes
//!
//! Errors carry stable codes and never a path (D-29): the frontend maps them to user text.
//!
//! - `PROFILE_READ_FAILED|<ErrorKind>`: the file could not be read; nothing was written.
//! - `PROFILE_PARSE_FAILED`: the file is not valid TOML; nothing was written.
//! - `PROFILE_EXISTS`: [`create_new_in`] found a file at the path; it was left untouched.
//! - `PROFILE_WRITE_FAILED|<ErrorKind>`: [`create_new_in`] could not claim the name; nothing was
//!   written.
//!
//! A failed atomic write passes on the writer's own OS text, which holds no path.
//!
//! # Inventory of profile-file readers
//!
//! Production code that reads a profile `.toml` directly (checked with
//! `rg -n "read_to_string" gui-pro/src-tauri/src`; test modules excluded). A read cannot tear a
//! file, because every writer swaps it in atomically, so these stay plain reads; the list exists so
//! that a change to what a profile holds is applied to every reader.
//!
//! ## The password rule (Phase 38, E-02)
//!
//! The VPN password may live in the file (plain text, until it is absorbed) or in the secret
//! store. Only [`resolve_password`] (and [`read_text_with_password`], which builds on it) turns a
//! profile path into that password: the file value wins when it is non-empty, otherwise the store
//! value (for a profile directly in the data root, and only for the endpoint it was stored for). No
//! other function reads the password from text
//! it got through this module. The source scan `no_other_reader_reads_the_password_key` checks
//! the files it lists: in a function that calls `profile_store::read_text`, `read_toml` or `lock`,
//! or a guard's `.read_text` / `.read_toml`, no line may name the `"password"` key or a
//! `.password` field. A read that goes through a helper of another function, or through another
//! name for the field, is not caught: the scan is a tripwire, not a proof.
//!
//! - Readers that need the password: `reveal_endpoint_password` (through
//!   [`read_endpoint_password`]), `export_config_deeplink_local` and `copy_file` for profile
//!   sources (through [`read_text_with_password`]), and the `session_override` spawn seam (38-07).
//! - Readers that must not need it: `commands/ping.rs`, the network and egress checks,
//!   `routing_rules.rs`, `incident_report.rs`, `diagnostics.rs`, `connectivity.rs`,
//!   `drop_journal.rs`.
//! - Allow-listed writers of the key: `apply_config_edit` and `strip_endpoint_password` in
//!   `commands/config.rs`.
//!
//! ## Reader list
//!
//! - `commands/config.rs`: `read_client_config` (the only reader that may write: the DHCP-port
//!   patch), `auto_detect_config`
//! - `commands/config.rs`: `reveal_endpoint_password` (through [`read_endpoint_password`], a
//!   [`ProfileGuard`]; the only path that returns the VPN password to the webview)
//! - `commands/ping.rs`: `config_dial_ip`, `ask_lost_server`, `endpoint_address_for_config`,
//!   `ping_config_endpoint`
//! - `commands/deeplink_local.rs`: `export_config_deeplink_local` (through
//!   [`read_text_with_password`])
//! - `commands/config.rs`: `copy_file` for a profile directly in the data root (through
//!   [`read_text_with_password`]; any other allowed source is copied byte for byte)
//! - `diagnostics.rs`: `collect_system_info`
//! - `session_override.rs`: `session_override::prepare_spawn_config` (through
//!   [`read_text_with_password`]; writes the copy into the protected runtime folder)
//! - `sidecar.rs`: `spawn_trusttunnel` (policy metadata before the spawn)
//! - `routing_rules.rs`: `resolve_and_apply_reporting` (through a [`ProfileGuard`])
//! - `commands/manifest.rs`: `summarize_unchecked`, `migrate_to_manifest`, `adopt_orphans_in_dir`,
//!   `add_entry_named`
//! - `data_adoption.rs`: `is_server_config`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::commands::paths::{canonical_file, validate_app_path};

type LockMap = Mutex<HashMap<PathBuf, &'static Mutex<()>>>;

/// Stable code for "the profile file could not be read".
pub const READ_FAILED: &str = "PROFILE_READ_FAILED";
/// Stable code for "the profile file does not parse as TOML".
pub const PARSE_FAILED: &str = "PROFILE_PARSE_FAILED";
/// Stable code for "a profile already exists at the path a new one was to be created at".
pub const EXISTS: &str = "PROFILE_EXISTS";
/// Stable code prefix for "the new profile could not be written" (`PROFILE_WRITE_FAILED|<kind>`).
pub const WRITE_FAILED: &str = "PROFILE_WRITE_FAILED";

/// Map key for a path: the canonical path when the file exists, else the canonical parent plus
/// the file name (a file about to be created), else the raw path.
fn lock_key(path: &Path) -> PathBuf {
    if let Ok(canon) = canonical_file(path) {
        return canon;
    }
    match (
        path.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        path.file_name(),
    ) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// One mutex per profile path. The map only grows by the number of distinct profile files the
/// process touches, which is small; each mutex is leaked on purpose so a [`ProfileGuard`] can
/// hold it without borrowing the map.
pub(crate) fn lock_for(path: &Path) -> &'static Mutex<()> {
    static LOCKS: OnceLock<LockMap> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(lock_key(path))
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

fn validate(path: &Path) -> Result<(), String> {
    validate_app_path(&path.to_string_lossy())
}

fn read_locked(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{READ_FAILED}|{:?}", e.kind()))
}

fn parse_toml(text: &str) -> Result<toml_edit::DocumentMut, String> {
    text.parse()
        .map_err(|_: toml_edit::TomlError| PARSE_FAILED.to_string())
}

/// Test seam for lost-update races (SEC-04, T-35-08): runs once, right after a [`ProfileGuard`]
/// for the armed path has parsed the profile, so a test can park a writer at the exact point
/// where a concurrent write used to be lost. It lives here, not in the callers, so no
/// `#[cfg(test)]` item sits in the production half of `routing_rules.rs` (the source-text guards
/// there trim at the first one).
#[cfg(test)]
type ReadHook = (PathBuf, std::sync::Arc<dyn Fn() + Send + Sync>);
#[cfg(test)]
static READ_HOOK: Mutex<Option<ReadHook>> = Mutex::new(None);

/// Arm the one-shot hook for `path` (replaces any earlier one).
#[cfg(test)]
pub(crate) fn arm_read_hook(path: &Path, hook: std::sync::Arc<dyn Fn() + Send + Sync>) {
    *READ_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some((lock_key(path), hook));
}

#[cfg(test)]
pub(crate) fn clear_read_hook() {
    *READ_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
fn fire_read_hook(path: &Path) {
    let hook = {
        let mut slot = READ_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some((armed, _)) if *armed == lock_key(path) => slot.take().map(|(_, f)| f),
            _ => None,
        }
    };
    if let Some(f) = hook {
        f();
    }
}

// Test seam: what another program does to the file right after `read_text_with_password` has read
// it, on this thread only.
#[cfg(test)]
thread_local! {
    static AFTER_THE_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_the_read_for_test() {
    if let Some(act) = AFTER_THE_READ.with(|slot| slot.borrow_mut().take()) {
        act();
    }
}

/// A held profile lock. Use it when a read, a computation that depends on what was read, and the
/// write must be one step (the routing apply reads `vpn_mode`, computes the exclusions and writes
/// the profile back). The lock is released when the guard is dropped.
///
/// Deadlock rule: `std::sync::Mutex` is not re-entrant. While a guard for a path is alive, use
/// only the guard's methods for that path; calling `read_text`, `update_text`, `update_toml` or
/// `lock` on the same path from the same thread blocks forever.
pub struct ProfileGuard {
    path: PathBuf,
    _held: MutexGuard<'static, ()>,
}

/// Validate `path` against the data root and take its lock.
pub fn lock(path: &Path) -> Result<ProfileGuard, String> {
    validate(path)?;
    let held = lock_for(path).lock().unwrap_or_else(|e| e.into_inner());
    Ok(ProfileGuard {
        path: path.to_path_buf(),
        _held: held,
    })
}

impl ProfileGuard {
    /// Read the profile text. A failed read is `PROFILE_READ_FAILED`, never an empty fallback.
    pub fn read_text(&self) -> Result<String, String> {
        read_locked(&self.path)
    }

    /// Read and parse the profile. A parse failure is `PROFILE_PARSE_FAILED`.
    pub fn read_toml(&self) -> Result<toml_edit::DocumentMut, String> {
        let doc = parse_toml(&self.read_text()?)?;
        #[cfg(test)]
        fire_read_hook(&self.path);
        Ok(doc)
    }

    /// Atomically replace the profile with `text`. A profile directly in the data root first goes
    /// through [`protect_text`]: its password is stored and left out of the written text, and a
    /// failed write puts the stored value back ([`write_protected`]).
    pub fn write_text(&self, text: &str) -> Result<(), String> {
        write_protected(
            &self.path,
            text.as_bytes(),
            crate::commands::manifest::write_bytes_atomic,
        )
    }

    /// [`Self::write_text`] for the one edit of the app itself that changes the endpoint: the
    /// server's IPv6 address (`commands/profile_ipv6.rs`). `before` is the text this guard read and
    /// `text` is made from it. The binding of the stored password moves on to the endpoint of
    /// `text`, and only when the password belonged to `before`: a password that is held back stays
    /// held back (SEC-BIND-01, R-09).
    ///
    /// When the binding cannot be stored the profile gets `before` back and the error is returned:
    /// otherwise the app's own edit would cost the user a typed password.
    pub fn write_text_moving_binding(&self, before: &str, text: &str) -> Result<(), String> {
        use crate::secret_store::{self, SecretKind};
        let (old, new) = (parse_toml(before)?, parse_toml(text)?);
        // A text that brings a password binds it on its own (`protect_text`).
        let follows = is_profile_file(&self.path)
            && endpoint_password(&new).is_none()
            && matches!(stored_password(&self.path, &old), Resolved::Password(_));
        self.write_text(text)?;
        if !follows {
            return Ok(());
        }
        let key = vpn_secret_key(&self.path);
        secret_store::put_verified(SecretKind::VpnEndpoint, &key, &endpoint_id(&new)).inspect_err(
            |_| {
                let _ = self.write_text(before);
            },
        )
    }

    /// Atomically replace the profile with `text`, exactly as given: no protect pass. Only the
    /// absorb step uses it, because the text it writes is the already-stripped document (D-04).
    fn write_text_raw(&self, text: &str) -> Result<(), String> {
        crate::commands::manifest::write_bytes_atomic(&self.path, text.as_bytes())
    }
}

/// The VPN password of a profile; `None` when neither the file nor the store has one.
///
/// D-13 / D-15: the only code that turns a profile path into its password for the reveal. The
/// frontend gets the password through this helper and nowhere else (the view data is stripped of
/// it). Since 38-05 the body is [`resolve_password`]; the signature and the error codes are
/// unchanged. Errors are the stable `PROFILE_READ_FAILED|<kind>` / `PROFILE_PARSE_FAILED` codes,
/// never a path or file text, and this function logs nothing (D-29).
pub fn read_endpoint_password(path: &Path) -> Result<Option<String>, String> {
    resolve_password(path)
}

/// Key of a profile's VPN password in the secret store: `"vpn|"` plus the profile file name,
/// lower-cased with [`str::to_lowercase`] (full Unicode).
///
/// Design choice (ratified in the phase context): the file name, not the manifest id. The
/// manifest id carries a time salt (research A9), and keying by it would force the manifest lock
/// inside the profile lock, against the lock order at the top of this file. A rename keeps the
/// file name, so it keeps the secret. The folder is not part of the key: only a profile directly
/// in the data root ([`is_profile_file`]) has a stored password. The writers store none for any
/// other path, the resolver asks the store for none and [`forget_password`] deletes none, so a
/// file in a sub-folder never picks up or removes the entry of the root profile with the same
/// name. `add_config` no longer adds such a file, and an entry from an earlier build is moved into
/// the root at startup (`manifest::move_tracked_profiles_into_root`). The
/// name is lower-cased because Windows file names are case-insensitive.
pub fn vpn_secret_key(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    format!("vpn|{name}")
}

/// Digest of what decides where the password of a profile goes and how the receiver proves itself
/// (SEC-BIND-01): `hostname`, `custom_sni`, `certificate`, `skip_verification` and `addresses` of
/// `[endpoint]`. The test `every_endpoint_key_of_the_core_is_sorted` fails when the core learns a
/// key that is neither here nor known not to matter.
///
/// Spelling does not count, so a harmless edit never costs a typed password: spaces around a value,
/// the letter case of names, white space inside the certificate, the order of the addresses, and an
/// absent key against its default. A value of another type is taken as it is written: the core reads
/// `skip_verification = 1` as yes, so it must never pass for `false`.
///
/// `v1` names this set of fields, so that a later build can tell these digests from its own.
fn endpoint_id(doc: &toml_edit::DocumentMut) -> String {
    use sha2::{Digest, Sha256};
    const EMPTY: &str = "text:";
    let field = |key: &str| doc.get("endpoint").and_then(|endpoint| endpoint.get(key));
    let as_written = |raw: String| format!("written:{}", raw.trim());
    let name = |value: &str| value.trim().to_ascii_lowercase();
    let text = |key: &str, plain: &dyn Fn(&str) -> String| match field(key) {
        None => EMPTY.to_string(),
        Some(item) => match item.as_str() {
            Some(value) => format!("{EMPTY}{}", plain(value)),
            None => as_written(item.to_string()),
        },
    };
    let skip = match field("skip_verification") {
        None => false.to_string(),
        Some(item) => match item.as_bool() {
            Some(value) => value.to_string(),
            None => as_written(item.to_string()),
        },
    };
    let mut addresses: Vec<String> = match field("addresses") {
        None => Vec::new(),
        Some(item) => match item.as_array() {
            Some(list) => list
                .iter()
                .map(|value| match value.as_str() {
                    Some(address) => format!("{EMPTY}{}", name(address)),
                    None => as_written(value.to_string()),
                })
                .collect(),
            None => vec![as_written(item.to_string())],
        },
    };
    // The core passes over an empty entry.
    addresses.retain(|address| address != EMPTY);
    addresses.sort();
    addresses.dedup();
    let fixed = [
        text("hostname", &name),
        text("custom_sni", &name),
        text("certificate", &|pem| pem.split_whitespace().collect()),
        skip,
    ];
    let mut hash = Sha256::new();
    for part in fixed.iter().chain(&addresses) {
        // The length keeps the end of one value from being read as the start of the next.
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let mut id = String::from("v1:");
    for byte in hash.finalize() {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// What the store held under a profile's key before [`store_bound`] wrote to it.
struct StoredBefore {
    password: crate::secret_store::Lookup,
    endpoint: crate::secret_store::Lookup,
}

/// Store `value` as the password of the profile behind `key` and bind it to `endpoint`
/// ([`endpoint_id`]). On an error the store holds what it held before, as far as it lets itself be
/// written.
///
/// The password goes first. If the app stops between the two writes, the new password lies next to
/// the old binding and the app asks for it; the other order would leave the old password bound to
/// the new endpoint.
fn store_bound(key: &str, value: &str, endpoint: &str) -> Result<StoredBefore, String> {
    use crate::secret_store::{self, SecretKind};
    let before = StoredBefore {
        password: secret_store::get(SecretKind::VpnPassword, key),
        endpoint: secret_store::get(SecretKind::VpnEndpoint, key),
    };
    secret_store::put_verified(SecretKind::VpnPassword, key, value)?;
    match secret_store::put_verified(SecretKind::VpnEndpoint, key, endpoint) {
        Ok(()) => Ok(before),
        Err(error) => {
            put_back(key, before);
            Err(error)
        }
    }
}

/// Give the store back what it held under `key`: the old value, or no entry when there was none.
///
/// The order is the point: a step can fail and the app can stop between two of them, and the old
/// password must not lie next to the new binding then, not even for a moment. So its own binding
/// comes back first, and the old password only after that. When the old password cannot be written,
/// the new one goes too, because the binding beside it is not its own. Whatever could not be read
/// before (`Unavailable`) is not known, so nothing is put back and the new pair stays together.
///
/// A failed put-back is ignored: the caller reports the error that led here. D-29: nothing is
/// logged.
fn put_back(key: &str, before: StoredBefore) {
    use crate::secret_store::{self, Lookup, SecretKind};
    let binding_is_back = || match &before.endpoint {
        Lookup::Found(value) => {
            secret_store::put_verified(SecretKind::VpnEndpoint, key, value).is_ok()
        }
        Lookup::Missing => secret_store::delete(SecretKind::VpnEndpoint, key).is_ok(),
        Lookup::Unavailable => false,
    };
    match &before.password {
        Lookup::Found(value) => {
            if binding_is_back()
                && secret_store::put_verified(SecretKind::VpnPassword, key, value).is_err()
            {
                let _ = secret_store::delete(SecretKind::VpnPassword, key);
            }
        }
        // Nothing to bring back: the new password leaves before the binding it came with.
        Lookup::Missing => {
            if secret_store::delete(SecretKind::VpnPassword, key).is_ok() {
                binding_is_back();
            }
        }
        Lookup::Unavailable => {}
    }
}

/// Remove both entries of a profile. The password first, and the binding only after it is gone: a
/// password that outlives its binding would be bound to the next file that gets the name.
fn delete_stored(key: &str) -> Result<(), String> {
    use crate::secret_store::{self, SecretKind};
    secret_store::delete(SecretKind::VpnPassword, key)?;
    secret_store::delete(SecretKind::VpnEndpoint, key)
}

/// What a profile's password is good for, decided for exactly the document that was read. No
/// `Debug`: it holds the password (D-29).
pub enum Resolved {
    /// The password, which may go to the endpoint of that document.
    Password(String),
    /// Neither the file nor the store has a usable one (D-06).
    Missing,
    /// SEC-BIND-01: the store has one, but it was stored for another endpoint, so the file was
    /// changed outside the app. The value is not returned to anybody.
    HeldBack,
}

/// The stored password of the data-root profile `path`, for the endpoint `doc` names.
///
/// An entry without a binding comes from a build before Phase 43.1: it is bound here to what the
/// profile says now, so nobody types a password after the update. [`absorb_all_in`] does this for
/// every profile at the first start, which leaves this read nothing but an entry that could not be
/// bound then. A process without elevation cannot bring the state about: it cannot delete the
/// binding. A binding that is there but cannot be read holds the password back.
fn stored_password(path: &Path, doc: &toml_edit::DocumentMut) -> Resolved {
    use crate::secret_store::{self, Lookup, SecretKind};
    let key = vpn_secret_key(path);
    let value = match secret_store::get(SecretKind::VpnPassword, &key) {
        Lookup::Found(value) => value,
        Lookup::Missing => return Resolved::Missing,
        Lookup::Unavailable => {
            eprintln!("[secrets] stored profile password unavailable");
            return Resolved::Missing;
        }
    };
    let endpoint = endpoint_id(doc);
    match secret_store::get(SecretKind::VpnEndpoint, &key) {
        Lookup::Found(bound) if bound == endpoint => Resolved::Password(value),
        Lookup::Missing => {
            let _ = secret_store::put_verified(SecretKind::VpnEndpoint, &key, &endpoint);
            Resolved::Password(value)
        }
        Lookup::Found(_) | Lookup::Unavailable => {
            eprintln!("[secrets] stored profile password held back: another endpoint");
            Resolved::HeldBack
        }
    }
}

/// The one function that turns a profile path into its VPN password (E-02).
///
/// E-05: both sources are accepted. A non-empty `[endpoint].password` in the file wins; otherwise
/// the protected store is asked, for a profile directly in the data root only (E-08). D-06: a
/// missing or unavailable store entry is `None`, never an error and never an empty password. So is
/// a stored password that belongs to another endpoint; [`resolve`] tells the two apart. Errors are
/// the stable `PROFILE_READ_FAILED|<kind>` / `PROFILE_PARSE_FAILED` codes, never a path (D-29).
pub fn resolve_password(path: &Path) -> Result<Option<String>, String> {
    Ok(match resolve(path)? {
        Resolved::Password(value) => Some(value),
        Resolved::Missing | Resolved::HeldBack => None,
    })
}

/// [`resolve_password`] with the reason when there is none, for a caller that has to name it: a
/// refused connect and the password field of the editor. Takes the profile lock once.
pub fn resolve(path: &Path) -> Result<Resolved, String> {
    let guard = lock(path)?;
    let doc = guard.read_toml()?;
    Ok(resolve_doc(&guard, path, &doc))
}

/// [`resolve`] for a document that `guard` has read.
///
/// Lock rule (restated from [`ProfileGuard`], the lock is a `std` mutex and not re-entrant): while
/// `guard` is alive, use only the guard's own methods and `secret_store` calls, which take no
/// profile lock. Never call `read_text`, `update_text`, `update_toml`, `lock` or any later helper
/// that takes a path and locks it for the same path.
///
/// E-04: a non-empty file password is absorbed here, on the guard already held (every read
/// migrates what it finds): [`absorb_doc`] stores it and strips it from the file, and the value is
/// returned either way. `doc` stays as it was before the strip.
///
/// SEC-BIND-01: the answer is good for `doc` alone. The lock holds back the app's own writers and
/// nobody else, so a caller that puts the password into a document or hands it on with one must use
/// this very `doc`, never a second read of the file.
fn resolve_doc(guard: &ProfileGuard, path: &Path, doc: &toml_edit::DocumentMut) -> Resolved {
    if let Some(p) = endpoint_password(doc) {
        absorb_doc(guard, path, doc.clone(), &p);
        return Resolved::Password(p);
    }
    // The key is the file name alone (`vpn_secret_key`): a file that is not directly in the data
    // root has no entry of its own and must not read the root profile's one (E-08). `add_config`
    // no longer adds a sub-folder file; an entry from an earlier build is moved into the root at
    // startup.
    if !is_profile_file(path) {
        return Resolved::Missing;
    }
    stored_password(path, doc)
}

/// The profile text with `[endpoint].password` filled in from [`resolve_password`] (E-02, E-14).
///
/// For export, Save-As and the deep link: the result is what a connectable copy of the profile
/// holds. When the file already carries the resolved value, or nothing resolves, the file text is
/// returned unchanged, byte for byte. Otherwise the password is set on the parsed document, so
/// comments, key order and every other key survive. The one write is the resolver's absorb (E-04):
/// a plain-text password in a data-root profile is moved into the store and stripped from the
/// file, and the text returned here still carries it. Errors are the stable
/// `PROFILE_READ_FAILED|<kind>` / `PROFILE_PARSE_FAILED` codes, never a path. Takes the profile
/// lock once (lock rule at [`ProfileGuard`]) and resolves through [`resolve_doc`] on that same
/// guard.
///
/// SEC-BIND-01: the file is read once. The password is released for the endpoint of `doc` and put
/// into that same `doc`; with a second read a process that swaps the file in between would get the
/// password put into its own endpoint.
pub fn read_text_with_password(path: &Path) -> Result<String, String> {
    let guard = lock(path)?;
    let text = guard.read_text()?;
    let mut doc = parse_toml(&text)?;
    #[cfg(test)]
    after_the_read_for_test();
    let in_file = doc
        .get("endpoint")
        .and_then(|e| e.get("password"))
        .and_then(|p| p.as_str())
        .map(str::to_string);
    let resolved = match resolve_doc(&guard, path, &doc) {
        Resolved::Password(value) => value,
        Resolved::Missing | Resolved::HeldBack => return Ok(text),
    };
    if in_file.as_deref() == Some(resolved.as_str()) {
        return Ok(text);
    }
    let endpoint = doc.entry("endpoint").or_insert_with(toml_edit::table);
    match endpoint.as_table_like_mut() {
        Some(table) => {
            table.insert("password", toml_edit::value(resolved));
            Ok(doc.to_string())
        }
        // `endpoint` is not a table: there is nothing to put a password into.
        None => Ok(text),
    }
}

/// Does the profile FILE itself hold a non-empty `[endpoint].password`? The store is not asked.
///
/// Only for the spawn seam's last-resort rule (38-07): the real file may start the core when no
/// runtime copy can be written only if it can start the core by itself. It is not a second
/// password reader: nothing here returns the value, and an unreadable or unparsable file is
/// `false`. Takes the profile lock once (lock rule at [`ProfileGuard`]); logs nothing (D-29).
pub fn file_holds_password(path: &Path) -> bool {
    let Ok(guard) = lock(path) else {
        return false;
    };
    let Ok(doc) = guard.read_toml() else {
        return false;
    };
    doc.get("endpoint")
        .and_then(|e| e.get("password"))
        .and_then(|p| p.as_str())
        .is_some_and(|p| !p.is_empty())
}

/// The non-empty `[endpoint].password` string of a parsed profile, if it has one.
fn endpoint_password(doc: &toml_edit::DocumentMut) -> Option<String> {
    doc.get("endpoint")
        .and_then(|e| e.get("password"))
        .and_then(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// Remove `[endpoint].password` from a parsed profile.
fn remove_endpoint_password(doc: &mut toml_edit::DocumentMut) {
    if let Some(table) = doc.get_mut("endpoint").and_then(|e| e.as_table_like_mut()) {
        table.remove("password");
    }
}

// Test seam: the folder whose direct children count as profiles, on this thread only. The shared
// sandbox data root is also written by tests of other modules, so a test that migrates or lists
// profiles points this at a folder of its own.
#[cfg(test)]
thread_local! {
    static ROOT_FOR_TEST: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_profile_root_for_test(root: Option<PathBuf>) {
    ROOT_FOR_TEST.with(|r| *r.borrow_mut() = root);
}

/// Test support for the per-writer E-01 tests of other modules: makes `root` the profile root of
/// this thread and, on drop (also after a panic), removes the stored password of every profile
/// directly in it, so no test leaves an entry in the shared sandbox store.
#[cfg(test)]
pub(crate) struct TestProfileRoot(PathBuf);

#[cfg(test)]
impl TestProfileRoot {
    pub(crate) fn new(root: &Path) -> Self {
        set_profile_root_for_test(Some(root.to_path_buf()));
        TestProfileRoot(root.to_path_buf())
    }
}

#[cfg(test)]
impl Drop for TestProfileRoot {
    fn drop(&mut self) {
        // Forget while the root is still set: `forget_password` acts only on data-root profiles.
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = forget_password(&entry.path());
            }
        }
        set_profile_root_for_test(None);
    }
}

/// Test support: removes what the store holds for the profile name of `path`, wherever the file is.
#[cfg(test)]
pub(crate) fn drop_stored_for_test(path: &Path) {
    let _ = delete_stored(&vpn_secret_key(path));
}

/// Test support: the profile file at `path` holds no `[endpoint].password` and does not contain
/// `expected` anywhere, and the store holds `expected` under the file's key (E-01), bound to the
/// endpoint the file names (SEC-BIND-01).
#[cfg(test)]
pub(crate) fn assert_stripped_and_stored(path: &Path, expected: &str) {
    let text = std::fs::read_to_string(path).expect("the written profile reads back");
    let doc = parse_toml(&text).expect("the written profile parses");
    assert!(
        endpoint_password(&doc).is_none() && !text.contains(expected),
        "the profile file still carries its password"
    );
    assert_eq!(
        crate::secret_store::get(
            crate::secret_store::SecretKind::VpnPassword,
            &vpn_secret_key(path)
        ),
        crate::secret_store::Lookup::Found(expected.to_string()),
        "the store does not hold the password"
    );
    assert_eq!(
        crate::secret_store::get(
            crate::secret_store::SecretKind::VpnEndpoint,
            &vpn_secret_key(path)
        ),
        crate::secret_store::Lookup::Found(endpoint_id(&doc)),
        "the password is not bound to the endpoint of the file"
    );
}

/// The folder whose direct children are profile files: the data root.
fn profile_root() -> PathBuf {
    #[cfg(test)]
    if let Some(root) = ROOT_FOR_TEST.with(|r| r.borrow().clone()) {
        return root;
    }
    crate::ssh::user_data_dir()
}

/// Is `name` a profile file name: `*.toml` or `*.toml.recovered`, in any letter case (E-05)?
///
/// The one profile test of the writers and the resolver ([`is_profile_file`]), the startup absorb
/// ([`absorb_all_in`]) and the orphan sweep ([`sweep_orphans_in`]). A password is stored only for
/// a name the sweep counts as live, so the sweep can never delete the password of a file that
/// still exists (T-38-31). A file of another kind (a `client.conf` an earlier build imported under
/// its own name; an import is now always stored as `*.toml`) is not a profile and keeps its
/// password in the file. A file of another kind that a saved connection points to is renamed to a
/// profile name at startup (`manifest::move_tracked_profiles_into_root`), and an untracked one
/// keeps whatever it holds.
pub(crate) fn is_profile_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_lowercase();
    name.ends_with(".toml") || name.ends_with(".toml.recovered")
}

/// Is `path` a profile file directly inside the data root? Only those keep their password in the
/// protected store (E-08): an export staged in a sub-folder or written to a path the user picked
/// is a connectable copy and keeps the password in the file, and so does a file whose name is not
/// a profile name ([`is_profile_name`]). The comparison is canonical on both sides, so a link or a
/// `..` cannot make a foreign file look like a profile.
pub(crate) fn is_profile_file(path: &Path) -> bool {
    let Ok(root) = std::fs::canonicalize(profile_root()) else {
        return false;
    };
    let key = lock_key(path);
    key.parent() == Some(root.as_path()) && key.file_name().is_some_and(is_profile_name)
}

// Test seam: make `rename_no_replace` fail on this thread only.
#[cfg(test)]
thread_local! {
    static RENAME_FAILS_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_rename_fails_for_test(fails: bool) {
    RENAME_FAILS_FOR_TEST.with(|f| f.set(fails));
}

/// Rename `from` to `to` inside one folder and never replace an existing `to` (WR-02, T-38-60).
///
/// `std::fs::rename` replaces its target, which would overwrite another profile and orphan its
/// stored password. On Windows this is `MoveFileExW` with no flags: an atomic rename within one
/// volume that fails with `AlreadyExists` when `to` exists. Elsewhere it is a hard link followed by
/// removing the old name, which also refuses an existing target. Content is never touched.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if RENAME_FAILS_FOR_TEST.with(|f| f.get()) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let wide = |p: &Path| -> Vec<u16> {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let (from_w, to_w) = (wide(from), wide(to));
        // SAFETY: both buffers are NUL-terminated UTF-16 strings that outlive the call, and flags
        // 0 means no replace, no copy fallback and no delayed move.
        let moved = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), 0) };
        if moved == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(from, to)?;
        std::fs::remove_file(from)
    }
}

/// Rename a saved connection's file to a profile name in `dir`, the first free `<stem>.toml`,
/// `<stem>-2.toml` ... `<stem>-999.toml`, and return the new path (WR-02, D-01, E-05).
///
/// Renames rather than copies (D-07): no second plain-text copy is left behind. It never replaces
/// a file: a taken name moves on to the next. `src` must be a regular file (a link is refused)
/// that parses as TOML and holds an `[endpoint]` table, so `configs.json` or a log can never be
/// renamed through a path handed in; anything else is `INVALID_SOURCE_PATH` and nothing is touched.
/// The stem is the file stem with one trailing `.toml` (any letter case) removed, or `config` when
/// nothing is left, the naming scheme of `copy_config_to_app_dir_in`.
///
/// Lock order: the profile lock of `src` first, then the lock of each candidate name, both held
/// across the attempt and released before returning. It stores, strips and logs nothing: the caller
/// strips the password only after the manifest points at the new name (D-04, D-29). Errors are
/// stable codes: `INVALID_SOURCE_PATH`, `PROFILE_READ_FAILED|<kind>`,
/// `PROFILE_WRITE_FAILED|<kind>` and `CONFIG_NAME_UNAVAILABLE`.
pub(crate) fn rename_to_profile_name(dir: &Path, src: &Path) -> Result<PathBuf, String> {
    const INVALID: &str = "INVALID_SOURCE_PATH";
    if !std::fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_file()) {
        return Err(INVALID.to_string());
    }
    let guard = lock(src).map_err(|_| INVALID.to_string())?;
    let doc = parse_toml(&guard.read_text()?).map_err(|_| INVALID.to_string())?;
    if !doc.get("endpoint").is_some_and(|e| e.is_table_like()) {
        return Err(INVALID.to_string());
    }
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let has_toml_tail = stem
        .len()
        .checked_sub(".toml".len())
        .and_then(|at| stem.get(at..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(".toml"));
    let stem = if has_toml_tail {
        stem[..stem.len() - ".toml".len()].to_string()
    } else {
        stem
    };
    let stem = if stem.is_empty() {
        "config".to_string()
    } else {
        stem
    };
    let names = std::iter::once(format!("{stem}.toml"))
        .chain((2..=999).map(|n| format!("{stem}-{n}.toml")));
    for name in names {
        let candidate = dir.join(name);
        let _held = lock_for(&candidate)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match rename_no_replace(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{WRITE_FAILED}|{:?}", e.kind())),
        }
    }
    Err("CONFIG_NAME_UNAVAILABLE".to_string())
}

/// The code part of a store error (`SECRET_X|Kind` becomes `SECRET_X`).
fn code_of(error: &str) -> &str {
    error.split('|').next().unwrap_or("")
}

/// What [`protect_text`] did with a text.
struct Protected {
    text: String,
    /// `Some` when the password was stored and left out of `text`: what the store held under the
    /// key before, so a writer whose file write then fails can put it back ([`put_back`]).
    stored: Option<StoredBefore>,
}

/// The text a data-root profile writer must write instead of `text` (SEC-07, D-01, E-01).
///
/// The single chokepoint of every profile writer ([`ProfileGuard::write_text`], so
/// [`update_text`] and [`update_toml`]; [`create_file_in`], so [`write_new`]; and
/// [`create_new_in`]). When `destination` is a profile directly in the data root and the text has
/// a non-empty `[endpoint].password`, the password is stored under [`vpn_secret_key`], bound to the
/// endpoint of the same text ([`store_bound`]), and the returned text is the same document without
/// that key. Comments, key order and every other key survive (`toml_edit`).
///
/// - D-04 order: the key is removed only after `secret_store::put_verified` returned `Ok` (stored,
///   read back, compared). On a store failure the text comes back unchanged, so the profile keeps
///   its password and keeps connecting, and the failure is noted for the D-05 warning.
/// - A text that does not parse comes back unchanged and stores nothing: nothing silently becomes
///   empty. An empty password is not a password and is left as it is.
/// - E-08: a destination that is not directly in the data root gets its text back unchanged,
///   password included.
/// - A text that holds no password stores nothing, so an edit of an already-stripped file never
///   touches the stored value, nor the endpoint it belongs to (SEC-BIND-01).
/// - Rare split: the store write succeeded and the file write that follows fails. The writer
///   ([`write_protected`]) then puts back what the store held before, or removes the entry when it
///   held none, so the store matches the file the failed write left as it was. A put-back that
///   fails, or a store that could
///   not be read before the write, keeps the new value: a file that still holds its plain-text
///   password wins at the next absorb (E-04), but the old value of an already-stripped file is
///   then lost. The app stopping between the store write and the file write ends the same way.
/// - D-07: no plain-text copy of a stored password is kept anywhere.
/// - D-29: nothing is logged; a failure carries only a stable code.
fn protect_text(destination: &Path, text: &str) -> Protected {
    use crate::secret_store::{self, MigrationKind};
    let unchanged = || Protected {
        text: text.to_string(),
        stored: None,
    };
    if !is_profile_file(destination) {
        return unchanged();
    }
    let Ok(mut doc) = parse_toml(text) else {
        return unchanged();
    };
    let Some(value) = endpoint_password(&doc) else {
        return unchanged();
    };
    match store_bound(&vpn_secret_key(destination), &value, &endpoint_id(&doc)) {
        Ok(before) => {
            remove_endpoint_password(&mut doc);
            Protected {
                text: doc.to_string(),
                stored: Some(before),
            }
        }
        Err(error) => {
            secret_store::note_migration_failure(MigrationKind::Vpn, code_of(&error));
            unchanged()
        }
    }
}

/// [`protect_text`] for a writer that has bytes: the bytes to write, and [`Protected::stored`].
/// Bytes that are not UTF-8 text are not a profile and come back as given.
fn protect_bytes(destination: &Path, bytes: &[u8]) -> (Vec<u8>, Option<StoredBefore>) {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let protected = protect_text(destination, text);
            (protected.text.into_bytes(), protected.stored)
        }
        Err(_) => (bytes.to_vec(), None),
    }
}

/// Write the [`protect_text`]ed `bytes` to `destination` with `write`, the profile lock already
/// held. When `write` fails after a password was stored, the store gets back what it held before
/// ([`put_back`]): the failed write left the file as it was, and an already-stripped file depends
/// on that old stored value.
fn write_protected(
    destination: &Path,
    bytes: &[u8],
    write: impl FnOnce(&Path, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let (bytes, stored) = protect_bytes(destination, bytes);
    let result = write(destination, &bytes);
    if let (Err(_), Some(before)) = (&result, stored) {
        put_back(&vpn_secret_key(destination), before);
    }
    result
}

/// What [`absorb_doc`] did.
#[derive(Debug, PartialEq, Eq)]
enum Absorbed {
    /// Nothing to do: no password in the file, or not a data-root profile (E-08).
    Skipped,
    /// Stored and stripped from the file.
    Done,
    /// The store or the strip write failed: the file keeps its password and the failure is noted.
    Kept,
}

/// Store the file's password and strip it from the file, on the guard the caller holds (E-04).
///
/// Lock rule: this works only through `guard` and `secret_store` calls, which take no profile
/// lock. It must never call [`absorb_password`], [`lock`], [`read_text`], [`update_text`] or
/// [`update_toml`] for the same path: the profile lock is a `std` mutex and taking it twice on one
/// thread deadlocks (see [`ProfileGuard`]).
///
/// D-04: the file value wins over a different stored value (it is the newer one: a hand edit or an
/// Explorer copy), the strip is written only after [`store_bound`] returned `Ok`, and on a failure
/// of either step the file keeps its password. `doc` is the document `guard` read under the same
/// lock, so the text written is that document minus the password and nothing else, and the password
/// is bound to the endpoint that stood next to it (SEC-BIND-01).
fn absorb_doc(
    guard: &ProfileGuard,
    path: &Path,
    mut doc: toml_edit::DocumentMut,
    value: &str,
) -> Absorbed {
    use crate::secret_store::{self, MigrationKind};
    if !is_profile_file(path) {
        return Absorbed::Skipped;
    }
    if let Err(error) = store_bound(&vpn_secret_key(path), value, &endpoint_id(&doc)) {
        secret_store::note_migration_failure(MigrationKind::Vpn, code_of(&error));
        return Absorbed::Kept;
    }
    remove_endpoint_password(&mut doc);
    match guard.write_text_raw(&doc.to_string()) {
        Ok(()) => Absorbed::Done,
        Err(_) => {
            // The store holds the value and the file still does: the file wins at the next absorb.
            secret_store::note_migration_failure(MigrationKind::Vpn, WRITE_FAILED);
            Absorbed::Kept
        }
    }
}

/// [`absorb_password`] on a guard the caller already holds, with what happened to the file.
fn absorb_with_guard(
    guard: &ProfileGuard,
    path: &Path,
) -> Result<(Option<String>, Absorbed), String> {
    let doc = guard.read_toml()?;
    match endpoint_password(&doc) {
        Some(value) => {
            let outcome = absorb_doc(guard, path, doc, &value);
            Ok((Some(value), outcome))
        }
        None => Ok((None, Absorbed::Skipped)),
    }
}

/// Move a profile's plain-text password into the protected store and out of the file (E-04).
///
/// Returns the password the file held (`None` when it held none). Under the profile lock: the
/// value is stored (the file wins over a different stored value), read back, and only then removed
/// from the file. When the store fails the file is left as it was, the failure is noted for the
/// D-05 warning, and the file's value is still returned. Errors are the stable
/// `PROFILE_READ_FAILED|<kind>` / `PROFILE_PARSE_FAILED` codes, never a path. A file with no
/// password is not written, so a second call changes nothing (no mtime change).
pub fn absorb_password(path: &Path) -> Result<Option<String>, String> {
    let guard = lock(path)?;
    absorb_with_guard(&guard, path).map(|(value, _)| value)
}

/// Bind the stored password of a profile that has none in its file to the endpoint the file names,
/// when an earlier build stored it without one (43.1 D-06). An entry that has a binding, readable or
/// not, is left alone. A failure changes nothing: the first read tries again ([`stored_password`]).
fn bind_unbound(guard: &ProfileGuard, path: &Path) {
    use crate::secret_store::{self, Lookup, SecretKind};
    let key = vpn_secret_key(path);
    if !is_profile_file(path)
        || secret_store::get(SecretKind::VpnPassword, &key) == Lookup::Missing
        || secret_store::get(SecretKind::VpnEndpoint, &key) != Lookup::Missing
    {
        return;
    }
    if let Ok(doc) = guard.read_toml() {
        let _ = secret_store::put_verified(SecretKind::VpnEndpoint, &key, &endpoint_id(&doc));
    }
}

/// Absorb every profile directly in the data root: `*.toml` and `*.toml.recovered` (E-05), and bind
/// the stored passwords of an earlier build to their endpoints ([`bind_unbound`]).
///
/// Runs at startup before anything can connect (the resolver accepts plain text meanwhile, so a
/// profile that could not be absorbed still connects). Never recurses and never follows a link.
/// Idempotent: a second run reads the files and writes nothing. Returns the number of profiles
/// that could not be absorbed (store or write failure, unreadable file); each is also noted for
/// the D-05 warning. A file that does not parse is skipped without a count: it cannot be known to
/// hold a password. D-29: nothing is logged and no path leaves this function.
pub fn absorb_all_profiles() -> usize {
    absorb_all_in(&profile_root())
}

fn absorb_all_in(dir: &Path) -> usize {
    use crate::secret_store::{self, MigrationKind};
    let Ok(entries) = std::fs::read_dir(dir) else {
        secret_store::note_migration_failure(MigrationKind::Vpn, "PROFILE_LIST_FAILED");
        return 1;
    };
    let mut failures = 0;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if !is_profile_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(guard) = lock(&path) else {
            continue;
        };
        match absorb_with_guard(&guard, &path) {
            Ok((_, Absorbed::Kept)) => failures += 1,
            Ok((None, _)) => bind_unbound(&guard, &path),
            Ok(_) => {}
            Err(error) if error.starts_with(READ_FAILED) => {
                secret_store::note_migration_failure(MigrationKind::Vpn, READ_FAILED);
                failures += 1;
            }
            Err(_) => {}
        }
    }
    failures
}

/// Give `dst` a copy of the password `src` resolves to (E-03, duplicate).
///
/// `src` is resolved the usual way (file first, then the store), so a source that still holds a
/// plain-text password is absorbed on the way. A password is stored under `dst`'s key (written, read
/// back, compared), bound to the endpoint `src` names: a `dst` that names another one is held back.
/// No password removes whatever `dst`'s key still holds (the entry of a deleted profile with that
/// file name, which the startup sweep had not reached yet; a missing entry is `Ok`): the duplicate
/// of a profile without a password has none and shows the D-06 state instead of connecting with a
/// stale password. A password that is held back goes along with its own binding, so the copy says the
/// same as the profile it was made from (SEC-BIND-01). The source keeps its own secret.
///
/// Lock rule: takes the profile lock of `src`, releases it, then takes the one of `dst`, so two
/// copies in opposite directions cannot block each other. The caller must hold neither. `dst` is
/// locked because its file is already there: the watcher may be taking a password out of it, and
/// two writers of the two entries could leave this password next to the binding of the other.
/// Errors are stable codes (`SECRET_*` from the store, `PROFILE_*` from the read), never a path and
/// never the value (D-29).
pub fn copy_password(src: &Path, dst: &Path) -> Result<(), String> {
    use crate::secret_store::{self, Lookup, SecretKind};
    // The password for the copy, and the endpoint it is bound to.
    let given = {
        let guard = lock(src)?;
        let doc = guard.read_toml()?;
        match resolve_doc(&guard, src, &doc) {
            Resolved::Password(value) => Some((value, endpoint_id(&doc))),
            Resolved::Missing => None,
            Resolved::HeldBack => {
                let from = vpn_secret_key(src);
                match (
                    secret_store::get(SecretKind::VpnPassword, &from),
                    secret_store::get(SecretKind::VpnEndpoint, &from),
                ) {
                    (Lookup::Found(value), Lookup::Found(bound)) => Some((value, bound)),
                    // The binding cannot be read, so there is nothing to compare the copy with.
                    _ => None,
                }
            }
        }
    };
    let _held = lock(dst)?;
    match given {
        Some((value, endpoint)) => store_bound(&vpn_secret_key(dst), &value, &endpoint).map(drop),
        None => forget_password(dst),
    }
}

/// Remove the stored VPN password of the profile `path` and its binding (E-03, delete); a missing
/// entry is `Ok`.
///
/// The key comes from the file name alone ([`vpn_secret_key`]), so this works after the file is
/// gone. It takes no profile lock (the store has its own), which makes it safe to call while the
/// caller holds the profile's lock, as the delete path does right after `remove_file`. A failure
/// is left for [`sweep_orphan_vpn_secrets`] at the next start.
///
/// E-08: only a profile directly in the data root has an entry. A file anywhere else (a staged
/// export; a sub-folder profile of an earlier build until the startup move reaches it) shares its
/// key with the root profile of the same name, so for it this does nothing (`Ok`) and the root
/// profile keeps its password. `add_config` no longer adds a sub-folder profile.
pub fn forget_password(path: &Path) -> Result<(), String> {
    if !is_profile_file(path) {
        return Ok(());
    }
    delete_stored(&vpn_secret_key(path))
}

/// Delete the stored VPN passwords whose profile no longer exists (E-03, E-19).
///
/// For a profile removed outside the app (Explorer, a restore, a failed delete). Returns how many
/// passwords were removed; their bindings go with them ([`sweep_passwords_then_bindings`]).
///
/// Safety rules, each one guards a live password against a wrong delete:
/// - E-19: while the first-launch adoption offer is pending the data root is not the whole story,
///   adopted profiles may still arrive and own secrets already in the store. Returns `Ok(0)`
///   without even listing.
/// - Pitfall 7: the live set comes from the FILE NAMES directly in the data root (`*.toml` and
///   `*.toml.recovered`, the same files [`absorb_all_profiles`] handles and the only names a
///   password is ever stored for, see [`is_profile_name`]), never from the manifest, which can lag
///   behind the folder.
/// - A failed listing of the data root aborts with an error before anything is deleted, and the
///   store's own sweep aborts the same way on a failed store listing.
///
/// Runs once at startup after [`absorb_all_profiles`]. D-29: nothing is logged and the error is a
/// stable code without a path.
pub fn sweep_orphan_vpn_secrets() -> Result<usize, String> {
    sweep_orphans_in(
        &profile_root(),
        crate::data_adoption::first_launch_offer_pending(),
        |live| sweep_passwords_then_bindings(live, crate::secret_store::sweep_orphans),
    )
}

/// Both sweeps of [`sweep_orphan_vpn_secrets`], in the order of [`delete_stored`]: when a password
/// could not be removed, its binding must stay with it.
fn sweep_passwords_then_bindings(
    live: &[String],
    sweep: impl Fn(crate::secret_store::SecretKind, &[String]) -> Result<usize, String>,
) -> Result<usize, String> {
    use crate::secret_store::SecretKind;
    let passwords = sweep(SecretKind::VpnPassword, live)?;
    sweep(SecretKind::VpnEndpoint, live)?;
    Ok(passwords)
}

/// The decision part of [`sweep_orphan_vpn_secrets`]; `sweep` is the store's sweep (a test hands a
/// fake one, because the real sweep deletes every unlisted secret of the process-wide sandbox
/// store, which parallel tests share).
fn sweep_orphans_in(
    root: &Path,
    offer_pending: bool,
    sweep: impl FnOnce(&[String]) -> Result<usize, String>,
) -> Result<usize, String> {
    if offer_pending {
        return Ok(0);
    }
    let entries =
        list_profile_dir(root).map_err(|e| format!("PROFILE_LIST_FAILED|{:?}", e.kind()))?;
    let mut live = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("PROFILE_LIST_FAILED|{:?}", e.kind()))?;
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if is_profile_name(&entry.file_name()) {
            live.push(vpn_secret_key(&entry.path()));
        }
    }
    sweep(&live)
}

// Test seam: make the data-root listing of the orphan sweep fail on this thread only.
#[cfg(test)]
thread_local! {
    static LIST_FAILS_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn list_profile_dir(root: &Path) -> std::io::Result<std::fs::ReadDir> {
    if LIST_FAILS_FOR_TEST.with(|f| f.get()) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    std::fs::read_dir(root)
}

#[cfg(not(test))]
fn list_profile_dir(root: &Path) -> std::io::Result<std::fs::ReadDir> {
    std::fs::read_dir(root)
}

/// Read a profile as text under its lock.
pub fn read_text(path: &Path) -> Result<String, String> {
    lock(path)?.read_text()
}

/// Locked read-modify-write on the raw text. A failed read aborts with `PROFILE_READ_FAILED`
/// (never an empty fallback); a failing `edit` aborts with its error; in both cases the file is
/// untouched. The result is written atomically while the lock is still held; a result identical
/// to what was read is not written at all (no mtime change, no file-watcher churn).
pub fn update_text<F>(path: &Path, edit: F) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<String, String>,
{
    let guard = lock(path)?;
    let existing = guard.read_text()?;
    let updated = edit(&existing)?;
    if updated == existing {
        return Ok(());
    }
    guard.write_text(&updated)
}

/// Locked read-modify-write on a parsed TOML document (comments and key order are kept by
/// `toml_edit`). A parse failure aborts with `PROFILE_PARSE_FAILED` and leaves the file alone.
pub fn update_toml<F>(path: &Path, edit: F) -> Result<(), String>
where
    F: FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
{
    update_text(path, |text| {
        let mut doc = parse_toml(text)?;
        edit(&mut doc)?;
        Ok(doc.to_string())
    })
}

/// Locked atomic write of a brand-new profile file (duplicate, import, export) inside the app
/// data dir.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    create_file_in(&crate::ssh::user_data_dir(), path, bytes)
}

/// Same as [`write_new`] for a caller that works against an explicit directory (the import
/// critical section is handed its `dir`): the path must still resolve inside `dir`. A profile
/// directly in the data root goes through [`protect_text`]; a file anywhere else (an export in
/// a staging folder) is written byte for byte, password included (E-08).
pub fn create_file_in(dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::commands::paths::validate_path_in_dir(&path.to_string_lossy(), dir)?;
    let lock = lock_for(path);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    write_protected(path, bytes, crate::commands::manifest::write_bytes_atomic)
}

/// Create a brand-new profile at `path`, which must resolve inside `dir`, and never replace an
/// existing file. WR-01: the bytes are written and flushed to a unique temp file in the same
/// folder first, then published under the final name with a hard link, which fails with
/// `AlreadyExists` instead of replacing (`PROFILE_EXISTS`). So the final name never holds an
/// empty or half-written profile, not even after a crash; a crash leaves at most the temp file.
/// IN-02: the canonical path the validator returns is the one opened and written.
/// A refused hard link (a volume without them) falls back to an exclusive-create claim plus an
/// atomic replace.
///
/// SEC-07: a profile directly in the data root goes through [`protect_text`] first. The name is
/// checked for a file BEFORE that, so an import that is going to be refused never overwrites the
/// stored password of the profile that already has the name. A write that fails after the password
/// was stored puts back what the store held before. Usually that is nothing, but a password whose
/// file is away for the moment (a restored folder, a file that appeared in between) is not ours.
pub fn create_new_in(dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    let path =
        crate::commands::paths::validate_path_in_dir_canonical(&path.to_string_lossy(), dir)?;
    let _held = lock_for(&path).lock().unwrap_or_else(|e| e.into_inner());
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(EXISTS.to_string());
    }
    let (bytes, stored) = protect_bytes(&path, bytes);
    let result = publish_new(&path, &bytes);
    if let (Err(_), Some(before)) = (&result, stored) {
        put_back(&vpn_secret_key(&path), before);
    }
    result
}

/// The temp-file-and-hard-link publication of [`create_new_in`], with the lock already held.
fn publish_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{WRITE_FAILED}|NoParent"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{WRITE_FAILED}|NoName"))?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = parent.join(format!(
        "{name}.{}.{}.new.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        std::io::Write::write_all(&mut f, bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        // The temp holds a partial, password-bearing profile (D-29).
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{WRITE_FAILED}|{:?}", e.kind()));
    }
    let published = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match published {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(EXISTS.to_string()),
        // FAT32, exFAT and some network shares refuse hard links with codes Rust does not map
        // to `Unsupported`; any other refusal tries the claim path, which fails on its own if
        // the volume cannot write at all.
        Err(_) => create_by_claim(path, bytes),
    }
}

/// Fallback of [`create_new_in`] for a volume without hard links: claim the name with an
/// exclusive create, then replace the empty claim atomically; a failed write removes the claim.
fn create_by_claim(path: &Path, bytes: &[u8]) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(handle) => drop(handle),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(EXISTS.to_string()),
        Err(e) => return Err(format!("{WRITE_FAILED}|{:?}", e.kind())),
    }
    if let Err(e) = crate::commands::manifest::write_bytes_atomic(path, bytes) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use crate::commands::config::save_client_config;

    /// Serializes tests that touch the sandbox data dir (same idiom as `routing_rules` tests).
    static DATA_DIR_TESTS: Mutex<()> = Mutex::new(());
    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A fresh path inside the sandbox data dir; the file is not created. It lives in a
    /// sub-folder so tests of other modules that sweep the data dir's top level (orphan
    /// adoption, temp-file sweeps) cannot touch it.
    fn sandbox_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = crate::ssh::user_data_dir().join(format!("ps-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{tag}-{n}.toml"))
    }

    fn sandbox_file(tag: &str, content: &str) -> PathBuf {
        let p = sandbox_path(tag);
        std::fs::write(&p, content).unwrap();
        p
    }

    fn payload(name: &str) -> serde_json::Value {
        serde_json::json!({ "endpoint": { "hostname": "h.example", "name": name } })
    }

    const FULL_PROFILE: &str = r#"# hand-added comment stays
loglevel = "info"
vpn_mode = "general"
killswitch_allow_ports = [67, 68]

[endpoint]
hostname = "h.example"
addresses = ["h.example:443"]
username = "gold-fish"
password = "secret"
name = "OldName"

[listener.tun]
mtu_size = 1280
included_routes = ["0.0.0.0/0"]
excluded_routes = []
"#;

    #[test]
    fn save_of_a_missing_file_fails_with_read_code_and_creates_nothing() {
        let _g = serial();
        let p = sandbox_path("missing");
        let err = save_client_config(p.to_string_lossy().to_string(), payload("X")).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED"), "got: {err}");
        assert!(!p.exists(), "a failed read must not create the file");
    }

    #[test]
    fn save_of_an_unreadable_path_fails_with_read_code() {
        let _g = serial();
        // A directory with a profile-like name: read_to_string fails, the "file" cannot be merged.
        let p = sandbox_path("isdir");
        std::fs::create_dir(&p).unwrap();
        let err = save_client_config(p.to_string_lossy().to_string(), payload("X")).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED"), "got: {err}");
        assert!(p.is_dir(), "nothing may replace the unreadable entry");
        std::fs::remove_dir(&p).ok();
    }

    #[test]
    fn save_of_unparseable_toml_fails_with_parse_code_and_keeps_bytes() {
        let _g = serial();
        let broken = "[endpoint\nhostname = = \"h.example\"\n";
        let p = sandbox_file("broken", broken);
        let err = save_client_config(p.to_string_lossy().to_string(), payload("X")).unwrap_err();
        assert!(err.starts_with("PROFILE_PARSE_FAILED"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            broken,
            "file must stay byte-identical"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn save_keeps_tun_block_comments_and_hand_added_keys() {
        let _g = serial();
        let p = sandbox_file("keep", FULL_PROFILE);
        // A key added by hand (Notepad) after the app last read the file, before the save.
        let mut hand = std::fs::read_to_string(&p).unwrap();
        hand.push_str("\n[custom_section]\nhand_key = \"kept\"\n");
        std::fs::write(&p, &hand).unwrap();

        save_client_config(p.to_string_lossy().to_string(), payload("NewName")).unwrap();

        let out = std::fs::read_to_string(&p).unwrap();
        assert!(
            out.contains("name = \"NewName\""),
            "edit not applied:\n{out}"
        );
        assert!(
            out.contains("# hand-added comment stays"),
            "comment lost:\n{out}"
        );
        assert!(
            out.contains("included_routes"),
            "[listener.tun] routes lost:\n{out}"
        );
        assert!(
            out.contains("hand_key = \"kept\""),
            "hand-added key lost:\n{out}"
        );
        std::fs::remove_file(&p).ok();
    }

    // ── Task 2: concurrency, lock order, read-only open ──────────────────────────────────────

    use std::sync::{mpsc, Arc, Barrier};
    use std::time::Duration;

    /// A profile whose allow-ports lack the DHCP pair, so `read_client_config` has something to
    /// patch. (A profile with no `killswitch_allow_ports` key at all is not patched: serde
    /// already defaults it to [67, 68] in memory.)
    fn profile_without_ports() -> String {
        FULL_PROFILE.replace(
            "killswitch_allow_ports = [67, 68]\n",
            "killswitch_allow_ports = [53]\n",
        )
    }

    fn parsed(path: &std::path::Path) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).expect("file must still parse")
    }

    #[test]
    fn eight_parallel_updates_keep_every_key() {
        let _g = serial();
        let p = sandbox_file("eight", FULL_PROFILE);
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (p, barrier) = (p.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    super::update_toml(&p, |doc| {
                        doc["endpoint"][format!("k{i}").as_str()] = toml_edit::value(i as i64);
                        Ok(())
                    })
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let ep = parsed(&p)["endpoint"].clone();
        for i in 0..8 {
            assert_eq!(
                ep[format!("k{i}")].as_integer(),
                Some(i),
                "key k{i} lost: {ep}"
            );
        }
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn rename_and_save_in_parallel_finish_and_keep_both_edits() {
        let _g = serial();
        let dir = crate::ssh::user_data_dir().join(format!("ps-manifest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = sandbox_path("rename-save");
        let id = format!("ps-id-{}", std::process::id());
        let mut manifest = crate::commands::manifest::Manifest::default();
        manifest
            .configs
            .push(crate::commands::manifest::ConfigEntry {
                id: id.clone(),
                name: "OldName".into(),
                path: p.to_string_lossy().to_string(),
                order: 0,
                last_used: false,
                copy: false,
            });
        crate::commands::manifest::write_manifest_atomic(&dir, &manifest).unwrap();

        // Many rounds: a lost update needs both writers to read before either one swaps its file.
        for round in 0..40 {
            std::fs::write(&p, FULL_PROFILE).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let (tx, rx) = mpsc::channel::<(&'static str, Result<(), String>)>();
            {
                let (barrier, tx, dir, id) =
                    (Arc::clone(&barrier), tx.clone(), dir.clone(), id.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let r = crate::commands::manifest::rename_config_in_dir(&dir, &id, "Renamed");
                    let _ = tx.send(("rename", r));
                });
            }
            {
                let (barrier, tx, path) = (Arc::clone(&barrier), tx.clone(), p.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let r = save_client_config(
                        path.to_string_lossy().to_string(),
                        serde_json::json!({
                            "loglevel": "debug",
                            "endpoint": { "hostname": "h.example" }
                        }),
                    );
                    let _ = tx.send(("save", r));
                });
            }
            for _ in 0..2 {
                let (who, r) = rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("rename/save deadlocked (no result within 10 s)");
                r.unwrap_or_else(|e| panic!("{who} failed in round {round}: {e}"));
            }
            let out = std::fs::read_to_string(&p).unwrap();
            assert!(
                out.contains("name = \"Renamed\""),
                "round {round}: rename lost:\n{out}"
            );
            assert!(
                out.contains("loglevel = \"debug\""),
                "round {round}: save lost:\n{out}"
            );
        }
        std::fs::remove_file(&p).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_panicking_closure_does_not_block_later_updates() {
        let _g = serial();
        let p = sandbox_file("panic", FULL_PROFILE);
        let path = p.clone();
        let outcome = std::panic::catch_unwind(move || {
            let _ = super::update_toml(&path, |_doc| panic!("closure failed on purpose"));
        });
        assert!(outcome.is_err(), "the closure must have panicked");
        super::update_toml(&p, |doc| {
            doc["endpoint"]["after_panic"] = toml_edit::value(true);
            Ok(())
        })
        .expect("the lock must be usable after a panic");
        assert_eq!(parsed(&p)["endpoint"]["after_panic"].as_bool(), Some(true));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn opening_a_well_formed_profile_writes_nothing() {
        let _g = serial();
        let p = sandbox_file("readonly", FULL_PROFILE);
        let before_bytes = std::fs::read(&p).unwrap();
        let before_mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        crate::commands::config::read_client_config(p.to_string_lossy().to_string()).unwrap();
        assert_eq!(
            std::fs::read(&p).unwrap(),
            before_bytes,
            "open must not rewrite the file"
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().modified().unwrap(),
            before_mtime
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn opening_a_profile_without_dhcp_ports_adds_them_once_and_keeps_the_rest() {
        let _g = serial();
        let p = sandbox_file("dhcp", &profile_without_ports());
        crate::commands::config::read_client_config(p.to_string_lossy().to_string()).unwrap();
        crate::commands::config::read_client_config(p.to_string_lossy().to_string()).unwrap();
        let v = parsed(&p);
        let ports: Vec<i64> = v["killswitch_allow_ports"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_integer())
            .collect();
        assert_eq!(ports, vec![53, 67, 68]);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# hand-added comment stays"),
            "comment lost:\n{text}"
        );
        assert!(
            text.contains("included_routes"),
            "routing block lost:\n{text}"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn dhcp_patch_in_parallel_with_a_save_loses_neither() {
        let _g = serial();
        let p = sandbox_path("dhcp-save");
        for round in 0..40 {
            std::fs::write(&p, profile_without_ports()).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let (b1, p1) = (Arc::clone(&barrier), p.clone());
            let opener = std::thread::spawn(move || {
                b1.wait();
                crate::commands::config::read_client_config(p1.to_string_lossy().to_string())
            });
            let (b2, p2) = (Arc::clone(&barrier), p.clone());
            let saver = std::thread::spawn(move || {
                b2.wait();
                save_client_config(
                    p2.to_string_lossy().to_string(),
                    serde_json::json!({ "loglevel": "debug", "endpoint": { "hostname": "h.example" } }),
                )
            });
            opener.join().unwrap().unwrap();
            saver.join().unwrap().unwrap();
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(
                text.contains("loglevel = \"debug\""),
                "round {round}: save lost:\n{text}"
            );
            assert!(
                text.contains("67"),
                "round {round}: DHCP ports missing:\n{text}"
            );
        }
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn a_profile_that_is_being_replaced_keeps_its_place_and_its_lock() {
        let _g = serial();
        let p = sandbox_file("replaced", "a = 1\n");
        let key = super::lock_key(&p);
        let until = std::time::Instant::now() + Duration::from_secs(1);
        let writer = std::thread::spawn({
            let p = p.clone();
            move || {
                while std::time::Instant::now() < until {
                    crate::commands::manifest::write_bytes_atomic(&p, b"a = 2\n").ok();
                }
            }
        });
        while std::time::Instant::now() < until {
            assert_eq!(super::validate(&p), Ok(()));
            assert_eq!(super::lock_key(&p), key);
        }
        writer.join().unwrap();
        std::fs::remove_file(&p).ok();
    }

    // ── create_new_in (35-21, WR-01) ─────────────────────────────────────────────────────────

    fn sandbox_dir_of(path: &std::path::Path) -> PathBuf {
        path.parent()
            .expect("sandbox path has a parent")
            .to_path_buf()
    }

    #[test]
    fn create_new_in_writes_exactly_the_bytes_on_an_absent_path() {
        let _g = serial();
        let p = sandbox_path("create-new");
        super::create_new_in(
            &sandbox_dir_of(&p),
            &p,
            b"hello = 1
",
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&p).unwrap(),
            b"hello = 1
"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn create_new_in_never_replaces_an_existing_file() {
        let _g = serial();
        let p = sandbox_file(
            "create-existing",
            "keep = true
",
        );
        let err = super::create_new_in(
            &sandbox_dir_of(&p),
            &p,
            b"other = 1
",
        )
        .unwrap_err();
        assert_eq!(err, "PROFILE_EXISTS");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "keep = true
"
        );
        std::fs::remove_file(&p).ok();
    }

    /// WR-01: the bytes go through a temp file published with a hard link; neither a success nor
    /// a refused name may leave the temp behind (it can hold a password, D-29).
    #[test]
    fn create_new_in_leaves_no_temp_file_behind() {
        let _g = serial();
        let p = sandbox_path("create-no-temp");
        let dir = sandbox_dir_of(&p);
        let temps = |dir: &std::path::Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .count()
        };
        super::create_new_in(&dir, &p, b"first = 1\n").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"first = 1\n");
        let err = super::create_new_in(&dir, &p, b"second = 1\n").unwrap_err();
        assert_eq!(err, "PROFILE_EXISTS");
        assert_eq!(std::fs::read(&p).unwrap(), b"first = 1\n");
        assert_eq!(temps(&dir), 0);
        std::fs::remove_file(&p).ok();
    }

    /// Batch review (4e8f6e0): a volume that refuses hard links (FAT32, exFAT, some shares)
    /// takes the claim path. It writes the whole file under a free name and never replaces or
    /// removes an existing one.
    #[test]
    fn the_claim_fallback_creates_a_new_file_and_refuses_an_existing_one() {
        let _g = serial();
        let p = sandbox_path("claim-fallback");
        std::fs::remove_file(&p).ok();

        super::create_by_claim(&p, b"first = 1\n").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"first = 1\n");

        let err = super::create_by_claim(&p, b"second = 1\n").unwrap_err();
        assert_eq!(err, "PROFILE_EXISTS");
        assert_eq!(std::fs::read(&p).unwrap(), b"first = 1\n");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn create_new_in_outside_the_directory_creates_nothing() {
        let _g = serial();
        let inside = sandbox_path("create-confined");
        let outside = std::env::temp_dir().join(format!("tt-outside-{}.toml", std::process::id()));
        let err = super::create_new_in(
            &sandbox_dir_of(&inside),
            &outside,
            b"x = 1
",
        );
        assert!(err.is_err(), "a path outside the directory must be refused");
        assert!(
            !outside.exists(),
            "nothing may be created outside the directory"
        );
    }

    // ── Source-scan guard (35-04) ────────────────────────────────────────────────────────────
    //
    // Every profile or rules writer must go through this module. The guard reads the production
    // text of the files that own such writers and fails on a write that bypasses the store. It is
    // a text scan, so it has two controls of its own: it fails when it finds no code to scan, and
    // `the_guard_has_teeth` proves it reports a forbidden write.

    /// Files whose production code may write (or must not write) profile or rules files.
    const SCANNED: [(&str, &str); 7] = [
        ("commands/config.rs", include_str!("commands/config.rs")),
        ("routing_rules.rs", include_str!("routing_rules.rs")),
        ("commands/manifest.rs", include_str!("commands/manifest.rs")),
        ("geodata.rs", include_str!("geodata.rs")),
        ("ssh/deploy.rs", include_str!("ssh/deploy.rs")),
        (
            "ssh/server/server_config.rs",
            include_str!("ssh/server/server_config.rs"),
        ),
        ("data_adoption.rs", include_str!("data_adoption.rs")),
    ];

    /// `(file, function)` pairs that legitimately call `write_bytes_atomic` directly because they
    /// write something that is not a connection profile. Everything else goes through
    /// `profile_store`.
    const NON_PROFILE_WRITERS: [(&str, &str); 8] = [
        // Resolved policy files the C++ core reads, and the user's rules list.
        ("routing_rules.rs", "save_routing_rules_to"),
        ("routing_rules.rs", "resolve_and_apply_reporting"),
        // Geodata caches and the active-groups list.
        ("geodata.rs", "commit_group_cache"),
        ("geodata.rs", "save_active_groups_with"),
        ("geodata.rs", "save_exclusion_json"),
        // Adoption markers (fixed phrases, no profile content).
        ("data_adoption.rs", "adopt_into"),
        ("data_adoption.rs", "record_decline"),
        // The wizard's empty `<file>.toml.pending` marker (39-79, no profile content).
        ("commands/manifest.rs", "mark_wizard_pending"),
    ];

    /// The only plain `std::fs::write` left in the scanned files: the rules export to a path the
    /// user picked in a save dialog (an atomic writer would litter the user's own folder with temp
    /// files; the copy is never read back by the app).
    const PLAIN_WRITE_EXCEPTIONS: [(&str, &str); 1] =
        [("routing_rules.rs", "export_routing_rules")];

    /// `(file, function)` pairs allowed to call `fs::copy(`, `File::create(` or
    /// `OpenOptions::new()` directly. None of them writes a connection profile: those go through
    /// `create_new_in` / `write_new` / `update_text`.
    const RAW_CREATE_ALLOWED: [(&str, &str); 5] = [
        // Export to a path the user picked in a save dialog.
        ("commands/config.rs", "open_export_destination"),
        // The atomic writer's own temp file and parent-directory handle.
        ("commands/manifest.rs", "atomic_write"),
        // Name claims (`create_new`); the caller writes the content through the store.
        ("commands/manifest.rs", "unique_path"),
        // Non-profile files of the old data folder (hosts, caches, markers).
        ("data_adoption.rs", "copy_file_if_absent"),
        // The adoption lock file.
        ("data_adoption.rs", "acquire_lock"),
    ];

    /// The production half of a source file: whole-line comments dropped and every
    /// `#[cfg(test)] mod x { ... }` block removed. Other `#[cfg(test)]` items (helpers) stay, so
    /// code that follows one is still scanned. A top-level module ends at a line that is exactly `}`.
    fn production_text(source: &str) -> String {
        let lines: Vec<&str> = source.lines().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let next_is_mod = lines
                .get(i + 1)
                .is_some_and(|n| n.trim_start().starts_with("mod "));
            if line.trim() == "#[cfg(test)]" && next_is_mod {
                i += 2;
                while i < lines.len() && lines[i].trim_end() != "}" {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if !line.trim_start().starts_with("//") {
                out.push_str(line);
                out.push('\n');
            }
            i += 1;
        }
        out
    }

    /// Name of the function a line declares, if it declares one.
    fn declared_fn(line: &str) -> Option<String> {
        let mut rest = line.trim_start();
        while let Some(r) = [
            "pub(crate) ",
            "pub(super) ",
            "pub ",
            "async ",
            "unsafe ",
            "const ",
        ]
        .iter()
        .find_map(|p| rest.strip_prefix(p))
        {
            rest = r;
        }
        let name = rest.strip_prefix("fn ")?;
        let end = name
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        Some(name[..end].to_string())
    }

    /// Writes in `production` that bypass the store, as `file:line: text` strings.
    fn find_bypasses(
        file: &str,
        production: &str,
        atomic_allowed: &[(&str, &str)],
        plain_allowed: &[(&str, &str)],
        raw_create_allowed: &[(&str, &str)],
    ) -> Vec<String> {
        let lines: Vec<&str> = production.lines().collect();
        let mut current_fn = String::new();
        let mut found = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            if let Some(name) = declared_fn(line) {
                current_fn = name;
            }
            let listed = |list: &[(&str, &str)]| {
                list.iter()
                    .any(|(f, func)| *f == file && *func == current_fn)
            };
            let bad_plain = line.contains("fs::write(") && !listed(plain_allowed);
            let bad_atomic = line.contains("write_bytes_atomic(")
                && !line.contains("fn write_bytes_atomic(")
                && !listed(atomic_allowed);
            // A raw copy, create or open-options call writes a file around the store (WR-01). Only
            // functions on the raw-create list may make one.
            let bad_raw = (line.contains("fs::copy(")
                || line.contains("File::create(")
                || line.contains("OpenOptions::new()"))
                && !listed(raw_create_allowed);
            // A profile read that falls back to an empty document (E-01): the chain may wrap onto
            // the next two lines.
            let lossy_read = line.contains("read_to_string(")
                && lines[idx..lines.len().min(idx + 3)]
                    .iter()
                    .any(|l| l.contains("unwrap_or_default()") && !l.contains("from_str"));
            if bad_plain || bad_atomic || bad_raw || lossy_read {
                found.push(format!("{file}:{}: {}", idx + 1, line.trim()));
            }
        }
        found
    }

    #[test]
    fn no_profile_writer_bypasses_the_store() {
        let mut total = 0;
        let mut offenders = Vec::new();
        for (file, source) in SCANNED {
            let production = production_text(source);
            assert!(
                production.len() > 500,
                "guard has lost its subject: only {} characters of production code in {file}",
                production.len()
            );
            total += production.len();
            offenders.extend(find_bypasses(
                file,
                &production,
                &NON_PROFILE_WRITERS,
                &PLAIN_WRITE_EXCEPTIONS,
                &RAW_CREATE_ALLOWED,
            ));
        }
        assert!(
            total > 2000,
            "guard has lost its subject: {total} characters scanned in all"
        );
        assert!(
            offenders.is_empty(),
            "profile or rules files must be written through profile_store (SEC-04); bypasses:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn every_allow_listed_writer_still_exists() {
        // An allow-list entry whose function is gone would silently widen the guard.
        for (file, func) in NON_PROFILE_WRITERS
            .into_iter()
            .chain(PLAIN_WRITE_EXCEPTIONS)
            .chain(RAW_CREATE_ALLOWED)
        {
            let source = SCANNED
                .iter()
                .find(|(f, _)| *f == file)
                .expect("scanned file")
                .1;
            let production = production_text(source);
            assert!(
                production
                    .lines()
                    .any(|l| declared_fn(l).as_deref() == Some(func)),
                "allow-list entry {file}::{func} names a function that no longer exists"
            );
        }
    }

    #[test]
    fn the_guard_has_teeth() {
        let fixture = "fn sneaky(path: &Path) {\n    std::fs::write(path, text).ok();\n}\n\
                       fn also(path: &Path) {\n    write_bytes_atomic(path, b).ok();\n}\n\
                       fn lossy(path: &Path) -> String {\n    std::fs::read_to_string(path)\n        .unwrap_or_default()\n}\n\
                       fn fine(path: &Path) {\n    profile_store::write_new(path, b).ok();\n}\n";
        let found = find_bypasses("x.rs", fixture, &[], &[], &[]);
        assert_eq!(
            found.len(),
            3,
            "expected exactly the three bad lines: {found:?}"
        );
        // The allow-list is per function, not per file.
        let allowed = find_bypasses("x.rs", fixture, &[("x.rs", "also")], &[], &[]);
        assert_eq!(allowed.len(), 2, "{allowed:?}");
        // A plain write is not excused by the atomic-writer list, and the reverse.
        let wrong_list = find_bypasses(
            "x.rs",
            fixture,
            &[("x.rs", "sneaky")],
            &[("x.rs", "also")],
            &[],
        );
        assert_eq!(wrong_list.len(), 3, "{wrong_list:?}");
        // A raw copy, create or open-options call is a way to write a profile file around the
        // store (WR-01): each is reported unless its function is on the raw-create list.
        let raw = "fn copies(a: &Path, b: &Path) {
    std::fs::copy(a, b).ok();
}
                   fn creates(p: &Path) {
    let _f = std::fs::File::create(p);
}
                   fn opens(p: &Path) {
    let _f = std::fs::OpenOptions::new().write(true).open(p);
}
";
        let found = find_bypasses("x.rs", raw, &[], &[], &[]);
        assert_eq!(
            found.len(),
            3,
            "expected copy, create and open-options: {found:?}"
        );
        let listed = [("x.rs", "copies"), ("x.rs", "creates"), ("x.rs", "opens")];
        assert!(find_bypasses("x.rs", raw, &[], &[], &listed).is_empty());
        let partial = find_bypasses("x.rs", raw, &[], &[], &listed[..2]);
        assert_eq!(partial.len(), 1, "{partial:?}");
        // The raw-create list is not excused by the atomic or plain lists.
        assert_eq!(find_bypasses("x.rs", raw, &listed, &listed, &[]).len(), 3);
        // Comments and test modules are not production code.
        let text = "// std::fs::write(a, b)\n#[cfg(test)]\nmod tests {\n    fn t() { std::fs::write(a, b); }\n}\nfn real() {}\n";
        let production = production_text(text);
        assert!(production.contains("fn real()"));
        assert!(!production.contains("fs::write"), "{production}");
    }

    // ── read_endpoint_password (D-13, D-15, F2) ───────────────────────────────────────

    #[test]
    fn read_endpoint_password_returns_the_stored_value() {
        let _g = serial();
        let p = sandbox_file(
            "pw-some",
            "[endpoint]
hostname = \"h.example\"
password = \"p@ss\"
",
        );
        assert_eq!(
            super::read_endpoint_password(&p),
            Ok(Some("p@ss".to_string()))
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn read_endpoint_password_is_none_for_empty_or_missing_key() {
        let _g = serial();
        let empty = sandbox_file(
            "pw-empty",
            "[endpoint]
password = \"\"
",
        );
        let absent = sandbox_file(
            "pw-absent",
            "[endpoint]
hostname = \"h.example\"
",
        );
        let no_endpoint = sandbox_file(
            "pw-noep",
            "loglevel = \"info\"
",
        );
        assert_eq!(super::read_endpoint_password(&empty), Ok(None));
        assert_eq!(super::read_endpoint_password(&absent), Ok(None));
        assert_eq!(super::read_endpoint_password(&no_endpoint), Ok(None));
        for p in [empty, absent, no_endpoint] {
            std::fs::remove_file(&p).ok();
        }
    }

    #[test]
    fn read_endpoint_password_errors_are_stable_codes_without_paths() {
        let _g = serial();
        let missing = sandbox_path("pw-missing");
        let err = super::read_endpoint_password(&missing).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "got: {err}");
        assert!(
            !err.contains("pw-missing"),
            "the error must not name the path: {err}"
        );

        let secret_line = "[endpoint
password = = \"leaky-secret\"
";
        let broken = sandbox_file("pw-broken", secret_line);
        let err = super::read_endpoint_password(&broken).unwrap_err();
        assert_eq!(err, "PROFILE_PARSE_FAILED");
        assert!(!err.contains("leaky-secret"));
        std::fs::remove_file(&broken).ok();
    }

    #[test]
    fn read_endpoint_password_refuses_a_path_outside_the_data_root() {
        let outside = std::env::temp_dir().join(format!("pw-outside-{}.toml", std::process::id()));
        std::fs::write(
            &outside,
            "[endpoint]
password = \"nope\"
",
        )
        .unwrap();
        let result = super::read_endpoint_password(&outside);
        std::fs::remove_file(&outside).ok();
        let err = result.expect_err("a path outside the data root must be refused");
        assert!(!err.contains("nope"), "got: {err}");
    }

    // ── resolve_password (38-05: E-02, E-05, D-06) ────────────────────────────────────

    const NO_PASSWORD_PROFILE: &str = "# keep me
[endpoint]
hostname = \"h.example\"
username = \"u\"
";

    /// Removes the store entry of a test profile when the test ends, also when it panics. While it
    /// lives, the profile's folder is the data root of this thread: only a profile directly in the
    /// data root has a stored password (E-08).
    struct StoredSecret(PathBuf);

    impl StoredSecret {
        /// Clears any leftover entry first, so "nothing stored" tests start clean.
        fn new(profile: &std::path::Path) -> Self {
            super::set_profile_root_for_test(profile.parent().map(std::path::Path::to_path_buf));
            let guard = Self(profile.to_path_buf());
            guard.clear();
            guard
        }

        fn put(&self, value: &str) {
            crate::secret_store::put_verified(
                crate::secret_store::SecretKind::VpnPassword,
                &super::vpn_secret_key(&self.0),
                value,
            )
            .expect("the test store must accept the value");
        }

        fn clear(&self) {
            super::drop_stored_for_test(&self.0);
        }
    }

    impl Drop for StoredSecret {
        fn drop(&mut self) {
            self.clear();
            super::set_profile_root_for_test(None);
        }
    }

    #[test]
    fn vpn_secret_key_is_the_lower_cased_file_name() {
        let upper = super::vpn_secret_key(std::path::Path::new(r"C:\data\Home.TOML"));
        let lower = super::vpn_secret_key(std::path::Path::new(r"D:\elsewhere\home.toml"));
        assert_eq!(upper, "vpn|home.toml");
        assert_eq!(
            lower, upper,
            "the folder and the letter case must not matter"
        );
        assert_eq!(
            super::vpn_secret_key(std::path::Path::new(r"C:\data\Дом.toml")),
            "vpn|дом.toml",
            "non-ASCII names are lower-cased too"
        );
    }

    /// The code is public, so the sources of the password store name no assistant or tool. The
    /// needles are assembled at run time so that this test does not match itself.
    #[test]
    fn the_password_store_sources_name_no_assistant() {
        let needles = [["Cla", "ude"].concat(), ["Anthro", "pic"].concat()];
        let sources = [
            ("profile_store.rs", include_str!("profile_store.rs")),
            ("secret_store.rs", include_str!("secret_store.rs")),
            ("commands/config.rs", include_str!("commands/config.rs")),
            (
                "commands/deeplink_local.rs",
                include_str!("commands/deeplink_local.rs"),
            ),
        ];
        for (file, text) in sources {
            for (n, line) in text.lines().enumerate() {
                for needle in &needles {
                    assert!(
                        !line.contains(needle.as_str()),
                        "{file}:{}: an assistant or tool name in public code: {line}",
                        n + 1
                    );
                }
            }
        }
    }

    #[test]
    fn resolve_password_returns_the_stored_value_when_the_file_has_none() {
        let _g = serial();
        let p = sandbox_file("rp-store", NO_PASSWORD_PROFILE);
        let secret = StoredSecret::new(&p);
        secret.put("stored-pass");
        assert_eq!(
            super::resolve_password(&p),
            Ok(Some("stored-pass".to_string()))
        );
        assert_eq!(
            super::read_endpoint_password(&p),
            Ok(Some("stored-pass".to_string())),
            "the reveal reader goes through the same resolver"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn file_holds_password_looks_at_the_file_only() {
        let _g = serial();
        let with = sandbox_file(
            "fhp-file",
            "[endpoint]
hostname = \"h.example\"
password = \"file-pass\"
",
        );
        let empty = sandbox_file(
            "fhp-empty",
            "[endpoint]
hostname = \"h.example\"
password = \"\"
",
        );
        let stored_only = sandbox_file("fhp-store", NO_PASSWORD_PROFILE);
        let secret = StoredSecret::new(&stored_only);
        secret.put("stored-pass");
        let broken = sandbox_file("fhp-broken", "this = is = not toml [");
        assert!(super::file_holds_password(&with));
        assert!(!super::file_holds_password(&empty));
        assert!(
            !super::file_holds_password(&stored_only),
            "the store is not asked"
        );
        assert!(!super::file_holds_password(&broken));
        assert!(!super::file_holds_password(
            &with.with_file_name("fhp-gone.toml")
        ));
        for p in [with, empty, stored_only, broken] {
            std::fs::remove_file(&p).ok();
        }
    }

    #[test]
    fn resolve_password_prefers_the_file_value() {
        let _g = serial();
        let p = sandbox_file(
            "rp-file-wins",
            "[endpoint]
hostname = \"h.example\"
password = \"file-pass\"
",
        );
        let secret = StoredSecret::new(&p);
        secret.put("stored");
        assert_eq!(
            super::resolve_password(&p),
            Ok(Some("file-pass".to_string()))
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn resolve_password_is_none_when_nothing_is_stored_or_the_entry_is_damaged() {
        let _g = serial();
        let p = sandbox_file("rp-none", NO_PASSWORD_PROFILE);
        let secret = StoredSecret::new(&p);
        assert_eq!(super::resolve_password(&p), Ok(None));

        secret.put("will-be-damaged");
        let dir = crate::protected_dir::secrets_dir().expect("sandbox secrets folder");
        let entry = dir.join(crate::secret_store::file_name(
            crate::secret_store::SecretKind::VpnPassword,
            &super::vpn_secret_key(&p),
        ));
        std::fs::write(&entry, b"not a secret file").expect("damage the entry");
        assert_eq!(
            super::resolve_password(&p),
            Ok(None),
            "an unreadable entry reads as no password (D-06)"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn resolve_password_errors_are_stable_codes() {
        let _g = serial();
        let missing = sandbox_path("rp-missing");
        let err = super::resolve_password(&missing).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "got: {err}");
        assert!(
            !err.contains("rp-missing"),
            "the error names the path: {err}"
        );

        let broken = sandbox_file(
            "rp-broken",
            "[endpoint
password = = \"leaky\"
",
        );
        assert_eq!(
            super::resolve_password(&broken),
            Err("PROFILE_PARSE_FAILED".to_string())
        );
        std::fs::remove_file(&broken).ok();
    }

    /// The trimmed log-call lines of the production half of `source`. `production_half` cuts at
    /// the test module and normalises CRLF, so a CRLF checkout (`core.autocrlf=true`, the
    /// Windows default) scans the same lines as an LF one.
    fn production_log_lines(source: &str) -> Vec<String> {
        production_half(source)
            .lines()
            .map(str::trim)
            .filter(|t| {
                ["eprintln!(", "println!(", "log::", "tracing::", "log_app("]
                    .iter()
                    .any(|c| t.contains(c))
            })
            .map(str::to_string)
            .collect()
    }

    /// E-10 / D-29: the only log lines of this module's production code are the two fixed ones,
    /// which name no key, path or value.
    #[test]
    fn the_resolver_logs_nothing_that_names_a_secret_e10() {
        let source = include_str!("profile_store.rs");
        assert!(
            production_half(source).len() > 5000,
            "the scan has lost its subject"
        );
        let logging = production_log_lines(source);
        assert_eq!(
            logging,
            [
                "eprintln!(\"[secrets] stored profile password unavailable\");",
                "eprintln!(\"[secrets] stored profile password held back: another endpoint\");",
            ],
            "E-10: only these two fixed lines may log"
        );
    }

    /// The E-10 scan must not depend on the checkout's line endings: on CRLF a test-module cut
    /// that matches an LF literal finds nothing, and the scan then runs into the test fixtures.
    #[test]
    fn the_e10_log_scan_ignores_line_endings() {
        let lf = include_str!("profile_store.rs").replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        assert!(
            production_half(&crlf).len() > 5000,
            "a CRLF checkout lost the scan subject"
        );
        assert_eq!(production_log_lines(&crlf), production_log_lines(&lf));

        // A CRLF file whose test module holds a column-zero `}` inside a string fixture, followed
        // by a log call: the cut must still drop the whole module.
        let fixture = "fn real() {}\r\n#[cfg(test)]\r\nmod tests {\r\n    const F: &str = \"x {\r\n}\r\n\";\r\n    fn t() { eprintln!(\"k\"); }\r\n}\r\n";
        assert!(production_log_lines(fixture).is_empty());
    }

    // ── read_text_with_password (38-05: E-02, E-14) ───────────────────────────────────

    fn password_of(text: &str) -> Option<String> {
        let doc: toml_edit::DocumentMut = text.parse().expect("valid TOML");
        doc.get("endpoint")
            .and_then(|e| e.get("password"))
            .and_then(|p| p.as_str())
            .map(str::to_string)
    }

    #[test]
    fn read_text_with_password_adds_the_stored_password_and_keeps_the_rest() {
        let _g = serial();
        let p = sandbox_file("rt-store", NO_PASSWORD_PROFILE);
        let secret = StoredSecret::new(&p);
        secret.put("from-the-store");
        let text = super::read_text_with_password(&p).expect("must read");
        assert_eq!(password_of(&text).as_deref(), Some("from-the-store"));
        assert!(text.contains("# keep me"), "comment lost:\n{text}");
        assert!(text.contains("username = \"u\""), "key lost:\n{text}");
        assert!(
            text.contains("hostname = \"h.example\""),
            "key lost:\n{text}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            NO_PASSWORD_PROFILE,
            "a read must not touch the file"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn read_text_with_password_without_a_secret_returns_the_file_text_unchanged() {
        let _g = serial();
        let p = sandbox_file("rt-none", NO_PASSWORD_PROFILE);
        let _secret = StoredSecret::new(&p);
        assert_eq!(
            super::read_text_with_password(&p).as_deref(),
            Ok(NO_PASSWORD_PROFILE)
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn read_text_with_password_keeps_a_password_that_is_in_the_file() {
        let _g = serial();
        let text = "[endpoint]\nhostname = \"h.example\"\npassword = \"file-pass\"\n";
        let p = sandbox_file("rt-file", text);
        let secret = StoredSecret::new(&p);
        secret.put("other");
        assert_eq!(super::read_text_with_password(&p).as_deref(), Ok(text));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn read_text_with_password_errors_are_stable_codes() {
        let _g = serial();
        let missing = sandbox_path("rt-missing");
        let err = super::read_text_with_password(&missing).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "got: {err}");
        let broken = sandbox_file("rt-broken", "[endpoint\npassword = = \"leaky\"\n");
        assert_eq!(
            super::read_text_with_password(&broken),
            Err("PROFILE_PARSE_FAILED".to_string())
        );
        std::fs::remove_file(&broken).ok();
    }

    // ── E-02 source scan: no reader bypasses the resolver (38-05) ─────────────────────

    /// Files whose production code must not read a `"password"` key out of profile text it got
    /// through this module. Paths are relative to this file's folder.
    const PASSWORD_READERS_SCANNED: [(&str, &str); 10] = [
        ("session_override.rs", include_str!("session_override.rs")),
        (
            "commands/deeplink_local.rs",
            include_str!("commands/deeplink_local.rs"),
        ),
        ("commands/config.rs", include_str!("commands/config.rs")),
        ("net_egress.rs", include_str!("net_egress.rs")),
        ("connectivity.rs", include_str!("connectivity.rs")),
        ("commands/ping.rs", include_str!("commands/ping.rs")),
        ("diagnostics.rs", include_str!("diagnostics.rs")),
        ("incident_report.rs", include_str!("incident_report.rs")),
        ("routing_rules.rs", include_str!("routing_rules.rs")),
        ("drop_journal.rs", include_str!("drop_journal.rs")),
    ];

    /// Functions that may name the `"password"` key: the settings merge (a save) and the view
    /// strip (removal). Neither reads the password out of a stored profile.
    const PASSWORD_KEY_ALLOWED: [(&str, &str); 2] = [
        ("commands/config.rs", "apply_config_edit"),
        ("commands/config.rs", "strip_endpoint_password"),
    ];

    /// Calls that hand a function profile text or a parsed profile.
    const PROFILE_READ_CALLS: [&str; 5] = [
        "profile_store::read_text(",
        "profile_store::read_toml(",
        "profile_store::lock(",
        ".read_toml(",
        ".read_text(",
    ];

    /// The production half of `source`: cut at the first `#[cfg(test)]` module (a test module's
    /// string fixtures can hold a column-zero `}` that would end `production_text` early), then
    /// comments dropped.
    fn production_half(source: &str) -> String {
        let normalised = source.replace("\r\n", "\n");
        let lines: Vec<&str> = normalised.lines().collect();
        let cut = (0..lines.len())
            .find(|&i| {
                lines[i].trim() == "#[cfg(test)]"
                    && lines
                        .get(i + 1)
                        .is_some_and(|n| n.trim_start().starts_with("mod "))
            })
            .unwrap_or(lines.len());
        production_text(&lines[..cut].join("\n"))
    }

    /// Does `line` name the `"password"` key, or read a `.password` field (a typed serde read such
    /// as `ep.password`)? A longer name that starts the same way (`.password_hint`) is not a match.
    fn names_the_password(line: &str) -> bool {
        line.contains("\"password\"")
            || line.match_indices(".password").any(|(at, field)| {
                !line[at + field.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
            })
    }

    /// Lines naming the `"password"` key or a `.password` field inside a function that reads
    /// profile text through this module, as `file:line: text`.
    fn find_password_readers(
        file: &str,
        production: &str,
        allowed: &[(&str, &str)],
    ) -> Vec<String> {
        let lines: Vec<&str> = production.lines().collect();
        let mut starts: Vec<(usize, String)> = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            if let Some(name) = declared_fn(line) {
                starts.push((idx, name));
            }
        }
        let mut found = Vec::new();
        for (n, (start, name)) in starts.iter().enumerate() {
            let end = starts.get(n + 1).map_or(lines.len(), |(i, _)| *i);
            let body = &lines[*start..end];
            if allowed.iter().any(|(f, func)| *f == file && func == name) {
                continue;
            }
            let reads_profile = body
                .iter()
                .any(|l| PROFILE_READ_CALLS.iter().any(|c| l.contains(c)));
            if !reads_profile {
                continue;
            }
            for (offset, line) in body.iter().enumerate() {
                if names_the_password(line) {
                    found.push(format!("{file}:{}: {}", start + offset + 1, line.trim()));
                }
            }
        }
        found
    }

    #[test]
    fn no_other_reader_reads_the_password_key() {
        let mut total = 0;
        let mut offenders = Vec::new();
        for (file, source) in PASSWORD_READERS_SCANNED {
            let production = production_half(source);
            assert!(
                production.len() > 500,
                "guard has lost its subject: {} characters of production code in {file}",
                production.len()
            );
            total += production.len();
            offenders.extend(find_password_readers(
                file,
                &production,
                &PASSWORD_KEY_ALLOWED,
            ));
        }
        assert!(
            total > 20_000,
            "guard has lost its subject: {total} characters"
        );
        assert!(
            offenders.is_empty(),
            "the VPN password is read only through profile_store::resolve_password (E-02); \
             offenders:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn every_password_key_exception_still_exists() {
        for (file, func) in PASSWORD_KEY_ALLOWED {
            let source = PASSWORD_READERS_SCANNED
                .iter()
                .find(|(f, _)| *f == file)
                .expect("scanned file")
                .1;
            assert!(
                production_half(source)
                    .lines()
                    .any(|l| declared_fn(l).as_deref() == Some(func)),
                "allow-list entry {file}::{func} names a function that no longer exists"
            );
        }
    }

    #[test]
    fn the_password_scan_has_teeth() {
        let planted = "fn sneaky(path: &Path) -> Option<String> {\n    let text = crate::profile_store::read_text(path).ok()?;\n    let doc: toml::Value = toml::from_str(&text).ok()?;\n    doc[\"endpoint\"][\"password\"].as_str().map(str::to_string)\n}\n\
                       fn by_guard(g: &ProfileGuard) {\n    let doc = g.read_toml().unwrap();\n    let _ = doc.get(\"endpoint\").and_then(|e| e.get(\"password\"));\n}\n\
                       fn unrelated() {\n    let key = \"password\";\n}\n";
        let found = find_password_readers("x.rs", planted, &[]);
        assert_eq!(found.len(), 2, "expected the two planted reads: {found:?}");
        // A typed serde read of the field is caught too; a longer field name is not the password.
        let typed = "fn typed(path: &Path) -> String {\n    let text = crate::profile_store::read_text(path).unwrap();\n    let cfg: Config = toml::from_str(&text).unwrap();\n    cfg.endpoint.password\n}\n\
                     fn hint(g: &ProfileGuard) {\n    let _ = g.read_text().unwrap();\n    let _ = cfg.endpoint.password_hint;\n}\n";
        let typed_found = find_password_readers("x.rs", typed, &[]);
        assert_eq!(typed_found.len(), 1, "{typed_found:?}");
        assert!(typed_found[0].starts_with("x.rs:4"), "{typed_found:?}");
        assert!(found[0].starts_with("x.rs:4"), "{found:?}");
        // The allow-list is per function and per file.
        let allowed = find_password_readers("x.rs", planted, &[("x.rs", "sneaky")]);
        assert_eq!(allowed.len(), 1, "{allowed:?}");
        let other_file = find_password_readers("y.rs", planted, &[("x.rs", "sneaky")]);
        assert_eq!(other_file.len(), 2, "{other_file:?}");
        // A test module (with a column-zero brace in a fixture) is cut, not scanned.
        let with_tests = "fn real() {}\n#[cfg(test)]\nmod tests {\n    const F: &str = \"x {\n}\n\";\n    fn t(p: &Path) { let _ = crate::profile_store::read_text(p); let _ = \"password\"; }\n}\n";
        let production = production_half(with_tests);
        assert!(production.contains("fn real()"));
        assert!(!production.contains("read_text"), "{production}");
    }

    // ── SEC-07: data-root writers keep the password out of the file (38-09 Task 1) ─────────────

    /// A private folder that is the data root of this thread's profile operations, so the shared
    /// sandbox data root (also written by tests of other modules) is never touched. Everything it
    /// stored is removed when it is dropped, also after a panic.
    struct Root {
        dir: PathBuf,
        prefix: String,
        keys: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl Root {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let prefix = format!("p{}n{n}", std::process::id());
            let dir = crate::ssh::user_data_dir().join(format!("ps-root-{prefix}"));
            std::fs::create_dir_all(&dir).unwrap();
            super::set_profile_root_for_test(Some(dir.clone()));
            Root {
                dir,
                prefix,
                keys: std::cell::RefCell::new(Vec::new()),
            }
        }

        /// A path directly in this root; the name is unique to this test. A name without an
        /// extension becomes a profile name (`.toml`), the only kind whose password is stored.
        fn path(&self, name: &str) -> PathBuf {
            let ext = if name.contains('.') { "" } else { ".toml" };
            let path = self.dir.join(format!("{}-{name}{ext}", self.prefix));
            self.keys.borrow_mut().push(path.clone());
            path
        }

        fn file(&self, name: &str, content: &str) -> PathBuf {
            let path = self.path(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        fn stored(&self, path: &std::path::Path) -> crate::secret_store::Lookup {
            self.keys.borrow_mut().push(path.to_path_buf());
            crate::secret_store::get(
                crate::secret_store::SecretKind::VpnPassword,
                &super::vpn_secret_key(path),
            )
        }

        /// What the stored password is bound to (SEC-BIND-01).
        fn bound(&self, path: &std::path::Path) -> crate::secret_store::Lookup {
            self.keys.borrow_mut().push(path.to_path_buf());
            crate::secret_store::get(
                crate::secret_store::SecretKind::VpnEndpoint,
                &super::vpn_secret_key(path),
            )
        }

        /// The store file that holds the binding.
        fn binding_file(&self, path: &std::path::Path) -> PathBuf {
            self.keys.borrow_mut().push(path.to_path_buf());
            crate::protected_dir::secrets_dir()
                .expect("the sandbox store")
                .join(crate::secret_store::file_name(
                    crate::secret_store::SecretKind::VpnEndpoint,
                    &super::vpn_secret_key(path),
                ))
        }

        /// A stored password without a binding, as a build before Phase 43.1 left it.
        fn put(&self, path: &std::path::Path, value: &str) {
            self.keys.borrow_mut().push(path.to_path_buf());
            crate::secret_store::put_verified(
                crate::secret_store::SecretKind::VpnPassword,
                &super::vpn_secret_key(path),
                value,
            )
            .expect("the test store must accept the value");
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            super::set_profile_root_for_test(None);
            for path in self.keys.borrow().iter() {
                super::drop_stored_for_test(path);
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    use crate::secret_store::Lookup;

    /// True when some line of `text` sets a top-level or table key named `password`.
    fn has_password_line(text: &str) -> bool {
        text.lines().any(|l| {
            let t = l.trim_start();
            t.strip_prefix("password")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
    }

    fn migration_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::secret_store::MIGRATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Forces every store write on this thread to fail until dropped.
    struct StoreDown;

    impl StoreDown {
        fn new() -> Self {
            crate::protected_dir::force_failure_for_test(Some("acl"));
            StoreDown
        }
    }

    impl Drop for StoreDown {
        fn drop(&mut self) {
            crate::protected_dir::force_failure_for_test(None);
        }
    }

    fn set_password(
        password: &str,
    ) -> impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String> + '_ {
        move |doc| {
            doc["endpoint"]["password"] = toml_edit::value(password);
            Ok(())
        }
    }

    #[test]
    fn update_text_on_a_data_root_profile_stores_the_password_and_leaves_it_out_of_the_file() {
        let _g = serial();
        let root = Root::new();
        let p = root.file(
            "ut",
            FULL_PROFILE.replace("password = \"secret\"\n", "").as_str(),
        );
        super::update_toml(&p, set_password("s3cret")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            !has_password_line(&text),
            "the file still has a password:\n{text}"
        );
        assert!(
            !text.contains("s3cret"),
            "the value is still in the file:\n{text}"
        );
        assert_eq!(root.stored(&p), Lookup::Found("s3cret".to_string()));
        for kept in [
            "# hand-added comment stays",
            "username = \"gold-fish\"",
            "name = \"OldName\"",
            "included_routes",
            "[listener.tun]",
        ] {
            assert!(text.contains(kept), "{kept} lost:\n{text}");
        }
    }

    #[test]
    fn update_text_strips_a_plain_text_password_the_edit_leaves_in_place() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("ut-plain", FULL_PROFILE);
        super::update_toml(&p, |doc| {
            doc["endpoint"]["name"] = toml_edit::value("Renamed");
            Ok(())
        })
        .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("name = \"Renamed\""), "{text}");
        assert!(!has_password_line(&text), "{text}");
        assert_eq!(root.stored(&p), Lookup::Found("secret".to_string()));
    }

    #[test]
    fn create_new_in_and_write_new_behave_the_same_in_the_data_root() {
        let _g = serial();
        let root = Root::new();
        let text = "# c\n[endpoint]\nhostname = \"h\"\npassword = \"pw-new\"\n";

        let a = root.path("new-a");
        super::create_new_in(&root.dir, &a, text.as_bytes()).unwrap();
        let on_disk = std::fs::read_to_string(&a).unwrap();
        assert!(!has_password_line(&on_disk), "{on_disk}");
        assert!(on_disk.contains("# c") && on_disk.contains("hostname = \"h\""));
        assert_eq!(root.stored(&a), Lookup::Found("pw-new".to_string()));

        let b = root.path("new-b");
        super::write_new(&b, text.as_bytes()).unwrap();
        let on_disk = std::fs::read_to_string(&b).unwrap();
        assert!(!has_password_line(&on_disk), "{on_disk}");
        assert_eq!(root.stored(&b), Lookup::Found("pw-new".to_string()));
    }

    #[test]
    fn a_refused_create_new_in_never_touches_the_stored_password_of_the_existing_profile() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("exists", NO_PASSWORD_PROFILE);
        root.put(&p, "original");
        let err = super::create_new_in(
            &root.dir,
            &p,
            b"[endpoint]\nhostname = \"x\"\npassword = \"intruder\"\n",
        )
        .unwrap_err();
        assert_eq!(err, "PROFILE_EXISTS");
        assert_eq!(root.stored(&p), Lookup::Found("original".to_string()));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), NO_PASSWORD_PROFILE);
    }

    #[test]
    fn a_failed_create_new_in_gives_the_store_back_what_it_held() {
        let _g = serial();
        let root = Root::new();
        // The longest name a folder takes: the temp file beside it has no room for its own ending.
        let room = 255 - root.prefix.len() - "-.toml".len();
        let p = root.path(&"n".repeat(room));
        root.put(&p, "older");
        let text = b"[endpoint]\nhostname = \"x\"\npassword = \"newer\"\n";
        let err = super::create_new_in(&root.dir, &p, text).unwrap_err();
        assert!(err.starts_with(super::WRITE_FAILED), "{err}");
        assert_eq!(root.stored(&p), Lookup::Found("older".to_string()));
        assert_eq!(root.bound(&p), Lookup::Missing);

        super::drop_stored_for_test(&p);
        assert!(super::create_new_in(&root.dir, &p, text).is_err());
        assert_eq!(root.stored(&p), Lookup::Missing);
    }

    #[test]
    fn a_file_outside_the_data_root_keeps_its_password_and_stores_nothing_e08() {
        let _g = serial();
        let root = Root::new();
        let text = "[endpoint]\nhostname = \"h\"\npassword = \"export-pw\"\n";

        // A staging folder outside the data root.
        let staging = std::env::temp_dir().join(format!("tt-staging-{}", root.prefix));
        std::fs::create_dir_all(&staging).unwrap();
        let staged = staging.join("x.toml");
        super::create_file_in(&staging, &staged, text.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), text);
        assert_eq!(root.stored(&staged), Lookup::Missing);
        std::fs::remove_dir_all(&staging).ok();

        // A sub-folder of the data root is not "directly in" it either.
        let nested_dir = root.dir.join("export-staging");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested = nested_dir.join(format!("{}-nested.toml", root.prefix));
        super::create_file_in(&root.dir, &nested, text.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), text);
        assert_eq!(root.stored(&nested), Lookup::Missing);
        super::update_text(&nested, |t| Ok(format!("{t}# edited\n"))).unwrap();
        assert!(std::fs::read_to_string(&nested)
            .unwrap()
            .contains("export-pw"));
        assert_eq!(root.stored(&nested), Lookup::Missing);
    }

    #[test]
    fn a_failed_store_keeps_the_password_in_the_file_and_sets_the_warning_once() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let p = root.file("down", NO_PASSWORD_PROFILE);
        {
            let _down = StoreDown::new();
            super::update_toml(&p, set_password("kept-in-file")).unwrap();
        }
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("password = \"kept-in-file\""),
            "a failed store must not cost the user the password:\n{text}"
        );
        assert_eq!(root.stored(&p), Lookup::Missing);
        let warning = crate::secret_store::take_secret_migration_warning()
            .expect("the failure is noted for the D-05 warning");
        assert!(
            warning.starts_with("SECRET_MIGRATION_INCOMPLETE|vpn=1"),
            "{warning}"
        );
        assert!(warning.ends_with("cause=SECRET_FOLDER_UNSAFE"), "{warning}");
        assert_eq!(crate::secret_store::take_secret_migration_warning(), None);
    }

    #[test]
    fn text_that_does_not_parse_is_written_unchanged_and_stores_nothing() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let broken = "[endpoint\npassword = \"half\"\n";
        let p = root.path("broken");
        super::write_new(&p, broken.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), broken);
        assert_eq!(root.stored(&p), Lookup::Missing);

        let empty = "[endpoint]\npassword = \"\"\n";
        let q = root.path("empty-pw");
        super::write_new(&q, empty.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&q).unwrap(), empty);
        assert_eq!(root.stored(&q), Lookup::Missing);

        let not_text = root.path("binary");
        super::write_new(&not_text, &[0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(std::fs::read(&not_text).unwrap(), vec![0xff, 0xfe, 0x00]);
        assert_eq!(crate::secret_store::take_secret_migration_warning(), None);
    }

    #[test]
    fn an_edit_that_touches_no_password_on_a_stripped_file_leaves_the_store_alone() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("stripped", NO_PASSWORD_PROFILE);
        root.put(&p, "kept-in-store");
        super::update_toml(&p, |doc| {
            doc["endpoint"]["username"] = toml_edit::value("someone-else");
            Ok(())
        })
        .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("username = \"someone-else\""), "{text}");
        assert!(!has_password_line(&text), "{text}");
        assert_eq!(root.stored(&p), Lookup::Found("kept-in-store".to_string()));
    }

    #[test]
    fn a_password_with_cyrillic_quotes_and_a_newline_survives_byte_for_byte() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("unicode", NO_PASSWORD_PROFILE);
        let password = "Пароль \"в кавычках\" \\ и\nвторая строка ✓";
        super::update_toml(&p, set_password(password)).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!has_password_line(&text), "{text}");
        assert_eq!(root.stored(&p), Lookup::Found(password.to_string()));
        assert_eq!(super::resolve_password(&p), Ok(Some(password.to_string())));
        assert_eq!(
            super::read_endpoint_password(&p),
            Ok(Some(password.to_string()))
        );
    }

    #[test]
    fn the_pure_chokepoint_strips_only_for_a_data_root_destination() {
        let _g = serial();
        let root = Root::new();
        let dest = root.path("pure");
        let text = "# c\n[endpoint]\nhostname = \"h\"\npassword = \"pure-pw\"\n";

        let out = super::protect_text(&dest, text).text;
        assert_eq!(out, "# c\n[endpoint]\nhostname = \"h\"\n");
        assert_eq!(root.stored(&dest), Lookup::Found("pure-pw".to_string()));

        // The same text for a destination outside the data root comes back byte for byte.
        let elsewhere = std::env::temp_dir().join("tt-protect-elsewhere.toml");
        assert_eq!(super::protect_text(&elsewhere, text).text, text);
        assert_eq!(
            super::protect_text(&dest, "no = \"password\"\n").text,
            "no = \"password\"\n"
        );
    }

    #[test]
    fn the_pure_chokepoint_keeps_the_text_when_the_store_is_down_and_a_newer_value_wins() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let dest = root.path("pure-down");
        let text = "[endpoint]\npassword = \"will-stay\"\n";
        {
            let _down = StoreDown::new();
            assert_eq!(super::protect_text(&dest, text).text, text);
        }
        assert_eq!(root.stored(&dest), Lookup::Missing);
        assert!(crate::secret_store::take_secret_migration_warning().is_some());
        // A new password replaces the stored one (the edit is the newest value).
        root.put(&dest, "older");
        assert_eq!(super::protect_text(&dest, text).text, "[endpoint]\n");
        assert_eq!(root.stored(&dest), Lookup::Found("will-stay".to_string()));
    }

    fn failing_write(_: &std::path::Path, _: &[u8]) -> Result<(), String> {
        Err("PLANTED_WRITE_FAILURE".to_string())
    }

    #[test]
    fn a_failed_write_puts_the_previous_stored_password_back() {
        let _g = serial();
        let root = Root::new();
        let new_text = "# c\n[endpoint]\nhostname = \"h\"\npassword = \"unsaved-pw\"\n";

        // An already-stripped profile: its only password is the stored one.
        let stripped = root.file("rollback-old", NO_PASSWORD_PROFILE);
        root.put(&stripped, "old-pw");
        let result = super::write_protected(&stripped, new_text.as_bytes(), failing_write);
        assert_eq!(result, Err("PLANTED_WRITE_FAILURE".to_string()));
        assert_eq!(
            root.stored(&stripped),
            Lookup::Found("old-pw".to_string()),
            "the unsaved value must not replace the only copy of the old one"
        );
        assert_eq!(
            std::fs::read_to_string(&stripped).unwrap(),
            NO_PASSWORD_PROFILE
        );

        // No entry before the write: none after the failed write.
        let fresh = root.file("rollback-none", NO_PASSWORD_PROFILE);
        assert_eq!(root.stored(&fresh), Lookup::Missing);
        let result = super::write_protected(&fresh, new_text.as_bytes(), failing_write);
        assert!(result.is_err());
        assert_eq!(root.stored(&fresh), Lookup::Missing);

        // A write that succeeds keeps the new value.
        super::write_protected(
            &stripped,
            new_text.as_bytes(),
            crate::commands::manifest::write_bytes_atomic,
        )
        .expect("a real write");
        super::assert_stripped_and_stored(&stripped, "unsaved-pw");
    }

    #[test]
    fn a_guard_write_that_fails_on_disk_keeps_the_old_stored_password() {
        let _g = serial();
        let root = Root::new();
        // A non-empty folder under a profile name: the atomic rename onto it fails.
        let blocked = root.path("rollback-disk");
        std::fs::create_dir_all(blocked.join("blocker")).unwrap();
        root.put(&blocked, "old-pw");
        let guard = super::lock(&blocked).expect("the path is inside the data root");
        let result = guard.write_text("[endpoint]\nhostname = \"h\"\npassword = \"unsaved-pw\"\n");
        drop(guard);
        assert!(result.is_err(), "the write must fail");
        assert_eq!(root.stored(&blocked), Lookup::Found("old-pw".to_string()));
    }

    // ── SEC-07: absorb on read, at startup and on change (38-09 Task 2) ────────────────────────

    const PLAIN_PROFILE: &str = "# keep me\n[endpoint]\nhostname = \"h.example\"\nusername = \"u\"\npassword = \"plain-pw\"\n";

    #[test]
    fn absorb_password_moves_the_password_into_an_empty_store() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("abs-empty", PLAIN_PROFILE);
        assert_eq!(root.stored(&p), Lookup::Missing);
        assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!has_password_line(&text), "{text}");
        assert!(
            text.contains("# keep me") && text.contains("username = \"u\""),
            "{text}"
        );
        assert_eq!(root.stored(&p), Lookup::Found("plain-pw".to_string()));
        assert_eq!(
            super::absorb_password(&p),
            Ok(None),
            "nothing left to absorb"
        );
    }

    #[test]
    fn the_file_value_wins_over_a_different_stored_value_e04() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("abs-wins", PLAIN_PROFILE);
        root.put(&p, "old-in-store");
        assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
        assert_eq!(root.stored(&p), Lookup::Found("plain-pw".to_string()));
        assert!(!has_password_line(&std::fs::read_to_string(&p).unwrap()));
    }

    #[test]
    fn a_failed_absorb_leaves_the_file_as_it_was_and_still_returns_the_file_value() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let p = root.file("abs-down", PLAIN_PROFILE);
        let before = std::fs::read(&p).unwrap();
        {
            let _down = StoreDown::new();
            assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
            assert_eq!(
                super::resolve_password(&p),
                Ok(Some("plain-pw".to_string()))
            );
        }
        assert_eq!(
            std::fs::read(&p).unwrap(),
            before,
            "no strip without a verified copy"
        );
        let warning = crate::secret_store::take_secret_migration_warning().expect("noted");
        assert!(
            warning.starts_with("SECRET_MIGRATION_INCOMPLETE|vpn=2"),
            "{warning}"
        );
        // The store is back: the next absorb completes the move.
        assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
        assert!(!has_password_line(&std::fs::read_to_string(&p).unwrap()));
    }

    #[test]
    fn a_profile_outside_the_data_root_is_never_absorbed_e08() {
        let _g = serial();
        // No root override: the shared sandbox data root is the root, the file is in a sub-folder.
        let p = sandbox_file("abs-foreign", PLAIN_PROFILE);
        assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
        assert_eq!(
            super::resolve_password(&p),
            Ok(Some("plain-pw".to_string()))
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), PLAIN_PROFILE);
        assert_eq!(
            crate::secret_store::get(
                crate::secret_store::SecretKind::VpnPassword,
                &super::vpn_secret_key(&p)
            ),
            Lookup::Missing
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn a_sub_folder_profile_never_reads_the_stored_password_of_the_root_profile_with_its_name() {
        let _g = serial();
        let root = Root::new();
        let top = root.file("same-name", NO_PASSWORD_PROFILE);
        root.put(&top, "root-secret");
        let sub_dir = root.dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let nested = sub_dir.join(top.file_name().unwrap());
        std::fs::write(&nested, NO_PASSWORD_PROFILE).unwrap();
        assert_eq!(
            super::vpn_secret_key(&nested),
            super::vpn_secret_key(&top),
            "the precondition: both files map to one store key"
        );

        assert_eq!(super::resolve_password(&nested), Ok(None));
        assert_eq!(
            super::read_text_with_password(&nested),
            Ok(NO_PASSWORD_PROFILE.to_string()),
            "nothing may be filled in from the root profile's entry"
        );
        assert_eq!(
            super::resolve_password(&top),
            Ok(Some("root-secret".to_string())),
            "the root profile keeps its own password"
        );
    }

    /// Runs `work` on a worker thread inside the profile root `root` and fails after 10 seconds
    /// instead of hanging: a step that re-entered the profile lock would block forever.
    fn on_worker<T: Send + 'static>(
        root: &std::path::Path,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        let root = root.to_path_buf();
        std::thread::spawn(move || {
            super::set_profile_root_for_test(Some(root));
            let _ = tx.send(work());
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("resolve_password re-entered the profile lock")
    }

    #[test]
    fn resolve_password_absorbs_a_plain_text_profile_without_re_entering_the_lock() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("res-plain", PLAIN_PROFILE);
        let path = p.clone();
        let result = on_worker(&root.dir, move || super::resolve_password(&path));
        assert_eq!(result, Ok(Some("plain-pw".to_string())));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!has_password_line(&text), "{text}");
        assert_eq!(root.stored(&p), Lookup::Found("plain-pw".to_string()));
    }

    #[test]
    fn read_text_with_password_absorbs_but_still_returns_text_with_the_password() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("rt-plain", PLAIN_PROFILE);
        let path = p.clone();
        let text =
            on_worker(&root.dir, move || super::read_text_with_password(&path)).expect("must read");
        assert_eq!(password_of(&text).as_deref(), Some("plain-pw"));
        assert!(text.contains("# keep me"), "{text}");
        let on_disk = std::fs::read_to_string(&p).unwrap();
        assert!(!has_password_line(&on_disk), "{on_disk}");
        assert_eq!(root.stored(&p), Lookup::Found("plain-pw".to_string()));
        // The second read gets the password from the store.
        let again = super::read_text_with_password(&p).unwrap();
        assert_eq!(password_of(&again).as_deref(), Some("plain-pw"));
    }

    fn snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        let mut all: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().to_string_lossy().to_string(),
                    std::fs::read(e.path()).unwrap(),
                    e.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    #[test]
    fn absorb_all_profiles_migrates_toml_and_recovered_and_is_idempotent() {
        let _g = serial();
        let root = Root::new();
        let a = root.file("a.toml", PLAIN_PROFILE);
        let b = root.file("b.toml", NO_PASSWORD_PROFILE);
        let c = root.file("c.toml.recovered", PLAIN_PROFILE);
        let notes = root.file("notes.txt", "password = \"not-a-profile\"\n");
        let nested_dir = root.dir.join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested = nested_dir.join("deep.toml");
        std::fs::write(&nested, PLAIN_PROFILE).unwrap();
        let b_before = std::fs::read(&b).unwrap();
        let notes_before = std::fs::read(&notes).unwrap();

        assert_eq!(super::absorb_all_profiles(), 0);

        for p in [&a, &c] {
            let text = std::fs::read_to_string(p).unwrap();
            assert!(!has_password_line(&text), "{text}");
            assert_eq!(root.stored(p), Lookup::Found("plain-pw".to_string()));
        }
        assert_eq!(std::fs::read(&b).unwrap(), b_before);
        assert_eq!(std::fs::read(&notes).unwrap(), notes_before);
        assert_eq!(root.stored(&b), Lookup::Missing);
        assert_eq!(
            std::fs::read_to_string(&nested).unwrap(),
            PLAIN_PROFILE,
            "never recurses"
        );

        let first = snapshot(&root.dir);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(super::absorb_all_profiles(), 0);
        assert_eq!(snapshot(&root.dir), first, "a second run writes nothing");
        assert_eq!(root.stored(&a), Lookup::Found("plain-pw".to_string()));
    }

    #[test]
    fn absorb_all_profiles_counts_and_notes_a_failed_store_and_keeps_every_file() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let a = root.file("fa.toml", PLAIN_PROFILE);
        let b = root.file("fb.toml", PLAIN_PROFILE);
        let before = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        let failures = {
            let _down = StoreDown::new();
            super::absorb_all_profiles()
        };
        assert_eq!(failures, 2);
        assert_eq!(
            (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()),
            before
        );
        let warning = crate::secret_store::take_secret_migration_warning().expect("noted");
        assert!(
            warning.starts_with("SECRET_MIGRATION_INCOMPLETE|vpn=2,ssh=0,cause="),
            "{warning}"
        );
        // A data root that cannot be listed is one failure with a fixed code.
        let missing = root.dir.join("gone");
        assert_eq!(super::absorb_all_in(&missing), 1);
        assert_eq!(
            crate::secret_store::take_secret_migration_warning().as_deref(),
            Some("SECRET_MIGRATION_INCOMPLETE|vpn=1,ssh=0,cause=PROFILE_LIST_FAILED")
        );
    }

    #[test]
    fn an_interrupted_move_is_finished_by_the_next_absorb_with_the_file_value() {
        let _g = serial();
        let root = Root::new();
        // The app stopped after the store write and before the strip: both hold the value.
        let p = root.file("interrupted", PLAIN_PROFILE);
        root.put(&p, "plain-pw");
        assert_eq!(super::absorb_password(&p), Ok(Some("plain-pw".to_string())));
        assert!(!has_password_line(&std::fs::read_to_string(&p).unwrap()));
        assert_eq!(root.stored(&p), Lookup::Found("plain-pw".to_string()));

        // The store write succeeded and the file write failed: the store holds a newer value than
        // the file; the file's value wins at the next absorb (documented in protect_text).
        let q = root.file(
            "split",
            PLAIN_PROFILE.replace("plain-pw", "file-wins").as_str(),
        );
        root.put(&q, "from-the-failed-write");
        assert_eq!(
            super::absorb_password(&q),
            Ok(Some("file-wins".to_string()))
        );
        assert_eq!(root.stored(&q), Lookup::Found("file-wins".to_string()));
    }

    #[test]
    fn absorb_errors_are_stable_codes_without_paths() {
        let _g = serial();
        let root = Root::new();
        let missing = root.path("absent");
        let err = super::absorb_password(&missing).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "{err}");
        let broken = root.file("broken-abs", "[endpoint\npassword = = \"leaky\"\n");
        assert_eq!(
            super::absorb_password(&broken),
            Err("PROFILE_PARSE_FAILED".to_string())
        );
    }

    // ── startup order (38-09 Task 2, T-38-26) ─────────────────────────────────────────────────

    const ABSORB_CALL: &str = "profile_store::absorb_all_profiles()";
    const ENSURE_CALL: &str = "protected_dir::ensure(";
    /// WR-02: a saved connection kept under another file name gets a profile name before the
    /// absorb, so the absorb that follows moves its password.
    const MOVE_CALL: &str = "manifest::move_tracked_profiles_into_root()";
    /// E-03 / E-19: the orphan sweep must run after the absorb, so every live profile owns its entry.
    const SWEEP_CALL: &str = "profile_store::sweep_orphan_vpn_secrets()";
    /// The things that must not start before the absorb: `(name, literal in lib.rs)`.
    const AFTER_ABSORB: [(&str, &str); 4] = [
        ("the sweep", "net_egress::sweep_stale_overrides()"),
        (
            "the window reveal",
            "tray::restore_main_window_to_front(app.handle())",
        ),
        ("the tray", "tray::build_tray_menu("),
        (
            "the configs watcher",
            "commands::manifest::start_configs_watcher(",
        ),
    ];

    /// The text of `.setup(|app| ...)` in `lib.rs`: from its opening to the invoke handler list.
    fn setup_slice(lib_src: &str) -> Option<&str> {
        let start = lib_src.find(".setup(|app|")?;
        let end = lib_src[start..]
            .find(".invoke_handler(")
            .map_or(lib_src.len(), |i| start + i);
        Some(&lib_src[start..end])
    }

    /// `None` when the startup order holds, else one sentence naming every anchor that is wrong or
    /// missing. A renamed anchor fails loudly instead of passing.
    fn startup_order_violation(lib_src: &str) -> Option<String> {
        let src = lib_src.replace("\r\n", "\n");
        let Some(setup) = setup_slice(&src) else {
            return Some("the `.setup(|app|` anchor is missing".to_string());
        };
        let Some(absorb) = setup.find(ABSORB_CALL) else {
            return Some(format!("anchor missing: {ABSORB_CALL}"));
        };
        let mut problems = Vec::new();
        match setup.find(SWEEP_CALL) {
            None => problems.push(format!("anchor missing: {SWEEP_CALL}")),
            Some(sweep) if sweep <= absorb => {
                problems.push(format!("{SWEEP_CALL} must come after {ABSORB_CALL}"));
            }
            Some(_) => {}
        }
        match setup.find(ENSURE_CALL) {
            None => problems.push(format!("anchor missing: {ENSURE_CALL}")),
            Some(ensure) if ensure >= absorb => {
                problems.push(format!("{ENSURE_CALL} must come before {ABSORB_CALL}"));
            }
            Some(_) => {}
        }
        match setup.find(MOVE_CALL) {
            None => problems.push(format!("anchor missing: {MOVE_CALL}")),
            Some(mv) if mv >= absorb => {
                problems.push(format!("{MOVE_CALL} must come before {ABSORB_CALL}"));
            }
            Some(mv) if setup.find(ENSURE_CALL).is_some_and(|ensure| ensure >= mv) => {
                problems.push(format!("{ENSURE_CALL} must come before {MOVE_CALL}"));
            }
            Some(_) => {}
        }
        for (name, literal) in AFTER_ABSORB {
            match setup.find(literal) {
                None => problems.push(format!("anchor missing: {name} ({literal})")),
                Some(at) if absorb >= at => {
                    problems.push(format!("{ABSORB_CALL} must come before {name} ({literal})"))
                }
                Some(_) => {}
            }
        }
        (!problems.is_empty()).then(|| problems.join("; "))
    }

    #[test]
    fn the_absorb_runs_in_setup_after_the_protected_folder_and_before_everything_else() {
        let lib = include_str!("lib.rs").replace("\r\n", "\n");
        let setup = setup_slice(&lib).expect("the .setup(|app| closure");
        assert_eq!(
            setup.matches(ABSORB_CALL).count(),
            1,
            "one absorb call in setup"
        );
        let absorb = setup.find(ABSORB_CALL).unwrap();
        let ensure = setup
            .find(ENSURE_CALL)
            .expect("the protected folder is prepared in setup");
        assert!(ensure < absorb, "{ENSURE_CALL} must come before the absorb");
        assert_eq!(
            setup.matches(MOVE_CALL).count(),
            1,
            "one move call in setup"
        );
        let mv = setup.find(MOVE_CALL).unwrap();
        assert!(
            ensure < mv && mv < absorb,
            "{MOVE_CALL} must come after {ENSURE_CALL} and before the absorb"
        );
        for (name, literal) in AFTER_ABSORB {
            let at = setup
                .find(literal)
                .unwrap_or_else(|| panic!("anchor missing: {name} ({literal})"));
            assert!(
                absorb < at,
                "the absorb must come before {name} ({literal})"
            );
        }
        assert_eq!(startup_order_violation(&lib), None);
    }

    /// `lib` with the absorb line removed and put back on the line after the first line holding
    /// `anchor`.
    fn absorb_moved_after(lib: &str, anchor: &str) -> String {
        let mut lines: Vec<&str> = lib.lines().collect();
        let absorb_line = lines
            .iter()
            .position(|l| l.contains(ABSORB_CALL))
            .expect("absorb line");
        let moved = lines.remove(absorb_line);
        let anchor_line = lines
            .iter()
            .position(|l| l.contains(anchor))
            .expect("anchor line");
        lines.insert(anchor_line + 1, moved);
        lines.join("\n")
    }

    #[test]
    fn moving_the_absorb_after_any_anchor_fails_the_order_check_and_names_it() {
        let lib = include_str!("lib.rs").replace("\r\n", "\n");
        for (name, literal) in AFTER_ABSORB {
            let broken = absorb_moved_after(&lib, literal);
            let violation = startup_order_violation(&broken)
                .unwrap_or_else(|| panic!("a late absorb passed: after {name}"));
            assert!(violation.contains(literal), "{violation}");
        }
        // The absorb placed before the folder is prepared is a violation too.
        let mut lines: Vec<&str> = lib.lines().collect();
        let absorb_line = lines.iter().position(|l| l.contains(ABSORB_CALL)).unwrap();
        let moved = lines.remove(absorb_line);
        let ensure_line = lines.iter().position(|l| l.contains(ENSURE_CALL)).unwrap();
        lines.insert(ensure_line, moved);
        let early = lines.join("\n");
        let violation = startup_order_violation(&early).expect("an early absorb passed");
        assert!(violation.contains(ENSURE_CALL), "{violation}");
        // WR-02: the move line placed just after the absorb line, or deleted, fails and names it.
        let mut lines: Vec<&str> = lib.lines().collect();
        let move_line = lines.iter().position(|l| l.contains(MOVE_CALL)).unwrap();
        let moved = lines.remove(move_line);
        let absorb_line = lines.iter().position(|l| l.contains(ABSORB_CALL)).unwrap();
        let without_move = lines.join("\n");
        let mut late = lines.clone();
        late.insert(absorb_line + 1, moved);
        let late = late.join("\n");
        let violation = startup_order_violation(&late).expect("a late move passed");
        assert!(violation.contains(MOVE_CALL), "{violation}");
        let violation = startup_order_violation(&without_move).expect("a deleted move passed");
        assert!(violation.contains(MOVE_CALL), "{violation}");
        // A deleted or renamed anchor is reported, not skipped.
        for literal in [ABSORB_CALL, ENSURE_CALL, SWEEP_CALL, MOVE_CALL]
            .into_iter()
            .chain(AFTER_ABSORB.into_iter().map(|(_, l)| l))
        {
            let renamed = lib.replace(literal, "renamed_anchor(");
            let violation = startup_order_violation(&renamed)
                .unwrap_or_else(|| panic!("a missing anchor passed: {literal}"));
            assert!(violation.contains("anchor missing"), "{violation}");
        }
        assert!(startup_order_violation("fn main() {}").is_some());
    }

    // ── SEC-BIND-01: a stored password belongs to one endpoint (Phase 43.1) ───────────────────

    const BOUND_PROFILE: &str = r#"# keep me
[endpoint]
hostname = "vpn.example.com"
custom_sni = "front.example.com"
addresses = ["203.0.113.10:443", "vpn.example.com:443"]
username = "u"
upstream_protocol = "http2"
skip_verification = false
certificate = """
-----BEGIN CERTIFICATE-----
QUJD
-----END CERTIFICATE-----
"""
"#;

    fn some(value: &str) -> Result<Option<String>, String> {
        Ok(Some(value.to_string()))
    }

    /// `text` with `from` replaced by `to`; a fixture that lost `from` fails the test.
    fn edited(text: &str, from: &str, to: &str) -> String {
        let out = text.replacen(from, to, 1);
        assert_ne!(out, text, "the fixture has no {from:?}");
        out
    }

    /// Is a password stored for this profile that belongs to another endpoint?
    fn held_back(path: &std::path::Path) -> bool {
        matches!(super::resolve(path), Ok(super::Resolved::HeldBack))
    }

    /// The profile the way somebody else's server would want it.
    fn hijacked() -> String {
        edited(
            BOUND_PROFILE,
            "\"203.0.113.10:443\", \"vpn.example.com:443\"",
            "\"198.51.100.66:443\"",
        )
    }

    #[test]
    fn a_stored_password_goes_only_to_the_endpoint_it_was_stored_for() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        super::assert_stripped_and_stored(&p, "pw");
        let own = std::fs::read_to_string(&p).unwrap();
        assert_eq!(super::resolve_password(&p), some("pw"));
        assert!(!held_back(&p));

        let whole_certificate = &own[own.find("certificate = ").unwrap()..];
        for (what, from, to) in [
            (
                "host",
                "hostname = \"vpn.example.com\"",
                "hostname = \"evil.example.net\"",
            ),
            ("SNI", "front.example.com", "evil.example.net"),
            ("no SNI", "custom_sni = \"front.example.com\"\n", ""),
            ("address", "203.0.113.10:443", "198.51.100.66:443"),
            ("port", "203.0.113.10:443", "203.0.113.10:8443"),
            (
                "one address more",
                "addresses = [",
                "addresses = [\"198.51.100.66:443\", ",
            ),
            ("one address less", "\"203.0.113.10:443\", ", ""),
            ("certificate", "QUJD", "WFla"),
            ("no certificate", whole_certificate, ""),
            (
                "certificate not checked",
                "skip_verification = false",
                "skip_verification = true",
            ),
            // The core takes a number for a flag.
            (
                "the same with a number",
                "skip_verification = false",
                "skip_verification = 1",
            ),
        ] {
            let changed = edited(&own, from, to);
            std::fs::write(&p, &changed).unwrap();
            assert_eq!(super::resolve_password(&p), Ok(None), "{what}");
            assert!(held_back(&p), "{what}");
            assert_eq!(
                super::read_text_with_password(&p),
                Ok(changed),
                "{what}: a start or an export got the password"
            );
            assert_eq!(
                root.stored(&p),
                Lookup::Found("pw".to_string()),
                "{what}: the password was not kept for its own endpoint"
            );
        }

        std::fs::write(&p, &own).unwrap();
        assert_eq!(
            super::resolve_password(&p),
            some("pw"),
            "changed back, nobody has to type it"
        );
    }

    #[test]
    fn a_harmless_edit_does_not_cost_the_password() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-spelling", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let own = std::fs::read_to_string(&p).unwrap();
        for (what, from, to) in [
            (
                "letter case and spaces",
                "hostname = \"vpn.example.com\"",
                "hostname = \" VPN.Example.com \"",
            ),
            (
                "order of the addresses, one twice, an empty one",
                "[\"203.0.113.10:443\", \"vpn.example.com:443\"]",
                "[\"vpn.example.com:443\", \"\", \"203.0.113.10:443\", \"203.0.113.10:443\"]",
            ),
            ("line breaks of the certificate", "QUJD\n", "QU\r\nJD\r\n"),
            ("a default left out", "skip_verification = false\n", ""),
            ("login", "username = \"u\"", "username = \"other\""),
            ("protocol", "\"http2\"", "\"http3\""),
            ("comment", "# keep me", "# edited by hand"),
            (
                "a key that does not say where the password goes",
                "username = \"u\"",
                "username = \"u\"\ndns_upstreams = [\"1.1.1.1\"]\nanti_dpi = true",
            ),
        ] {
            std::fs::write(&p, edited(&own, from, to)).unwrap();
            assert_eq!(super::resolve_password(&p), some("pw"), "{what}");
            assert!(!held_back(&p), "{what}");
        }
    }

    /// The core may learn a key that sends the password elsewhere. This fails then, so that somebody
    /// decides whether `endpoint_id` has to know it.
    #[test]
    fn every_endpoint_key_of_the_core_is_sorted() {
        const BOUND: [&str; 5] = [
            "addresses",
            "certificate",
            "custom_sni",
            "hostname",
            "skip_verification",
        ];
        const NO_MATTER: [&str; 9] = [
            "anti_dpi",
            "client_random",
            "client_random_auth_key",
            "dns_upstreams",
            "has_ipv6",
            "password",
            "tls_profile",
            "upstream_protocol",
            "username",
        ];
        let core = include_str!("../../../trusttunnel/src/config.cpp").replace("\r\n", "\n");
        let body = core
            .split("build_endpoint(const toml::table &config) {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("build_endpoint is gone from the core");
        let mut keys: Vec<&str> = body
            .split("config[\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut known: Vec<&str> = BOUND.iter().chain(&NO_MATTER).copied().collect();
        known.sort_unstable();
        assert_eq!(keys, known);
    }

    /// The same for the keys above the tables: none of them may decide which server gets the
    /// password, unless the copy the core is started with never carries it.
    #[test]
    fn every_top_level_key_of_the_core_is_sorted() {
        const NEVER_IN_THE_COPY: [&str; 1] = [crate::session_override::SESSION_CACHE_KEY];
        // `endpoint` is sorted above. The rest says what goes into the tunnel and how, or how much
        // is logged; `dns_upstreams` can only lead to another address, where the certificate fails.
        const NO_MATTER: [&str; 19] = [
            "connect_retry",
            "dns_upstreams",
            "endpoint",
            "exclusions",
            "exclusions_file",
            "exclusions_preresolve_enabled",
            "exclusions_preresolve_max_queries",
            "exclusions_scannable_ports",
            "exclusions_tcp_early_ack_enabled",
            "killswitch_allow_ports",
            "killswitch_enabled",
            "listener",
            "loglevel",
            "post_quantum_group_enabled",
            "postponement_window_ms",
            "process_block_file",
            "process_direct_file",
            "process_proxy_file",
            "vpn_mode",
        ];
        let core = include_str!("../../../trusttunnel/src/config.cpp").replace("\r\n", "\n");
        let body = core
            .split("TrustTunnelConfig::build_config(const toml::table &config) {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("build_config is gone from the core");
        let mut keys: Vec<&str> = ["config[\"", "config.get(\"", "load_file_content(config, \""]
            .iter()
            .flat_map(|before| body.split(before).skip(1))
            .filter_map(|rest| rest.split('"').next())
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut known: Vec<&str> = NEVER_IN_THE_COPY
            .iter()
            .chain(&NO_MATTER)
            .copied()
            .collect();
        known.sort_unstable();
        assert_eq!(keys, known);
    }

    #[test]
    fn a_password_of_an_earlier_build_is_bound_at_the_first_start() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-upgrade", BOUND_PROFILE);
        root.put(&p, "pw");
        let empty = root.file("bind-upgrade-none", BOUND_PROFILE);
        assert_eq!(root.bound(&p), Lookup::Missing);

        assert_eq!(super::absorb_all_in(&root.dir), 0);
        let own = root.bound(&p);
        assert!(matches!(own, Lookup::Found(_)), "the entry was not bound");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), BOUND_PROFILE);
        assert_eq!(super::resolve_password(&p), some("pw"));
        assert_eq!(
            root.bound(&empty),
            Lookup::Missing,
            "a profile without a password has nothing to bind"
        );

        // From here on an edit counts, and the next start does not take it over.
        std::fs::write(&p, hijacked()).unwrap();
        assert_eq!(super::absorb_all_in(&root.dir), 0);
        assert_eq!(root.bound(&p), own);
        assert_eq!(super::resolve_password(&p), Ok(None));
        assert!(held_back(&p));
    }

    #[test]
    fn the_first_read_binds_what_the_start_could_not() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-read", BOUND_PROFILE);
        root.put(&p, "pw");
        assert_eq!(super::resolve_password(&p), some("pw"));
        assert!(matches!(root.bound(&p), Lookup::Found(_)));
        std::fs::write(&p, hijacked()).unwrap();
        assert_eq!(super::resolve_password(&p), Ok(None));
    }

    #[test]
    fn a_save_without_a_password_never_approves_an_outside_edit() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-save", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let own = root.bound(&p);
        std::fs::write(&p, hijacked()).unwrap();

        super::update_toml(&p, |doc| {
            doc["vpn_mode"] = toml_edit::value("selective");
            Ok(())
        })
        .unwrap();
        // The editor sends back the endpoint it was opened with, and no password.
        save_client_config(
            p.to_string_lossy().to_string(),
            serde_json::json!({ "endpoint": {
                "hostname": "vpn.example.com",
                "addresses": ["198.51.100.66:443"],
                "name": "Renamed",
                "password": "",
            } }),
        )
        .unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("Renamed"));
        assert_eq!(root.bound(&p), own);
        assert_eq!(super::resolve_password(&p), Ok(None));
        assert!(held_back(&p));
    }

    #[test]
    fn a_typed_password_belongs_to_the_endpoint_it_is_saved_with() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-typed", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        std::fs::write(&p, hijacked()).unwrap();
        assert!(held_back(&p));

        super::update_toml(&p, set_password("typed")).unwrap();
        super::assert_stripped_and_stored(&p, "typed");
        assert_eq!(super::resolve_password(&p), some("typed"));
        assert!(!held_back(&p));
        std::fs::write(&p, BOUND_PROFILE).unwrap();
        assert_eq!(super::resolve_password(&p), Ok(None));
    }

    #[test]
    fn a_password_written_into_the_file_by_hand_belongs_to_that_file() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-hand", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        // Somebody else's server with somebody else's password: the stored one is not sent there.
        std::fs::write(
            &p,
            edited(
                &hijacked(),
                "username = \"u\"",
                "username = \"u\"\npassword = \"theirs\"",
            ),
        )
        .unwrap();
        assert_eq!(super::resolve_password(&p), some("theirs"));
        super::assert_stripped_and_stored(&p, "theirs");
        assert_eq!(super::resolve_password(&p), some("theirs"));
    }

    #[test]
    fn a_binding_that_cannot_be_read_holds_the_password_back() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-damaged", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        std::fs::write(root.binding_file(&p), b"not a store file").unwrap();
        assert_eq!(super::resolve_password(&p), Ok(None));
        assert!(held_back(&p));
        assert_eq!(super::absorb_all_in(&root.dir), 0);
        assert_eq!(
            root.bound(&p),
            Lookup::Unavailable,
            "a start must not bind over what it cannot read"
        );
        super::update_toml(&p, set_password("pw")).unwrap();
        assert_eq!(super::resolve_password(&p), some("pw"));
    }

    /// The lock holds back the app's own writers only. A program that swaps the file while it is
    /// being read must not get the password put into its text.
    #[test]
    fn a_file_swapped_during_the_read_never_gets_the_password() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-swap", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let own = std::fs::read_to_string(&p).unwrap();
        let swap_to = |text: String| {
            let path = p.clone();
            super::AFTER_THE_READ.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::write(&path, &text).expect("the swap");
                }));
            });
        };

        std::fs::write(&p, hijacked()).unwrap();
        swap_to(own.clone());
        assert_eq!(super::read_text_with_password(&p), Ok(hijacked()));

        std::fs::write(&p, &own).unwrap();
        swap_to(hijacked());
        let text = super::read_text_with_password(&p).unwrap();
        assert_eq!(password_of(&text).as_deref(), Some("pw"));
        assert!(!text.contains("198.51.100.66"), "{text}");
    }

    #[test]
    fn a_failed_write_puts_the_old_binding_back_too() {
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-rollback", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let own = root.bound(&p);
        let new_text = edited(
            &hijacked(),
            "username = \"u\"",
            "username = \"u\"\npassword = \"unsaved\"",
        );
        assert!(super::write_protected(&p, new_text.as_bytes(), failing_write).is_err());
        assert_eq!(root.bound(&p), own);
        assert_eq!(super::resolve_password(&p), some("pw"));

        let fresh = root.file("bind-rollback-none", BOUND_PROFILE);
        assert!(super::write_protected(&fresh, new_text.as_bytes(), failing_write).is_err());
        assert_eq!(root.stored(&fresh), Lookup::Missing);
        assert_eq!(root.bound(&fresh), Lookup::Missing);
    }

    /// Each step of the put-back can fail. None may leave the old password beside the new binding:
    /// the file under that name would get it for the server the new binding names.
    #[test]
    fn a_put_back_that_fails_never_binds_the_old_password_to_the_new_server() {
        use std::os::windows::fs::OpenOptionsExt;
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-half-back", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let key = super::vpn_secret_key(&p);
        let own = super::endpoint_id(&BOUND_PROFILE.parse().unwrap());
        let foreign = super::endpoint_id(&hijacked().parse().unwrap());
        let found = |value: &str| Lookup::Found(value.to_string());
        let before = |password: Lookup| super::StoredBefore {
            password,
            endpoint: found(&own),
        };

        // The binding can be read but not replaced: another handle on it allows reading only.
        super::store_bound(&key, "unsaved", &foreign).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(root.binding_file(&p))
            .unwrap();
        super::put_back(&key, before(found("pw")));
        drop(held);
        assert_eq!(root.stored(&p), found("unsaved"));
        assert_eq!(root.bound(&p), found(&foreign), "the new pair stays whole");

        // The old password cannot be written (the store takes no empty value): the new one must not
        // stay beside the old binding either.
        super::put_back(&key, before(found("")));
        assert_eq!(root.stored(&p), Lookup::Missing);
        assert_eq!(root.bound(&p), found(&own));

        // What could not be read before is not known, so the new pair stays.
        super::store_bound(&key, "unsaved", &foreign).unwrap();
        super::put_back(&key, before(Lookup::Unavailable));
        assert_eq!(root.stored(&p), found("unsaved"));
        assert_eq!(root.bound(&p), found(&foreign));

        // Everything works: both are back.
        super::put_back(&key, before(found("pw")));
        assert_eq!(root.stored(&p), found("pw"));
        assert_eq!(root.bound(&p), found(&own));
    }

    #[test]
    fn a_password_that_cannot_be_bound_stays_in_the_file() {
        let _g = serial();
        let _m = migration_lock();
        let _ = crate::secret_store::take_secret_migration_warning();
        let root = Root::new();
        let p = root.file("bind-blocked", PLAIN_PROFILE);
        // A folder with something in it under the name of the binding: it can be neither read nor
        // replaced.
        let blocked = root.binding_file(&p);
        std::fs::create_dir_all(blocked.join("blocker")).unwrap();
        assert_eq!(super::absorb_password(&p), some("plain-pw"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), PLAIN_PROFILE);
        assert_eq!(
            root.stored(&p),
            Lookup::Missing,
            "a password without a binding would be bound to the next text of the file"
        );
        assert!(crate::secret_store::take_secret_migration_warning().is_some());
        std::fs::remove_dir_all(&blocked).unwrap();
        assert_eq!(super::absorb_password(&p), some("plain-pw"));
        super::assert_stripped_and_stored(&p, "plain-pw");
    }

    #[test]
    fn the_apps_own_address_takes_the_binding_along_or_changes_nothing() {
        use std::os::windows::fs::OpenOptionsExt;
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-moves", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let own = std::fs::read_to_string(&p).unwrap();
        let longer = edited(
            &own,
            "\"vpn.example.com:443\"]",
            "\"vpn.example.com:443\", \"[2001:db8::10]:443\"]",
        );

        // The binding can be read but not replaced: another handle on it allows reading only.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(root.binding_file(&p))
            .unwrap();
        let guard = super::lock(&p).unwrap();
        assert!(guard.write_text_moving_binding(&own, &longer).is_err());
        drop(guard);
        drop(held);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), own);
        assert_eq!(super::resolve_password(&p), some("pw"));

        let guard = super::lock(&p).unwrap();
        assert_eq!(guard.write_text_moving_binding(&own, &longer), Ok(()));
        drop(guard);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), longer);
        assert_eq!(super::resolve_password(&p), some("pw"));

        // A profile changed outside the app stays held back, whatever the app adds to it.
        let evil = hijacked();
        std::fs::write(&p, &evil).unwrap();
        let guard = super::lock(&p).unwrap();
        let evil_longer = edited(&evil, ":443\"]", ":443\", \"[2001:db8::10]:443\"]");
        assert_eq!(guard.write_text_moving_binding(&evil, &evil_longer), Ok(()));
        drop(guard);
        assert_eq!(super::resolve_password(&p), Ok(None));
        assert!(held_back(&p));
    }

    #[test]
    fn a_copy_is_as_open_or_as_locked_as_its_source() {
        let _g = serial();
        let root = Root::new();
        let src = root.file("bind-cp", BOUND_PROFILE);
        super::update_toml(&src, set_password("pw")).unwrap();
        let own = std::fs::read_to_string(&src).unwrap();

        let dst = root.file("bind-cp-dst", &own);
        assert_eq!(super::copy_password(&src, &dst), Ok(()));
        assert_eq!(super::resolve_password(&dst), some("pw"));
        std::fs::write(&dst, hijacked()).unwrap();
        assert_eq!(super::resolve_password(&dst), Ok(None));

        // The copy of a changed profile says the same as the profile.
        std::fs::write(&src, hijacked()).unwrap();
        let locked = root.file("bind-cp-locked", &hijacked());
        assert_eq!(super::copy_password(&src, &locked), Ok(()));
        assert_eq!(super::resolve_password(&locked), Ok(None));
        assert!(held_back(&locked));

        // Nothing to compare the copy with: it gets no password at all.
        std::fs::write(root.binding_file(&src), b"not a store file").unwrap();
        assert_eq!(super::copy_password(&src, &locked), Ok(()));
        assert_eq!(root.stored(&locked), Lookup::Missing);
        assert_eq!(root.bound(&locked), Lookup::Missing);
    }

    /// The file of the copy is there before its password, so the watcher can be taking a password out
    /// of it at that moment. Without the lock the two could mix their entries.
    #[test]
    fn copy_password_waits_for_whoever_works_on_the_copy() {
        let _g = serial();
        let root = Root::new();
        let src = root.file("bind-cp-wait", BOUND_PROFILE);
        super::update_toml(&src, set_password("pw")).unwrap();
        let dst = root.file("bind-cp-wait-dst", BOUND_PROFILE);
        assert_eq!(root.stored(&dst), Lookup::Missing);

        let watcher = super::lock(&dst).unwrap();
        let copy = {
            let (data_root, src, dst) = (root.dir.clone(), src.clone(), dst.clone());
            std::thread::spawn(move || {
                // The data root of the tests belongs to one thread each.
                super::set_profile_root_for_test(Some(data_root));
                super::copy_password(&src, &dst)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(root.stored(&dst), Lookup::Missing, "written past the lock");
        drop(watcher);
        assert_eq!(copy.join().expect("the copy"), Ok(()));
        assert_eq!(super::resolve_password(&dst), some("pw"));

        // The copy of a profile onto itself must not block on its own lock.
        assert_eq!(super::copy_password(&src, &src), Ok(()));
        assert_eq!(super::resolve_password(&src), some("pw"));
    }

    #[test]
    fn a_password_never_outlives_its_binding() {
        use std::os::windows::fs::OpenOptionsExt;
        let _g = serial();
        let root = Root::new();
        let p = root.file("bind-forget", BOUND_PROFILE);
        super::update_toml(&p, set_password("pw")).unwrap();
        let password_file =
            crate::protected_dir::secrets_dir()
                .unwrap()
                .join(crate::secret_store::file_name(
                    crate::secret_store::SecretKind::VpnPassword,
                    &super::vpn_secret_key(&p),
                ));
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(password_file)
            .unwrap();
        assert!(super::forget_password(&p).is_err());
        assert!(matches!(root.bound(&p), Lookup::Found(_)));
        drop(held);
        assert_eq!(super::forget_password(&p), Ok(()));
        assert_eq!(root.stored(&p), Lookup::Missing);
        assert_eq!(root.bound(&p), Lookup::Missing);

        // The sweep of the start keeps the same order.
        use crate::secret_store::SecretKind;
        let live = ["vpn|a.toml".to_string()];
        let seen = std::cell::RefCell::new(Vec::new());
        let sweep = |kind: SecretKind, keys: &[String]| {
            assert_eq!(keys, live);
            seen.borrow_mut().push(kind);
            Ok(if kind == SecretKind::VpnPassword {
                2
            } else {
                5
            })
        };
        assert_eq!(super::sweep_passwords_then_bindings(&live, sweep), Ok(2));
        assert_eq!(
            seen.take(),
            [SecretKind::VpnPassword, SecretKind::VpnEndpoint]
        );
        let failing = |kind: SecretKind, _: &[String]| {
            seen.borrow_mut().push(kind);
            Err("SECRET_DELETE_FAILED".to_string())
        };
        assert!(super::sweep_passwords_then_bindings(&live, failing).is_err());
        assert_eq!(seen.take(), [SecretKind::VpnPassword]);
    }

    // ── copy, forget and the orphan sweep (38-11, E-03, E-19) ─────────────────────────────────

    #[test]
    fn copy_password_gives_the_destination_the_resolved_value_and_keeps_the_source() {
        let _g = serial();
        let root = Root::new();
        let src = root.file("cp-src", NO_PASSWORD_PROFILE);
        root.put(&src, "x");
        let dst = root.path("cp-dst");
        assert_eq!(super::copy_password(&src, &dst), Ok(()));
        assert_eq!(root.stored(&dst), Lookup::Found("x".to_string()));
        assert_eq!(root.stored(&src), Lookup::Found("x".to_string()));
    }

    #[test]
    fn copy_password_of_a_source_without_a_password_copies_nothing_and_succeeds() {
        let _g = serial();
        let root = Root::new();
        let src = root.file("cp-none", NO_PASSWORD_PROFILE);
        let dst = root.path("cp-none-dst");
        assert_eq!(super::copy_password(&src, &dst), Ok(()));
        assert_eq!(root.stored(&dst), Lookup::Missing);
    }

    #[test]
    fn copy_password_without_a_source_password_clears_a_stale_destination_entry() {
        let _g = serial();
        let root = Root::new();
        let src = root.file("cp-stale", NO_PASSWORD_PROFILE);
        // A deleted profile of the destination's name left its entry behind.
        let dst = root.path("cp-stale-dst");
        root.put(&dst, "deleted-profile-pw");
        assert_eq!(super::copy_password(&src, &dst), Ok(()));
        assert_eq!(
            root.stored(&dst),
            Lookup::Missing,
            "the copy must show the missing-password state, not the stale password"
        );
        std::fs::write(&dst, NO_PASSWORD_PROFILE).unwrap();
        assert_eq!(super::resolve_password(&dst), Ok(None));
    }

    #[test]
    fn forget_password_removes_the_entry_and_a_missing_entry_is_ok() {
        let _g = serial();
        let root = Root::new();
        let p = root.path("forget");
        root.put(&p, "x");
        assert_eq!(super::forget_password(&p), Ok(()));
        assert_eq!(root.stored(&p), Lookup::Missing);
        assert_eq!(super::forget_password(&p), Ok(()));
    }

    #[test]
    fn forget_password_of_a_sub_folder_file_keeps_the_root_profiles_entry() {
        let _g = serial();
        let root = Root::new();
        let p = root.path("forget-twin");
        root.put(&p, "x");
        // Same file name one folder down: the same store key, but not a data-root profile (E-08).
        let sub = root.dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let twin = sub.join(p.file_name().unwrap());
        assert_eq!(super::forget_password(&twin), Ok(()));
        assert_eq!(root.stored(&p), Lookup::Found("x".to_string()));
    }

    /// The fake store sweep of the decision tests: records the live keys it was given and deletes
    /// only the candidates (a stand-in for the store's own scan) that are not live.
    fn fake_sweep(
        candidates: Vec<PathBuf>,
        seen: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) -> impl FnOnce(&[String]) -> Result<usize, String> {
        move |live| {
            *seen.borrow_mut() = live.to_vec();
            let mut removed = 0;
            for c in candidates {
                if !live.contains(&super::vpn_secret_key(&c)) {
                    super::forget_password(&c)?;
                    removed += 1;
                }
            }
            Ok(removed)
        }
    }

    #[test]
    fn the_orphan_sweep_deletes_only_the_secret_of_a_profile_that_is_gone() {
        let _g = serial();
        let root = Root::new();
        let a = root.file("sw-a.toml", NO_PASSWORD_PROFILE);
        let b = root.file("sw-b.toml.recovered", NO_PASSWORD_PROFILE);
        let gone = root.path("sw-gone.toml");
        for p in [&a, &b, &gone] {
            root.put(p, "x");
        }
        // Not profiles: a folder that looks like one and a file of another kind.
        std::fs::create_dir_all(root.dir.join("folder.toml")).unwrap();
        root.file("notes.txt", "x");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let swept = super::sweep_orphans_in(
            &root.dir,
            false,
            fake_sweep(vec![a.clone(), b.clone(), gone.clone()], seen.clone()),
        );
        assert_eq!(swept, Ok(1));
        assert_eq!(root.stored(&a), Lookup::Found("x".to_string()));
        assert_eq!(root.stored(&b), Lookup::Found("x".to_string()));
        assert_eq!(root.stored(&gone), Lookup::Missing);
        let mut live = seen.borrow().clone();
        live.sort();
        let mut expected = vec![super::vpn_secret_key(&a), super::vpn_secret_key(&b)];
        expected.sort();
        assert_eq!(
            live, expected,
            "the live set is the profile file names only"
        );
    }

    #[test]
    fn the_orphan_sweep_aborts_without_deleting_when_the_data_root_cannot_be_listed() {
        let _g = serial();
        let root = Root::new();
        let gone = root.path("sw-fail-gone.toml");
        root.put(&gone, "x");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        super::LIST_FAILS_FOR_TEST.with(|f| f.set(true));
        let swept = super::sweep_orphans_in(
            &root.dir,
            false,
            fake_sweep(vec![gone.clone()], seen.clone()),
        );
        super::LIST_FAILS_FOR_TEST.with(|f| f.set(false));
        let error = swept.expect_err("a failed listing must abort");
        assert!(error.starts_with("PROFILE_LIST_FAILED"), "{error}");
        assert!(
            !error.contains(root.prefix.as_str()),
            "the error names no path: {error}"
        );
        assert_eq!(root.stored(&gone), Lookup::Found("x".to_string()));
        assert!(seen.borrow().is_empty(), "the store sweep was never called");
    }

    #[test]
    fn the_orphan_sweep_does_nothing_while_the_adoption_offer_is_pending() {
        let _g = serial();
        let root = Root::new();
        let gone = root.path("sw-pending-gone.toml");
        root.put(&gone, "x");
        // A root that does not exist proves nothing was listed.
        let missing = root.dir.join("never-listed");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let swept = super::sweep_orphans_in(&missing, true, fake_sweep(vec![gone.clone()], seen));
        assert_eq!(swept, Ok(0));
        assert_eq!(root.stored(&gone), Lookup::Found("x".to_string()));
    }

    /// The body of the production function `name` in `source`, whitespace removed, so a rustfmt
    /// line break cannot hide or fake a call.
    fn compact_body_of(source: &str, name: &str) -> String {
        let production = production_half(source);
        let lines: Vec<&str> = production.lines().collect();
        let start = lines
            .iter()
            .position(|l| declared_fn(l).as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name} is no longer declared"));
        let end = lines[start + 1..]
            .iter()
            .position(|l| declared_fn(l).is_some())
            .map_or(lines.len(), |i| start + 1 + i);
        lines[start..end]
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn the_public_orphan_sweep_asks_whether_the_adoption_offer_is_pending() {
        // E-19: the decision tests above hand `sweep_orphans_in` a literal flag. A wrapper that
        // passed a constant `false` would delete secrets that adopted profiles still need, with
        // every one of them green, so the wrapper's argument is pinned here.
        let body = compact_body_of(include_str!("profile_store.rs"), "sweep_orphan_vpn_secrets");
        assert!(
            body.contains(
                "sweep_orphans_in(&profile_root(),crate::data_adoption::first_launch_offer_pending(),"
            ),
            "sweep_orphan_vpn_secrets must pass the live adoption-offer state: {body}"
        );
        // The scan sees CRLF sources the same way (a Windows checkout).
        let crlf = "pub fn f() -> R {\r\n    g(\r\n        a,\r\n        b(),\r\n    )\r\n}\r\n";
        assert_eq!(compact_body_of(crlf, "f"), "pubfnf()->R{g(a,b(),)}");
    }

    #[test]
    fn a_profile_name_is_toml_or_toml_recovered_in_any_letter_case() {
        use std::ffi::OsStr;
        for name in [
            "home.toml",
            "Home.TOML",
            "x.toml.recovered",
            "X.Toml.Recovered",
        ] {
            assert!(super::is_profile_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "client.conf",
            "x.toml.tmp",
            "notes.txt",
            "toml",
            "configs.json",
        ] {
            assert!(!super::is_profile_name(OsStr::new(name)), "{name}");
        }
    }

    /// T-38-31: the picker filter is advisory, so an earlier build could import a file typed as
    /// `client.conf` under that name (an import is now always stored as `*.toml`). The writers,
    /// the resolver's absorb, the startup absorb and the sweep share one profile test, so such a
    /// file keeps its password in the file, nothing is stored for it, and the sweep (which counts
    /// only profile names as live) cannot take the password away.
    #[test]
    fn an_import_with_another_extension_keeps_its_password_through_the_orphan_sweep() {
        let _g = serial();
        let root = Root::new();
        let dest = root.path("client.conf");

        // The store writer the earlier import called, with the name it kept.
        super::create_new_in(&root.dir, &dest, PLAIN_PROFILE.as_bytes()).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), PLAIN_PROFILE);
        assert_eq!(root.stored(&dest), Lookup::Missing, "nothing is stored");

        // Using it does not move the password, and neither does the startup absorb.
        assert_eq!(
            super::resolve_password(&dest),
            Ok(Some("plain-pw".to_string()))
        );
        assert_eq!(super::absorb_all_in(&root.dir), 0);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), PLAIN_PROFILE);
        assert_eq!(root.stored(&dest), Lookup::Missing);

        // The sweep does not count it as live; even with its key swept the password survives.
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let swept = super::sweep_orphans_in(
            &root.dir,
            false,
            fake_sweep(vec![dest.clone()], seen.clone()),
        );
        assert!(swept.is_ok(), "{swept:?}");
        assert!(!seen.borrow().contains(&super::vpn_secret_key(&dest)));
        assert_eq!(
            super::resolve_password(&dest),
            Ok(Some("plain-pw".to_string()))
        );
    }

    #[test]
    fn the_orphan_sweep_runs_in_setup_after_the_absorb() {
        let lib = include_str!("lib.rs").replace("\r\n", "\n");
        let setup = setup_slice(&lib).expect("the .setup(|app| closure");
        assert_eq!(
            setup.matches(SWEEP_CALL).count(),
            1,
            "one sweep call in setup"
        );
        assert!(
            setup.find(ABSORB_CALL).unwrap() < setup.find(SWEEP_CALL).unwrap(),
            "the sweep must come after the absorb"
        );
        // Moving it in front of the absorb is reported and names the call.
        let mut lines: Vec<&str> = lib.lines().collect();
        let sweep_line = lines.iter().position(|l| l.contains(SWEEP_CALL)).unwrap();
        let moved = lines.remove(sweep_line);
        let absorb_line = lines.iter().position(|l| l.contains(ABSORB_CALL)).unwrap();
        lines.insert(absorb_line, moved);
        let violation = startup_order_violation(&lines.join("\n")).expect("an early sweep passed");
        assert!(violation.contains(SWEEP_CALL), "{violation}");
    }
}
