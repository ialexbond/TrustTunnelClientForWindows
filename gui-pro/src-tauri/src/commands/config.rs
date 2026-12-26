use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::routing_rules::RoutingRules;
use crate::ssh::user_data_dir;

// WR-03: path-traversal validation now lives in one shared place (commands::paths) instead of
// three byte-similar copies. Re-export under the local name so the rest of this module reads
// unchanged.
// FLOW-01: `copy_file`'s SOURCE has its own validator with its own (wider by exactly one
// root, narrower than the destination's) allow-list — see `paths::validate_copy_source`.
// `validate_app_path` still guards the data-dir-only commands below it.
use crate::commands::paths::{validate_app_path, validate_copy_source, validate_temp_staged_path};
// T-44: the startup sweep learns the staged-config filename SHAPE by asking the one function that
// produces those names, instead of restating the pattern here where it could drift.
use crate::ssh::deploy::client_config_filename;

// ─── Config file watcher state ───────────────────────────────
//
// PP-6: the active-config watcher no longer owns a `notify` thread — the app-wide
// `manifest::start_configs_watcher` drives `config-file-changed`. The active path is registered in
// `manifest::ACTIVE_CONFIG_PATH` via watch_config_file/unwatch_config_file, so no per-file watcher
// state lives here anymore.

// ─── Typed config for validation and defaults ──────────────────

/// Known top-level fields in trusttunnel_client.toml.
/// Unknown keys are preserved via `extra` (C++ binary may use fields the GUI doesn't know).
#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct ClientConfig {
    pub loglevel: String,
    pub vpn_mode: String,
    pub killswitch_enabled: bool,
    pub killswitch_allow_ports: Vec<u16>,
    pub post_quantum_group_enabled: bool,
    #[serde(flatten)]
    pub extra: HashMap<String, toml::Value>,
}

/// What a profile WITHOUT the key means. This struct only reads profiles, so its defaults are what
/// the window shows for an absent key; a profile the app creates states every key itself
/// (`ssh::build_client_config`, Kill Switch on).
impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            loglevel: "info".to_string(),
            vpn_mode: "general".to_string(),
            // OFF, as the core reads it (`trusttunnel/src/config.cpp`): an imported profile without
            // the key runs without Kill Switch, and the window must not show a protection that is
            // not there.
            killswitch_enabled: false,
            killswitch_allow_ports: vec![67, 68],
            post_quantum_group_enabled: true,
            extra: HashMap::new(),
        }
    }
}

impl ClientConfig {
    /// Validate and apply defaults to a parsed config.
    pub fn validate(content: &str) -> Result<Self, String> {
        toml::from_str::<ClientConfig>(content).map_err(|e| format!("Invalid config: {e}"))
    }

    /// Ensure DHCP ports are present in killswitch_allow_ports.
    pub fn ensure_dhcp_ports(&mut self) {
        if !self.killswitch_allow_ports.contains(&67) {
            self.killswitch_allow_ports.push(67);
        }
        if !self.killswitch_allow_ports.contains(&68) {
            self.killswitch_allow_ports.push(68);
        }
    }
}

/// CR-01: allow-list the roots a frontend-supplied SAVE destination may land in.
///
/// A registered Tauri command is callable from ANY frontend JS — the `save()` picker is a
/// UI convention, not an enforced trust boundary (the SAME rationale the read twin
/// `read_config_file_for_import`/WR-04 already documents). Without this guard
/// `write_string_to_path` is an arbitrary-content, arbitrary-location file-write primitive
/// over IPC, e.g. dropping a `.bat` into the user's Startup folder — with the app's
/// privileges (the app runs elevated for VPN-core control, raising impact).
///
/// We constrain the destination to the user-reachable roots a legitimate Save-As actually
/// targets — the portable data dir, the user profile subtree (Desktop/Downloads/Documents
/// all live under `%USERPROFILE%`), and the OS temp dir (used by the unit tests + some
/// pickers) — and additionally reject NTFS reparse points / junctions in the resolved path
/// so a symlinked decoy under an allowed root cannot redirect the write into a system dir.
/// This intentionally does NOT replace the picker; it shrinks the blast radius of the
/// registered command (defense-in-depth, mirroring the read side).
pub(crate) fn validate_save_destination(destination: &str) -> Result<std::path::PathBuf, String> {
    let dest = std::path::Path::new(destination);

    // Resolve the destination to an absolute, symlink-free canonical path. The file does not
    // exist yet (Save-As creates it), so canonicalize the PARENT and re-append the file name.
    // Canonicalizing the parent also resolves any reparse point IN the parent chain, so a
    // junction planted mid-path is followed to its real target before the allow-list check —
    // the prefix test then sees the true location, not the lexical decoy.
    let parent = dest
        .parent()
        .ok_or_else(|| "Invalid destination path".to_string())?;
    let canonical_parent =
        std::fs::canonicalize(parent).map_err(|e| format!("Invalid destination path: {e}"))?;
    let file_name = dest
        .file_name()
        .ok_or_else(|| "Invalid destination path".to_string())?;
    let canonical = canonical_parent.join(file_name);

    // Reject when the resolved parent IS a reparse point (junction/symlink). `canonicalize`
    // already followed it, but rejecting outright avoids relying on prefix math against a
    // target that may legitimately sit outside every allowed root.
    //
    // IN-04: the `if let Ok(...)` skips the check on a metadata error (permission denied, path
    // too long) instead of rejecting, and that is deliberate — confinement here is decided by
    // the canonicalize above (which already failed the call if the parent would not resolve)
    // plus the canonical prefix test below, both of which run regardless. A metadata failure
    // can only cost the clearer error message, never the boundary. Mirrors the same decision
    // in `paths.rs::validate_copy_source`, where the reasoning is written out in full.
    if let Ok(meta) = std::fs::symlink_metadata(parent) {
        if meta.file_type().is_symlink() {
            return Err("Access denied: destination resolves through a reparse point".into());
        }
    }

    // Build the allow-list of roots. Each is canonicalized so the prefix comparison is
    // symlink-free on both sides.
    let mut allowed_roots: Vec<std::path::PathBuf> = Vec::new();
    let mut push_root = |p: std::path::PathBuf| {
        if let Ok(c) = std::fs::canonicalize(&p) {
            allowed_roots.push(c);
        } else {
            allowed_roots.push(p);
        }
    };
    push_root(user_data_dir());
    // %USERPROFILE% covers Desktop / Downloads / Documents — every Save-As the UI offers.
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            push_root(std::path::PathBuf::from(profile));
        }
    }
    // OS temp dir — used by the picker on some systems and by the unit tests.
    push_root(std::env::temp_dir());

    if allowed_roots.iter().any(|root| canonical.starts_with(root)) {
        Ok(canonical)
    } else {
        Err("Access denied: destination is outside the allowed save locations".into())
    }
}

/// Open the final destination without following a file link or truncating its target.
/// Parent-directory replacement races require a separate handle-relative design.
pub(crate) fn open_export_destination(path: &std::path::Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    // Reject a pre-existing leaf link, including a dangling one. The Windows handle
    // check below also covers a link substituted after this metadata check.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("Access denied: destination is a file link".into());
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("Invalid destination path: {e}"));
        }
        _ => {}
    }
    let file = options
        .open(path)
        .map_err(|e| format!("WRITE_FAILED|{e}"))?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(format!("WRITE_FAILED|{}", std::io::Error::last_os_error()));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || info.nNumberOfLinks > 1 {
            return Err("Access denied: destination is a file link".into());
        }
    }
    if !file
        .metadata()
        .map_err(|e| format!("WRITE_FAILED|{e}"))?
        .is_file()
    {
        return Err("Invalid destination path: expected a regular file".into());
    }
    Ok(file)
}

/// Write a string to a user-chosen destination path (for "Download logs" functionality).
///
/// The destination originates from the native `save()` dialog — but a registered Tauri
/// command is callable from ANY frontend JS, so the destination is allow-list-validated
/// server-side via `validate_save_destination` (CR-01) rather than trusted blindly.
///
/// D-29: this command receives raw log content — caller must NOT include passwords
/// in the `content` string. Verified by LogsViewerModal.test.tsx spy assertions.
#[tauri::command]
pub async fn write_string_to_path(content: String, destination: String) -> Result<(), String> {
    // CR-01: constrain the destination to allow-listed roots + reject reparse points.
    use tokio::io::AsyncWriteExt;
    let canonical = validate_save_destination(&destination)?;
    let mut file = tokio::fs::File::from_std(open_export_destination(&canonical)?);
    file.set_len(0)
        .await
        .map_err(|e| format!("WRITE_FAILED|{e}"))?;
    file.write_all(content.as_bytes())
        .await
        .map_err(|e| format!("WRITE_FAILED|{e}"))?;
    file.flush().await.map_err(|e| format!("WRITE_FAILED|{e}"))
}

/// Copy a file to a user-chosen destination (for "Save As" functionality).
///
/// The source MUST resolve inside one of exactly THREE roots — the app data directory, the
/// protected staging folder (E-08) and the OS temp dir (`paths::validate_copy_source`,
/// FLOW-01/D-02). A staging root is not a loosening for convenience: `ssh/server/server_config.rs`
/// deliberately stages the Users-tab download outside the data dir (Phase-19 UAT fix; in the
/// protected staging folder since 38-11) so the folder-as-truth adoption scan never turns a
/// downloaded config into a phantom «Подключения» card. The temp root is accepted only for
/// exports staged by earlier builds.
/// Before Phase 25 the source check was `validate_app_path` (data dir only), so the app
/// rejected the very file it had just written and «Скачать конфиг» saved nothing.
///
/// `%USERPROFILE%` is deliberately absent from that source list even though the
/// DESTINATION validator carries it — see `validate_copy_source` for why the two
/// allow-lists must stay asymmetric.
///
/// The destination is NOT validated against the app data dir, because the
/// frontend only reaches this command via `tauri-plugin-dialog::save()` which
/// is the OS file picker — the user explicitly chose the path. Validating the
/// destination here would break every Save-As flow (Desktop, Downloads, etc.).
///
/// CR-02 — that is the ONLY justification, and it must not be propped up with a second one
/// that is false. This comment used to add "unlike `write_string_to_path` the CONTENT is not
/// attacker-chosen: it can only ever be a file that already sits inside the two allowed source
/// roots". It can not. `write_string_to_path` is registered right beside this command
/// (`lib.rs:715-716`) and its own allow-list (`validate_save_destination`, above) contains
/// BOTH roots this command accepts as sources — the app data dir and `std::env::temp_dir()`.
/// So two invokes chain into an arbitrary-content write to any path the app can reach:
/// `write_string_to_path(<any bytes>, "%TEMP%\\x")` then `copy_file("%TEMP%\\x", <anywhere>)`.
///
/// The honest disposition: this capability pre-dates Phase 25 — the same chain already worked
/// through `user_data_dir()` alone before the temp root was added as a source — and it is
/// not a meaningful escalation, because reaching it at all requires executing script in the
/// webview, at which point the attacker already holds `invoke` over the whole command surface
/// (a strictly larger primitive than this two-step write). It is therefore an ACCEPTED
/// residual, recorded as such in `memory/security-posture.md`. What it is not is evidence that
/// the destination needs no guard — do not cite it that way when revisiting this decision.
#[tauri::command]
pub fn copy_file(source: String, destination: String) -> Result<(), String> {
    // Copy from the CANONICAL buffer the guard decided against, never from the raw
    // `source` string — otherwise validate and copy could resolve the same string to two
    // different targets (the F16/TOCTOU fix already applied to `validate_app_path_canonical`).
    let canonical_source = validate_copy_source(&source)?;
    let target = std::path::Path::new(&destination);
    let canonical_parent =
        std::fs::canonicalize(target.parent().ok_or("Invalid destination path")?)
            .map_err(|e| format!("COPY_FAILED|{e}"))?;
    let canonical_target =
        canonical_parent.join(target.file_name().ok_or("Invalid destination path")?);
    if super::paths::canonical_file(&canonical_target)
        .ok()
        .as_ref()
        == Some(&canonical_source)
    {
        return Err("COPY_FAILED|Source and destination are the same file".into());
    }
    // E-14: a profile that sits directly in the data root is the live connection, whose password
    // may live only in the protected store; the copy gets it written in, so a Save-As of a live
    // profile connects. E-08: any other allowed source (a staged export in a staging root) already
    // carries its password and is copied byte for byte. Resolved before the destination is
    // opened, so a failure leaves the destination alone.
    let materialised = if is_profile_in_data_root(&canonical_source) {
        match crate::profile_store::read_text_with_password(&canonical_source) {
            Ok(text) => Some(without_own_rule_files(&text).into_bytes()),
            // A hand-damaged profile has no password to add: keep the old byte copy.
            Err(e) if e == crate::profile_store::PARSE_FAILED => None,
            Err(e) => return Err(format!("COPY_FAILED|{e}")),
        }
    } else {
        None
    };
    // The byte copy opens its source before the destination, as it always did.
    let mut plain_source = match &materialised {
        Some(_) => None,
        None => {
            Some(std::fs::File::open(&canonical_source).map_err(|e| format!("COPY_FAILED|{e}"))?)
        }
    };
    let mut destination = open_export_destination(&canonical_target)?;
    destination
        .set_len(0)
        .map_err(|e| format!("COPY_FAILED|{e}"))?;
    if let Some(bytes) = &materialised {
        use std::io::Write;
        destination
            .write_all(bytes)
            .map_err(|e| format!("COPY_FAILED|{e}"))?;
    }
    if let Some(file) = plain_source.as_mut() {
        std::io::copy(file, &mut destination).map_err(|e| format!("COPY_FAILED|{e}"))?;
    }
    Ok(())
}

/// A profile that also works away from this app. The routing rules lie in files of the app, which
/// the profile names by their full path: the path holds the account name, and a core that cannot
/// read a file it was told to read does not start. Without its list the «only these sites» mode
/// would send nothing through the VPN, so such a copy gets the ordinary mode. A text that does not
/// parse comes back as it is.
fn without_own_rule_files(text: &str) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return text.to_string();
    };
    for key in [
        "exclusions_file",
        "blocked_file",
        "process_direct_file",
        "process_proxy_file",
        "process_block_file",
        "routing_policy_version",
    ] {
        doc.remove(key);
    }
    let selective = doc.get("vpn_mode").and_then(|v| v.as_str()) == Some("selective");
    let own_list = doc
        .get("exclusions")
        .and_then(|v| v.as_array())
        .is_some_and(|list| !list.is_empty());
    if selective && !own_list {
        doc["vpn_mode"] = toml_edit::value("general");
    }
    doc.to_string()
}

/// True for a `.toml` file that sits directly in the app data root (a live connection profile).
/// `canonical` is the canonical path `validate_copy_source` returned.
fn is_profile_in_data_root(canonical: &std::path::Path) -> bool {
    let is_toml = canonical
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
    let in_root = match (
        canonical.parent(),
        std::fs::canonicalize(crate::ssh::user_data_dir()),
    ) {
        (Some(parent), Ok(root)) => parent == root,
        _ => false,
    };
    is_toml && in_root
}

/// CR-01: remove the config the Users-tab download staged (E-08: in the protected staging folder;
/// builds before 38-11 staged it in the OS temp dir, which this command still accepts).
///
/// **What this closes.** `fetch_server_config(stageToTemp: true)` writes the re-exported client
/// config into a staging folder (a deliberate Phase-19 fix — see `copy_file` above; the OS temp
/// dir until 38-11, the admin-only protected staging folder since, E-08), and
/// that file carries the endpoint PASSWORD, as `ssh/server/server_config.rs` states at the write
/// itself. Nothing deleted it. Windows does not clear `%TEMP%` on reboot, so every «Скачать
/// конфиг» permanently deposited a plaintext VPN credential under a predictable name
/// (`[<CC>_]TrustTunnel_<login>.toml`) in a directory every process running as that user can
/// read. The frontend now calls this down all three exits of the download — copy succeeded,
/// Save-As cancelled, copy failed — from a `finally`.
///
/// **Why a separate command instead of making `copy_file` delete its source.** `copy_file` has a
/// second caller: the wizard's Save-As (`components/wizard/useWizardState.ts`), whose source is
/// the app's LIVE config in the data dir. A self-deleting copy would destroy it. Keeping the
/// deletion in its own explicitly named command also lets it carry a strictly narrower
/// allow-list than the copy source — `validate_temp_staged_path` accepts the temp root ONLY and
/// refuses the app data dir ahead of everything else, so this command cannot be aimed at the
/// app's own files no matter what path the webview passes.
///
/// Same F16/TOCTOU shape as `copy_file`: the delete runs against the CANONICAL buffer the guard
/// decided on, never against the raw string, so validate and delete cannot resolve to two
/// different targets.
///
/// Errors are returned for the activity log, not for a snackbar — the caller treats a failed
/// cleanup as best-effort, because a leftover temp file must never turn a successful save into a
/// red error for the user. Hence no i18n entries for these codes.
#[tauri::command]
pub fn delete_staged_temp_file(path: String) -> Result<(), String> {
    let canonical = validate_temp_staged_path(&path)?;
    std::fs::remove_file(&canonical).map_err(|e| format!("TEMP_CLEANUP_FAILED|{e}"))
}

// ─── Startup sweep for configs staged by PRE-CR-01 builds (T-44) ──────────────────────
//
// `delete_staged_temp_file` above only helps from the moment it shipped. Every «Скачать конфиг»
// performed by an EARLIER build left its staged export in `std::env::temp_dir()` — and that file
// carries the endpoint password in plaintext (`ssh/server/server_config.rs`, PP-1). Those files
// (E-08: new exports stage in the protected staging folder, which this sweep also covers)
// self-heal only if the user downloads a config for the SAME login again (the new write overwrites
// them, and the new code then deletes it); anything under a different login or country prefix sits
// there until the profile is wiped. This sweep is the one-shot that clears the accumulated
// backlog.
//
// It is a DELETION primitive running unattended at startup, with no user watching and nothing to
// confirm it, so it is built to refuse rather than to succeed. Three independent narrowings, each
// of which alone would already stop it from touching a stranger's file:
//   * it enumerates `std::env::temp_dir()` and the protected staging folder and nothing else —
//     it never walks, never recurses;
//   * it only considers names the app's OWN producer emits (`StagedNameShape`, learned from
//     `client_config_filename` rather than guessed);
//   * every candidate still goes through `validate_temp_staged_path` — the same guard the
//     interactive command uses, which refuses the app data dir unconditionally, refuses anything
//     that canonicalizes outside the temp root, refuses reparse points, and refuses non-files.
// On top of that an age gate keeps it off files a concurrently-running instance may have staged
// (see `STAGED_CONFIG_STALE_AFTER`).

/// The filename shape `deploy::client_config_filename` produces, learned by ASKING that function
/// instead of restating its rules here.
///
/// Hardcoding `TrustTunnel_*.toml` would silently drift the day the producer is renamed, and both
/// directions of that drift are bad: too NARROW and the sweep quietly stops cleaning while the
/// credential leak returns unnoticed; too WIDE and an unattended deletion starts eating files that
/// were never ours. Probing the producer keeps the two in step — rename the brand, change the
/// extension, or drop the country prefix, and this follows without an edit here.
struct StagedNameShape {
    /// Everything the producer puts BEFORE the login, e.g. `TrustTunnel_`.
    brand_prefix: String,
    /// Everything it puts AFTER, e.g. `.toml`.
    suffix: String,
    /// The optional leading country segment as the producer renders it for the probe country —
    /// e.g. `ZZ_`. Empty when the producer emits no country prefix at all.
    country_template: String,
    /// What the producer returns for a degenerate (empty) login, e.g. `trusttunnel_client.toml`.
    /// It carries neither brand nor country, so it is matched literally.
    fallback: String,
}

/// Probe login for the shape derivation. It must survive `client_config_filename` VERBATIM — no
/// whitespace (the producer trims), not all-dots (that is its degenerate branch), and long enough
/// that it cannot appear by accident inside the producer's own literals.
const NAME_PROBE_LOGIN: &str = "t44shapeprobe";
/// Probe country. Exactly two ASCII letters is the only shape the producer prefixes at all.
const NAME_PROBE_COUNTRY: &str = "ZZ";

impl StagedNameShape {
    /// Returns `None` when the producer's output no longer decomposes into a recognisable
    /// prefix/login/suffix. That is a FAIL-CLOSED result: the caller then sweeps nothing at all.
    /// For a deletion primitive "I no longer understand the naming, so I do nothing" is the only
    /// safe answer — the alternative (fall back to some remembered pattern) is exactly the silent
    /// drift this whole struct exists to prevent.
    fn learn() -> Option<Self> {
        let plain = client_config_filename(NAME_PROBE_LOGIN, None);
        let (brand_prefix, suffix) = plain.split_once(NAME_PROBE_LOGIN)?;

        // An empty brand prefix or an empty suffix would turn `matches` into "every file in
        // %TEMP%" / "every file with this extension". Refuse to operate rather than widen.
        if brand_prefix.is_empty() || suffix.is_empty() {
            return None;
        }

        // The country form must be the plain form with a pure PREFIX bolted on; if the producer
        // ever starts rewriting the rest of the name for a country, this derivation no longer
        // describes it and we stop.
        let with_country = client_config_filename(NAME_PROBE_LOGIN, Some(NAME_PROBE_COUNTRY));
        let country_template = with_country.strip_suffix(&plain)?.to_string();

        Some(Self {
            brand_prefix: brand_prefix.to_string(),
            suffix: suffix.to_string(),
            country_template,
            fallback: client_config_filename("", None),
        })
    }

    /// Does `file_name` look like something the producer wrote?
    fn matches(&self, file_name: &str) -> bool {
        file_name == self.fallback
            || self.matches_branded(file_name)
            || self
                .strip_country_segment(file_name)
                .is_some_and(|rest| self.matches_branded(rest))
    }

    /// `<brand><non-empty login><suffix>`. The length test is what keeps `TrustTunnel_.toml`
    /// (no login at all — a name the producer cannot emit) out.
    fn matches_branded(&self, name: &str) -> bool {
        name.len() > self.brand_prefix.len() + self.suffix.len()
            && name.starts_with(&self.brand_prefix)
            && name.ends_with(&self.suffix)
    }

    /// Peel off a leading country segment when one is present, generically: positions where the
    /// template holds a letter are the ones the probe country supplied, so they accept any ASCII
    /// letter; every other position (the separator) must match the template literally. Derived the
    /// same way as the rest of the shape, so a change to the separator needs no edit here.
    fn strip_country_segment<'a>(&self, name: &'a str) -> Option<&'a str> {
        if self.country_template.is_empty() {
            return None;
        }
        let head = name.get(..self.country_template.len())?;
        let rest = name.get(self.country_template.len()..)?;
        // ASCII-only guard: without it a multi-byte head would zip short against the template and
        // "match" on a prefix of the comparison.
        if !head.is_ascii() {
            return None;
        }
        let fits = head
            .chars()
            .zip(self.country_template.chars())
            .all(|(c, t)| {
                if t.is_ascii_alphabetic() {
                    c.is_ascii_alphabetic()
                } else {
                    c == t
                }
            });
        fits.then_some(rest)
    }
}

/// How long a staged file must have sat untouched before the sweep will remove it.
///
/// **Why an age gate at all: a SECOND INSTANCE.** Nothing stops the user from having another copy
/// of the app running, and that instance may have staged its export seconds ago and be sitting on
/// an open Save-As dialog right now. Deleting that file would break its copy — the sweep would
/// have caused the very failure it exists to prevent. There is no cross-process lock over `%TEMP%`,
/// and inventing one (lockfile, named mutex) for a best-effort cleanup buys a new class of bug
/// worse than the leak, so AGE is the mechanism: a file young enough to belong to a live download
/// is left alone.
///
/// **Why 24 hours and not minutes.** The Save-As dialog has no timeout — a user can open it and
/// walk away — so any threshold short enough to feel "tidy" is a threshold that can delete a live
/// download. And a generous one costs nothing here, because the files this sweep exists for were
/// written by builds shipped BEFORE the phase-25 fix: they are days or months old by the time this
/// code first runs. The single case a day's grace does not clean on the first start — a download
/// made minutes ago with the previous build, then upgraded immediately — is picked up by the next
/// start after that. Slow and certain is the right trade for an unattended delete.
const STAGED_CONFIG_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// What happened to one candidate. Named outcomes rather than a bool so the log can say WHY a file
/// was left behind, and so the tests can assert the specific refusal instead of "it still exists"
/// (which any bug that skipped the file entirely would also satisfy).
#[derive(Debug, PartialEq, Eq)]
enum StagedSweepOutcome {
    Removed,
    /// Young enough that a concurrently-running instance may still be using it.
    TooYoung,
    /// `validate_temp_staged_path` said no. Carries its `TEMP_CLEANUP_*` code.
    Refused(String),
    /// The guard allowed it but the delete itself failed (locked file, permissions).
    Failed(String),
}

/// Decide and act on ONE candidate. `min_age` is a parameter rather than a constant read so the
/// tests can exercise the guard chain without backdating every fixture.
fn sweep_one_staged_config(
    path: &std::path::Path,
    min_age: std::time::Duration,
) -> StagedSweepOutcome {
    // `symlink_metadata` deliberately does NOT follow a link — the age of a link's target must not
    // decide the fate of the link. Any failure to read the timestamp, and a timestamp in the FUTURE
    // (clock skew, a file copied from another machine, `elapsed()` returning Err), count as "too
    // young": the unknown case must fall on the do-nothing side.
    let old_enough = std::fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .map(|mtime| mtime.elapsed().is_ok_and(|age| age >= min_age))
        .unwrap_or(false);
    if !old_enough {
        return StagedSweepOutcome::TooYoung;
    }

    // The same guard the interactive command runs, for the same reasons — this is the step that
    // makes the name match advisory rather than load-bearing. Deleting the CANONICAL buffer it
    // returns (not `path`) keeps the check-then-use window closed here too.
    match validate_temp_staged_path(&path.to_string_lossy()) {
        Err(code) => StagedSweepOutcome::Refused(code),
        Ok(canonical) => match std::fs::remove_file(&canonical) {
            Ok(()) => StagedSweepOutcome::Removed,
            Err(e) => StagedSweepOutcome::Failed(e.to_string()),
        },
    }
}

/// The folders that can hold a staged export: the OS temp folder (builds before 38-11 and CR-01
/// staged there) and the protected staging folder (E-08, where «Скачать конфиг» stages now).
/// A staging folder that cannot be made safe is simply not swept: it holds nothing this build wrote.
fn staged_config_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = vec![std::env::temp_dir()];
    if let Ok(staging) = crate::protected_dir::staging_dir() {
        dirs.push(staging);
    }
    dirs
}

/// Sweep the staging folders once for staged configs: the leftovers of pre-CR-01 builds in
/// `std::env::temp_dir()` (T-44) and of an interrupted download in the protected staging folder
/// (E-08).
///
/// Best-effort by construction: every failure path is a `continue` or an early return, nothing is
/// propagated, and nothing reaches the user. The log is the only report.
///
/// D-29: neither the file NAMES nor the paths are logged — a staged name embeds the VPN login. Only
/// counts and `TEMP_CLEANUP_*` codes go out, which is the same discipline the interactive cleanup
/// follows.
pub fn sweep_stale_staged_configs() {
    sweep_staged_dirs(&staged_config_dirs(), STAGED_CONFIG_STALE_AFTER);
}

/// [`sweep_stale_staged_configs`] over explicit folders and age; the tests hand it private
/// folders inside the staging roots so they never delete another test's fixture.
fn sweep_staged_dirs(dirs: &[std::path::PathBuf], min_age: std::time::Duration) {
    let Some(shape) = StagedNameShape::learn() else {
        crate::logging::log_app(
            "WARN",
            "[temp-sweep] staged-config naming no longer decomposes — sweep disabled (fail-closed)",
        );
        return;
    };

    let mut removed = 0usize;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            // No such folder, or no permission to list it. Nothing to do and nothing worth reporting.
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            // A name that is not valid UTF-8 cannot be one of ours: the producer builds its output
            // from a whitelist-validated login and its own ASCII literals.
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !shape.matches(file_name) {
                continue;
            }
            match sweep_one_staged_config(&entry.path(), min_age) {
                StagedSweepOutcome::Removed => removed += 1,
                // Expected and uninteresting: another instance may be mid-download.
                StagedSweepOutcome::TooYoung => {}
                StagedSweepOutcome::Refused(code) => crate::logging::log_app(
                    "WARN",
                    &format!("[temp-sweep] candidate refused by the path guard: {code}"),
                ),
                StagedSweepOutcome::Failed(e) => {
                    crate::logging::log_app("WARN", &format!("[temp-sweep] delete failed: {e}"))
                }
            }
        }
    }

    if removed > 0 {
        crate::logging::log_app(
            "INFO",
            &format!(
                "[temp-sweep] removed {removed} stale staged config(s) from the staging folders"
            ),
        );
    }
}

/// Startup entry point: run the sweep on a detached thread.
///
/// The sibling startup sweeps (`dns_guard::sweep_stale_dns_on_startup`,
/// `net_egress::sweep_stale_overrides`) run inline because each touches a handful of files in a
/// directory the app owns. This one enumerates `%TEMP%`, a directory the app does not control and
/// which on a long-lived profile can hold tens of thousands of entries, and then canonicalizes each
/// candidate. That is not work to put in front of the window appearing, and the requirement is
/// explicit: the cleanup must never block or slow startup. Detached and unjoined — nothing waits on
/// it, and a panic inside it cannot take the app down.
pub fn spawn_stale_staged_config_sweep() {
    std::thread::spawn(sweep_stale_staged_configs);
}

/// Copy a config file into the per-user data root.
/// Returns the new path. If the file is already in the data root under a profile name, returns it
/// as-is. A file in the data root under another name (`client.conf`) is renamed to a `*.toml`
/// profile instead of copied, so no plain-text twin stays in the data root (D-07, WR-02); a card
/// that tracked it follows to the new name. A source in a sub-folder of the data root is copied
/// like one from anywhere else. `is_profile_in_data_root` and the watcher filter stay as they are
/// (IN-02 is deferred): every WR-02 profile ends as `*.toml`, which both accept.
///
/// D-03 C: the destination was the executable's own directory. Client `.toml` configs carry the
/// endpoint PASSWORD, so under a Program Files install every imported config would have landed
/// in a directory readable by every account on the machine — the confidentiality regression the
/// data move exists to prevent. The destination is now the per-user root, which is also where
/// the path-confinement guard (`validate_app_path`) looks, so an imported config stays
/// connectable.
#[tauri::command]
pub fn copy_config_to_app_dir(
    app: tauri::AppHandle,
    source_path: String,
) -> Result<String, String> {
    let path = copy_config_to_app_dir_in(user_data_dir().as_path(), &source_path)?;
    // A profile that already lies in the data folder is not taken over, so it keeps its mode.
    let source = (path != source_path)
        .then(|| std::fs::read_to_string(&source_path).ok())
        .flatten();
    if source.is_some_and(|text| take_over(&text).sites_left_out) {
        tell_sites_left_out(&app);
    }
    Ok(path)
}

/// [`copy_config_to_app_dir`] against an explicit data folder. Errors are fixed codes: the source
/// path is user-chosen text and never goes into an error (D-29).
pub(crate) fn copy_config_to_app_dir_in(
    app_dir: &std::path::Path,
    source_path: &str,
) -> Result<String, String> {
    let src = std::path::Path::new(source_path);
    if !src.exists() {
        return Err("SOURCE_NOT_FOUND".to_string());
    }
    let src_dir = src.parent().unwrap_or(std::path::Path::new(""));

    // Already in the data root. The comparison is canonical, so a differently spelled path to the
    // data folder is recognised too.
    let in_data_root = match (
        std::fs::canonicalize(src_dir),
        std::fs::canonicalize(app_dir),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => src_dir == app_dir,
    };
    if in_data_root {
        // A profile name needs no copy. Anything else (a 3.2.0 import kept as `client.conf`) is
        // renamed to one, so its password can move into the store (WR-02, D-01).
        if src
            .file_name()
            .is_some_and(crate::profile_store::is_profile_name)
        {
            return Ok(source_path.to_string());
        }
        return crate::commands::manifest::move_into_profile_name_in(app_dir, src)
            .map(|moved| moved.to_string_lossy().to_string());
    }

    if src.file_name().is_none() {
        return Err("INVALID_SOURCE_PATH".to_string());
    }
    let mut bytes = std::fs::read(src)
        .map_err(|e| format!("{}|{:?}", crate::profile_store::READ_FAILED, e.kind()))?;
    // As in every import: the profile is made one for the app first.
    let taken_over = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| take_over(text).text);
    if let Some(text) = taken_over {
        bytes = text.into_bytes();
    }

    // Phase 19 UAT: never overwrite a same-named file in the app dir — that clobbered a tracked
    // config's content (data loss), and under folder-as-truth adoption the copy appears as its own
    // card. Each candidate name is CLAIMED by the store's exclusive create, so a name taken in the
    // meantime moves on to the next one instead of being replaced: `<stem>.toml`, then
    // `<stem>-2.toml`, `<stem>-3.toml`, … (bounded). The display name comes from the `.toml`
    // itself, so the on-disk suffix does not affect the card title.
    //
    // SEC-07 / E-01: the copy is always named `*.toml`, whatever the source's extension. Only a
    // profile name moves the endpoint password into the protected store; an import kept as
    // `client.conf` would hold its password in plain text in the data root for good.
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("config");
    let candidates = std::iter::once(app_dir.join(format!("{stem}.toml")))
        .chain((2..=999).map(|n| app_dir.join(format!("{stem}-{n}.toml"))));
    for candidate in candidates {
        match crate::profile_store::create_new_in(app_dir, &candidate, &bytes) {
            Ok(()) => return Ok(candidate.to_string_lossy().to_string()),
            Err(e) if e == crate::profile_store::EXISTS => continue,
            Err(e) => return Err(e),
        }
    }
    Err("CONFIG_NAME_UNAVAILABLE".to_string())
}

/// Find .toml config files in the per-user data root.
///
/// D-03 C: scanned the executable's directory before the move. It must follow the destination
/// `copy_config_to_app_dir` writes to — a scanner looking at the old location would find nothing
/// and the app would report "no config" while the user's configs sat in the data root.
#[tauri::command]
pub fn auto_detect_config() -> Option<String> {
    let dir = user_data_dir();
    for e in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml")
            && path.file_name().and_then(|s| s.to_str()) != Some("Cargo.toml")
        {
            // Verify it looks like a trusttunnel config (has [endpoint] or [listener])
            if let Ok(content) = std::fs::read_to_string(&path) {
                if crate::commands::manifest::looks_like_config(&content) {
                    return Some(path.to_string_lossy().to_string());
                }
            }
        }
    }
    None
}

#[tauri::command]
pub fn config_file_exists(config_path: String) -> bool {
    std::path::Path::new(&config_path).is_file()
}

/// Register the active config file so the SINGLE app-wide data-dir watcher
/// (`manifest::start_configs_watcher`) emits `config-file-changed { exists, path }` for it on
/// create/remove/modify.
///
/// PP-6: this NO LONGER spawns its own `notify` watcher. Before PP-6 there were two OS watchers on
/// the same `user_data_dir` (this one for the active file + the app-wide list watcher). They
/// are collapsed into ONE: `start_configs_watcher` reads the active path registered here and emits
/// the byte-identical `{ exists, path }` payload. The FE contract (useConfigLifecycle) is unchanged
/// — same event name, same payload, same external-delete/restore semantics (the self-delete guard
/// still disambiguates in-app vs external). `app` is accepted for signature compatibility with the
/// FE `invoke("watch_config_file", { configPath })` call (the watcher is app-wide now).
#[tauri::command]
pub fn watch_config_file(_app: tauri::AppHandle, config_path: String) {
    crate::commands::manifest::set_active_config_path(config_path);
}

/// Clear the registered active config path (PP-6). After this the app-wide watcher stops emitting
/// `config-file-changed` until a new path is registered. No thread to tear down anymore.
#[tauri::command]
pub fn unwatch_config_file() {
    crate::commands::manifest::clear_active_config_path();
}

/// Remove `[endpoint].password` from the view data (D-15 / F1): the webview gets the password only
/// through `reveal_endpoint_password`, never with the settings it renders on open.
fn strip_endpoint_password(value: &mut serde_json::Value) {
    if let Some(endpoint) = value.get_mut("endpoint").and_then(|e| e.as_object_mut()) {
        endpoint.remove("password");
    }
}

/// Return one profile's VPN password on an explicit request (the eye in the connection settings).
///
/// D-15: `read_client_config` no longer carries the password, so this is the only way the webview
/// gets it. `Ok(None)` means the profile has no password. Errors are stable codes without paths.
/// This function logs nothing on purpose (D-29): the value must never reach a log line.
#[tauri::command]
pub fn reveal_endpoint_password(config_path: String) -> Result<Option<String>, String> {
    validate_app_path(&config_path)?;
    crate::profile_store::read_endpoint_password(std::path::Path::new(&config_path))
}

/// Tell the webview why a profile has no VPN password to connect with, in the code a refused
/// connect reports: none on this computer (D-06), or one that was saved for another server
/// (SEC-BIND-01). `None` when it has one; the password never crosses IPC here. A damaged or
/// unavailable store entry counts as missing. Logs nothing (D-29).
#[tauri::command]
pub fn endpoint_password_problem(config_path: String) -> Result<Option<&'static str>, String> {
    validate_app_path(&config_path)?;
    let resolved = crate::profile_store::resolve(std::path::Path::new(&config_path))?;
    Ok(crate::session_override::password_problem(&resolved))
}

#[tauri::command]
pub fn read_client_config(config_path: String) -> Result<serde_json::Value, String> {
    validate_app_path(&config_path)?;
    let content =
        std::fs::read_to_string(&config_path).map_err(|e| format!("Failed to read config: {e}"))?;

    // Parse and validate via typed struct (applies defaults for missing fields)
    let mut cfg = match ClientConfig::validate(&content) {
        Ok(c) => c,
        Err(_first_err) => {
            // Attempt recovery: strip malformed exclusions blocks and re-parse
            eprintln!("[config] Parse error: {_first_err}. Attempting recovery...");
            let mut lines: Vec<&str> = Vec::new();
            let mut skip = false;
            for line in content.lines() {
                let t = line.trim();
                if t.starts_with("exclusions") && t.contains('[') {
                    skip = true;
                    continue;
                }
                if skip {
                    if t == "]" {
                        skip = false;
                        continue;
                    }
                    if t.starts_with('"') || t.is_empty() || t.starts_with('#') {
                        continue;
                    }
                    skip = false;
                }
                lines.push(line);
            }
            let fixed = lines.join("\n");
            match ClientConfig::validate(&fixed) {
                Ok(c) => {
                    // IN-01: do NOT overwrite the user's source file as a READ side effect. The
                    // recovery heuristic (stripping a malformed `exclusions` block) could drop
                    // legitimate content in an edge layout, and a destructive rewrite leaves no
                    // way back. Write the recovered config to a SIDE `.recovered` file instead so
                    // the original is preserved for inspection; the in-memory `c` is what this
                    // read returns, so the app still works with the recovered view this session.
                    let recovered_path = format!("{config_path}.recovered");
                    // PP-1: the recovered copy is a password-bearing config — write it atomically
                    // so a crash can't leave a truncated `.recovered` file. Best-effort (a failure
                    // just means no side copy; the in-memory recovered `c` still drives this read).
                    let _ = crate::profile_store::write_new(
                        std::path::Path::new(&recovered_path),
                        fixed.as_bytes(),
                    );
                    eprintln!(
                        "[config] Recovery successful; recovered copy written to {recovered_path} (original left intact)"
                    );
                    c
                }
                Err(e) => return Err(format!("Failed to parse config: {e}")),
            }
        }
    };

    // Ensure DHCP ports are present
    let had_dhcp = cfg.killswitch_allow_ports.contains(&67);
    cfg.ensure_dhcp_ports();

    // Auto-patch file if DHCP ports were missing. Only this case writes: opening a well-formed
    // profile is read-only. The patch is a locked read-modify-write that adds 67/68 to the list
    // found ON DISK under the lock (not the list parsed above), so a save that landed in between
    // keeps its own edits. PP-1: the write is atomic. Best-effort (a failure just skips the
    // auto-patch; the in-memory cfg is used).
    if !had_dhcp {
        let patched =
            crate::profile_store::update_toml(std::path::Path::new(&config_path), |doc| {
                let mut ports: Vec<i64> = doc
                    .get("killswitch_allow_ports")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|e| e.as_integer()).collect())
                    .unwrap_or_default();
                for p in [67_i64, 68_i64] {
                    if !ports.contains(&p) {
                        ports.push(p);
                    }
                }
                let mut array = toml_edit::Array::new();
                for p in ports {
                    array.push(p);
                }
                doc["killswitch_allow_ports"] = toml_edit::value(array);
                Ok(())
            });
        if patched.is_ok() {
            eprintln!("[config] Auto-patched: killswitch_allow_ports with DHCP ports");
        }
    }

    // Convert to JSON via serde (typed → json preserves all fields including `extra`), then drop
    // the password: it is returned only on request (D-15 / F1).
    let mut value = serde_json::to_value(&cfg).map_err(|e| format!("Failed to convert: {e}"))?;
    strip_endpoint_password(&mut value);
    Ok(value)
}

/// Convert a JSON scalar (or scalar array) into a `toml_edit::Value`.
///
/// Returns `None` for `null` (so a null in the payload leaves the on-disk value untouched) and
/// for arrays containing non-scalars / nested objects (handled via table recursion instead) — in
/// both cases the merge skips the key and keeps whatever is already on disk.
fn json_scalar_to_toml_edit(v: &serde_json::Value) -> Option<toml_edit::Value> {
    use serde_json::Value as J;
    match v {
        J::Null | J::Object(_) => None,
        J::Bool(b) => Some(toml_edit::Value::from(*b)),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml_edit::Value::from(i))
            } else {
                n.as_f64().map(toml_edit::Value::from)
            }
        }
        J::String(s) => Some(toml_edit::Value::from(s.as_str())),
        J::Array(arr) => {
            let mut out = toml_edit::Array::new();
            for el in arr {
                match el {
                    J::Bool(b) => out.push(*b),
                    J::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            out.push(i);
                        } else {
                            // clippy::question_mark (rust 1.97+): `?` short-circuits to
                            // None when the JSON number is neither i64 nor f64 — same as
                            // the former `else if let Some(f) … else { return None }`.
                            let f = n.as_f64()?;
                            out.push(f);
                        }
                    }
                    J::String(s) => out.push(s.as_str()),
                    // Array of objects/arrays — don't attempt; keep the on-disk array.
                    _ => return None,
                }
            }
            Some(toml_edit::Value::Array(out))
        }
    }
}

/// Deep-merge a JSON object onto a `toml_edit` table WITHOUT deleting keys the payload omits.
///
/// This is the core of the config-mangling fix: for every key the editor sends we set/recurse,
/// but any key already on disk that the editor does NOT send is left exactly as-is (value,
/// comment and position preserved by toml_edit). `skip_keys` are never written from the payload
/// (used at the top level to protect RoutingPanel-managed keys) — they keep their on-disk value.
fn merge_json_into_table(
    table: &mut toml_edit::Table,
    obj: &serde_json::Map<String, serde_json::Value>,
    skip_keys: &[&str],
) {
    for (k, v) in obj {
        if skip_keys.contains(&k.as_str()) {
            continue;
        }
        match v {
            serde_json::Value::Object(child) => {
                // Ensure a sub-table exists, then merge into it (never deleting its other keys).
                if spelled_out(table, k).is_none() {
                    table.insert(k, toml_edit::Item::Table(toml_edit::Table::new()));
                }
                if let Some(sub) = table.get_mut(k).and_then(|i| i.as_table_mut()) {
                    // skip_keys only protects the top level — recurse with no skip.
                    merge_json_into_table(sub, child, &[]);
                }
            }
            // A null in the payload means "no change" — keep the on-disk value.
            serde_json::Value::Null => {}
            other => {
                if let Some(mut val) = json_scalar_to_toml_edit(other) {
                    match table.get_mut(k) {
                        // Key already on disk: mutate the value IN PLACE so the key's entry
                        // (its leading `# comment` + spacing decor) is preserved. A plain
                        // `insert` rebuilds the entry and strips those comments — that was how
                        // the config lost its header comments on every save.
                        Some(item) => {
                            if let Some(existing_val) = item.as_value() {
                                *val.decor_mut() = existing_val.decor().clone();
                            }
                            *item = toml_edit::Item::Value(val);
                        }
                        None => {
                            table.insert(k, toml_edit::value(val));
                        }
                    }
                }
            }
        }
    }
}

/// The standard full-tunnel TUN listener block, byte-for-byte matching what the setup
/// wizard writes (`ssh::build_client_config`). Used to synthesize `[listener.tun]` when a
/// config has none — e.g. a legacy SOCKS-only config being converted to TUN.
fn default_tun_table() -> toml_edit::Table {
    let mut tun = toml_edit::Table::new();
    tun.insert("mtu_size", toml_edit::value(1350));
    tun.insert("change_system_dns", toml_edit::value(true));
    let mut inc = toml_edit::Array::new();
    inc.push("0.0.0.0/0");
    inc.push("::/1");
    inc.push("8000::/1"); // pii-gate-allow: Required IPv6 half-space route, not a server address.
    tun.insert("included_routes", toml_edit::value(inc));
    let mut exc = toml_edit::Array::new();
    for route in ["::1/128", "fe80::/10", "ff00::/8", "fc00::/7"] {
        exc.push(route);
    }
    tun.insert("excluded_routes", toml_edit::value(exc));
    tun
}

/// The ordinary table `key` of `parent`. The core also reads a table that is written inline
/// (`listener = { … }`), while every edit of a profile looks for an ordinary one and would pass it
/// by, so an inline one is spelled out here.
pub(crate) fn spelled_out<'a>(
    parent: &'a mut toml_edit::Table,
    key: &str,
) -> Option<&'a mut toml_edit::Table> {
    if let Some(inline) = parent.get(key).and_then(|item| item.as_inline_table()) {
        let mut table = inline.clone().into_table();
        if let Some(behind) = inline.decor().suffix() {
            table.decor_mut().set_suffix(behind.clone());
        }
        // The lines above belong to the key, and a header holds its key between the brackets: a
        // comment that stayed with it would end up in there, and nothing could read the file again.
        if let Some(mut name) = parent.key_mut(key) {
            if let Some(above) = name.leaf_decor().prefix() {
                table.decor_mut().set_prefix(above.clone());
            }
            name.leaf_decor_mut().clear();
        }
        parent.insert(key, toml_edit::Item::Table(table));
    }
    parent.get_mut(key)?.as_table_mut()
}

/// TUN-only enforcement (the client SOCKS5 listener mode was removed — the app is TUN-only).
/// Strips any `[listener.socks]` and guarantees a `[listener.tun]` exists. A legacy/imported
/// config that declared only SOCKS is converted to a full-tunnel TUN listener so the C++
/// sidecar always brings up the WinTUN adapter — never a local proxy. Fields inside an
/// existing `[listener.tun]` are left untouched. Operates on a toml_edit document so all
/// other sections (endpoint, credentials, routing, comments) are preserved verbatim.
///
/// `true` when the document asked for a proxy. The core reports such a listener ready like any
/// other, so the window would say «Подключено» while every program goes past the VPN: whoever
/// starts the core asks here first (`session_override::prepare_spawn_config`).
pub(crate) fn ensure_tun_listener(doc: &mut toml_edit::DocumentMut) -> bool {
    let root = doc.as_table_mut();
    if spelled_out(root, "listener").is_none() {
        root.insert("listener", toml_edit::table());
    }
    let Some(listener) = spelled_out(root, "listener") else {
        return false;
    };
    // Implicit so the sub-tables render as `[listener.tun]` with no bare `[listener]` header.
    listener.set_implicit(true);
    let proxy = listener.remove("socks").is_some();
    if spelled_out(listener, "tun").is_none() {
        listener.insert("tun", toml_edit::Item::Table(default_tun_table()));
    }
    proxy
}

/// One-shot normalization for a raw config TOML: if it declares the removed
/// `[listener.socks]` mode, convert it to TUN and return the rewritten text; otherwise
/// return `None` so the caller can skip the disk write (TUN-only configs are never
/// rewritten). Unparseable input returns `None` — never rewrite a file we cannot read.
pub fn normalize_config_socks_to_tun(toml_text: &str) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = toml_text.parse().ok()?;
    ensure_tun_listener(&mut doc).then(|| doc.to_string())
}

/// What becomes of a profile that comes from outside the app.
pub(crate) struct TakenOver {
    /// The text to store, `None` when it stays as it is.
    pub text: Option<String>,
    /// The profile came with a list of sites of its own, which the app does not read.
    pub sites_left_out: bool,
}

/// Make a profile from outside (a file, a link) one the app can keep its promise with. A text that
/// does not parse stays as it is.
///
/// - A local proxy becomes the adapter: a proxy would leave every program outside the VPN.
/// - «Only these sites» becomes the ordinary mode. The app has one list of rules for all its
///   profiles and empties the list of the file at the first start, and in that mode an empty list
///   means that nothing goes through the VPN, under «Подключено». The ordinary mode sends too much
///   through the VPN, never too little, and the mode is one click away.
pub(crate) fn take_over(text: &str) -> TakenOver {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return TakenOver {
            text: None,
            sites_left_out: false,
        };
    };
    let proxy = ensure_tun_listener(&mut doc);
    let selective = doc.get("vpn_mode").and_then(|v| v.as_str()) == Some("selective");
    if selective {
        doc["vpn_mode"] = toml_edit::value("general");
    }
    let own_list = doc
        .get("exclusions")
        .and_then(|v| v.as_array())
        .is_some_and(|list| !list.is_empty());
    TakenOver {
        text: (proxy || selective).then(|| doc.to_string()),
        sites_left_out: selective || own_list,
    }
}

/// Tell the window that a list of sites stayed behind ([`TakenOver::sites_left_out`]).
pub(crate) fn tell_sites_left_out(app: &tauri::AppHandle) {
    use tauri::Emitter;
    app.emit("import-sites-left-out", ()).ok();
}

/// One-shot sweep at startup: convert any on-disk client config that still declares the
/// removed `[listener.socks]` mode to a full-tunnel `[listener.tun]`. Runs BEFORE the config
/// fs-watcher starts (so the «Подключение» list loads already-normalized) and while no VPN
/// session is live (so it never races the connectivity monitor / FAB-05 switch logic — a
/// mid-connect rewrite of the active config would fight the watcher). Idempotent: TUN-only
/// configs are read but never rewritten (no mtime change, no watcher churn). Best-effort — an
/// unreadable/unwritable file is skipped. D-29: config contents are NEVER logged (they carry
/// credentials); only a fixed phrase is emitted.
pub fn normalize_all_configs_to_tun() {
    let dir = user_data_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        if path.file_name().and_then(|s| s.to_str()) == Some("Cargo.toml") {
            continue;
        }
        // PP-1: atomic normalize — a crash while rewriting a legacy config must not truncate
        // this password-bearing `.toml`. The read and the rewrite are one locked step, and a TOML
        // that needs no change is left untouched (the store skips an identical write).
        // Best-effort (an unreadable or unwritable file is simply skipped).
        let mut converted = false;
        let outcome = crate::profile_store::update_text(&path, |content| {
            Ok(match normalize_config_socks_to_tun(content) {
                Some(normalized) => {
                    converted = true;
                    normalized
                }
                None => content.to_string(),
            })
        });
        if outcome.is_ok() && converted {
            crate::logging::log_app(
                "INFO",
                "[config] normalized a legacy SOCKS listener to TUN (SOCKS client mode removed)",
            );
        }
    }
}

/// Apply an editor's config payload onto the existing on-disk TOML *without* losing anything the
/// payload omits.
///
/// The previous implementation re-serialized the whole config from the frontend JSON, so any
/// field the editor didn't echo back — most damagingly the entire `[listener.tun]` routing block
/// (`included_routes`, `mtu_size`, `excluded_routes`) — was dropped, leaving the tunnel with no
/// routes and silently breaking a working connection on the next reconnect (it "connects" but
/// passes no traffic). We instead start from the existing document (toml_edit keeps comments, key
/// order and every field) and merge only the keys present in the payload.
fn apply_config_edit(existing: &str, config: &serde_json::Value) -> Result<String, String> {
    // D-29: a TOML parse error quotes the offending source line, which can be a password line,
    // so only the stable code leaves this function (the frontend maps it to user text).
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|_: toml_edit::TomlError| crate::profile_store::PARSE_FAILED.to_string())?;

    // Routing-managed keys belong to RoutingPanel (resolve_and_apply); a Settings/EditView save
    // must never clobber them, so they are skipped here and keep their on-disk value.
    let routing_managed = [
        "exclusions",
        "exclusions_file",
        "blocked_file",
        "process_direct_file",
        "process_proxy_file",
        "process_block_file",
        "vpn_mode",
    ];
    // The settings view is stripped of the password (D-15), so an editor, the unsaved-draft stash
    // and the wizard send it absent or empty: that means "unchanged", never "clear it".
    let mut payload = config.clone();
    if let Some(endpoint) = payload.get_mut("endpoint").and_then(|e| e.as_object_mut()) {
        if endpoint
            .get("password")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.is_empty())
        {
            endpoint.remove("password");
        }
    }
    if let Some(obj) = payload.as_object() {
        merge_json_into_table(doc.as_table_mut(), obj, &routing_managed);
    }

    // TUN-only enforcement (SOCKS5 client listener mode removed): strip any `[listener.socks]`
    // the merge may have carried in and guarantee a `[listener.tun]` remains, so a saved config
    // can never spawn the sidecar in local-proxy mode. Fields inside an existing tun block are
    // preserved by the merge above.
    ensure_tun_listener(&mut doc);

    // DHCP ports (67, 68) must stay in killswitch_allow_ports so the Kill Switch never blocks a
    // DHCP lease renewal. ENSURE rather than replace — keep any other configured ports (the old
    // code hard-reset this to exactly [67, 68], silently dropping a user's extra allow-ports).
    {
        let mut ports_list: Vec<i64> = doc
            .get("killswitch_allow_ports")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|e| e.as_integer()).collect())
            .unwrap_or_default();
        for p in [67_i64, 68_i64] {
            if !ports_list.contains(&p) {
                ports_list.push(p);
            }
        }
        let mut ports = toml_edit::Array::new();
        for p in &ports_list {
            ports.push(*p);
        }
        doc["killswitch_allow_ports"] = toml_edit::value(ports);
    }

    // Remove empty custom_sni — the sidecar may interpret "" as "empty SNI".
    if let Some(endpoint) = doc.get_mut("endpoint").and_then(|e| e.as_table_mut()) {
        if endpoint
            .get("custom_sni")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.is_empty())
        {
            endpoint.remove("custom_sni");
        }
    }

    // IN-58: an explicitly-emptied endpoint.name (the user cleared the «Имя конфига» field) means
    // "clear the title" → the card falls back to the username. The frontend now sends name = ""
    // (not undefined) so the merge wrote it; strip the empty key so the .toml carries no `name =
    // ""` and the file-derived name is truly empty. (Previously the field sent `undefined`, the
    // key was omitted, and the non-destructive merge KEPT the old on-disk name — the «снэкбар
    // сохранено, а имя не менялось» bug.)
    if let Some(endpoint) = doc.get_mut("endpoint").and_then(|e| e.as_table_mut()) {
        if endpoint
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.is_empty())
        {
            endpoint.remove("name");
        }
    }

    Ok(doc.to_string())
}

#[tauri::command]
pub fn save_client_config(config_path: String, config: serde_json::Value) -> Result<(), String> {
    validate_app_path(&config_path)?;
    // Safety: refuse to save config that's missing [endpoint] — would break the sidecar
    if config
        .get("endpoint")
        .and_then(|e| e.as_object())
        .is_none_or(|e| e.is_empty())
    {
        return Err("Refusing to save: endpoint section is missing or empty".into());
    }

    // WR-01: defense-in-depth on the display name, same as rename_config/WR-02. The inline
    // rename path validates `endpoint.name` twice (ConfigCard client-side AND rename_config
    // server-side via validate_config_name). The ConfigEditView «Имя конфига» edit persists
    // through THIS command instead, so without the SAME server-side check a direct
    // `invoke("save_client_config", { config: { endpoint: { name: "<65+ chars / control
    // chars>" } } })` bypasses the client validation and writes a garbage/over-long name that
    // list_configs then renders as the card title. Validate it here with the exact same
    // validator rename_config uses. An empty/absent name is allowed (the card falls back to the
    // username) — only a PRESENT non-empty name is checked.
    if let Some(name) = config
        .get("endpoint")
        .and_then(|e| e.as_object())
        .and_then(|e| e.get("name"))
        .and_then(|n| n.as_str())
    {
        if !name.is_empty() {
            crate::ssh::sanitize::validate_config_name(name)?;
        }
    }

    // Non-destructive save: merge the editor's payload onto the existing on-disk document so
    // nothing the payload omits is lost (comments, key order, and crucially the [listener.tun]
    // routing block — included_routes / mtu_size / excluded_routes). See apply_config_edit.
    //
    // E-01 / SEC-04: the read, the merge and the write happen under the profile's lock. An
    // unreadable file aborts with PROFILE_READ_FAILED instead of being merged onto an empty
    // document (which would wipe the routing block and credentials). The write is atomic
    // (PP-1: temp → fsync → rename → parent-dir fsync), so a crash never leaves a truncated file.
    crate::profile_store::update_text(std::path::Path::new(&config_path), |existing| {
        apply_config_edit(existing, &config)
    })?;

    // IN-26 follow-up: keep the manifest display name in sync with the freshly-saved
    // endpoint.name. ConfigEditView's «Имя конфига» edit goes through THIS save (it rewrites the
    // .toml), NOT rename_config, so without this the manifest label drifted stale and an old name
    // resurfaced (e.g. as the import copy name «<old> (копия)»). Best-effort: a sync failure must
    // not fail the save — the file (the source of truth for the card) is already written.
    let _ = crate::commands::manifest::sync_entry_name_from_file(&config_path);

    Ok(())
}

// ═══════════════════════════════════════════════════════════════
//   Tests
// ═══════════════════════════════════════════════════════════════

/// The saved profile's Kill Switch setting as the CORE reads it: an absent `killswitch_enabled` is
/// OFF. `None` when the file cannot be read or parsed, which never counts as a change (E-07). A
/// read needs no lock: profile writes are atomic.
pub(crate) fn saved_profile_killswitch(config_path: &str) -> Option<bool> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    Some(
        doc.get("killswitch_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    )
}

#[cfg(test)]
mod tests {
    struct ExportTestDir(std::path::PathBuf);

    impl ExportTestDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tt-export-security-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for ExportTestDir {
        fn drop(&mut self) {
            // Fixtures contain only immediate files and links. Never recurse through them.
            if let Ok(entries) = std::fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    use super::*;

    // ── delete_staged_temp_file: CR-01 end to end through the COMMAND ─────────────────
    //
    // `paths.rs` already covers `validate_temp_staged_path` case by case. These two go through
    // the registered command itself, because the thing that has to be true is not "the guard
    // returns Err" but "the file is gone" / "the file is still there".

    /// The credential really leaves the disk. Before CR-01 the staged export — which carries
    /// the endpoint password — stayed in `%TEMP%` forever after every «Скачать конфиг».
    #[test]
    fn delete_staged_temp_file_removes_the_staged_config() {
        let staged =
            std::env::temp_dir().join(format!("tt_test_cmd_cleanup_{}.toml", std::process::id()));
        std::fs::write(&staged, "password = \"secret\"\n").expect("temp write must succeed");
        assert!(staged.exists(), "the fixture must exist before the call");

        let result = delete_staged_temp_file(staged.to_string_lossy().to_string());
        let still_there = staged.exists();
        let _ = std::fs::remove_file(&staged);

        result.expect("removing a file staged in the temp dir must succeed");
        assert!(
            !still_there,
            "the staged credential must be gone from %TEMP%"
        );
    }

    /// The command must be impossible to aim at the app data dir — that is where the wizard's
    /// live config lives, and `copy_file`'s wizard door reads from it. A frontend that passed a
    /// data-dir path must get a refusal AND leave the file untouched.
    #[test]
    fn delete_staged_temp_file_refuses_the_app_data_dir_and_leaves_the_file() {
        let live = user_data_dir().join(format!("tt_test_cmd_live_{}.toml", std::process::id()));
        std::fs::write(&live, "loglevel = \"info\"\n").expect("app-dir write must succeed");

        let err = delete_staged_temp_file(live.to_string_lossy().to_string())
            .expect_err("the app data dir must never be deletable through this command");
        let survived = live.exists();
        let _ = std::fs::remove_file(&live);

        assert_eq!(
            err,
            crate::commands::paths::TEMP_CLEANUP_APP_DATA_DIR,
            "the refusal must name the app data dir, got: {err}"
        );
        assert!(survived, "the live config must still be on disk");
    }

    // ── The T-44 startup sweep ────────────────────────────────────────────────────────
    //
    // The thing under test is a DELETION that runs unattended, so the cases that matter are the
    // ones where nothing must happen. Each of those asserts BOTH the specific refusal and that the
    // fixture survived: a bug that skipped the file for the wrong reason (never matched the name,
    // never ran at all) would satisfy a bare "it still exists" check and prove nothing.
    //
    // `sweep_one_staged_config` is called with `Duration::ZERO` where the age gate is not the
    // subject — otherwise every fixture would have to be backdated and the guard under test would
    // never be reached. The gate itself gets its own test through the real driver.

    /// A staged export under the producer's own name is recognised and removed. The name comes
    /// FROM `client_config_filename`, so this cannot pass against a matcher that agrees with a
    /// stale hardcoded pattern rather than with the producer.
    #[test]
    fn sweep_removes_a_staged_config_whose_name_the_producer_would_emit() {
        let name = client_config_filename(&format!("t44rm{}", std::process::id()), Some("DE"));
        let staged = std::env::temp_dir().join(&name);
        std::fs::write(&staged, "password = \"secret\"\n").expect("temp write must succeed");

        let shape = StagedNameShape::learn().expect("the producer's shape must be derivable");
        let outcome = sweep_one_staged_config(&staged, std::time::Duration::ZERO);
        let still_there = staged.exists();
        let _ = std::fs::remove_file(&staged);

        assert!(
            shape.matches(&name),
            "the sweep must recognise its own producer's name: {name}"
        );
        assert_eq!(outcome, StagedSweepOutcome::Removed, "got: {outcome:?}");
        assert!(
            !still_there,
            "the staged credential must be gone from %TEMP%"
        );
    }

    /// The three name forms the producer can emit — branded, country-prefixed, and the degenerate
    /// fallback — are all recognised, and a plausible near-miss is not.
    #[test]
    fn sweep_name_shape_covers_every_producer_form_and_nothing_else() {
        let shape = StagedNameShape::learn().expect("the producer's shape must be derivable");

        assert!(shape.matches(&client_config_filename("alice", None)));
        assert!(shape.matches(&client_config_filename("alice", Some("de"))));
        assert!(
            shape.matches(&client_config_filename("", None)),
            "the degenerate fallback name"
        );

        // Near-misses. The last two matter most: a sweep that accepted a bare `.toml` or a
        // login-less stem would be deleting other software's files out of a shared directory.
        assert!(!shape.matches("notes.txt"));
        assert!(!shape.matches("trusttunnel_client.toml.bak"));
        assert!(!shape.matches("somethingelse.toml"));
        assert!(!shape.matches(&format!("{}{}", shape.brand_prefix, shape.suffix)));
    }

    /// **The blast-radius guard.** A file with the producer's exact name sitting in the APP DATA
    /// DIR — where the wizard's live config lives — must survive. The sweep only ever enumerates
    /// the temp dir, and even handed the path directly the shared guard refuses it unconditionally.
    #[test]
    fn sweep_refuses_the_same_name_in_the_app_data_dir_and_leaves_it_on_disk() {
        let name = client_config_filename(&format!("t44app{}", std::process::id()), None);
        let live = user_data_dir().join(&name);
        std::fs::write(&live, "password = \"live\"\n").expect("app-dir write must succeed");

        let outcome = sweep_one_staged_config(&live, std::time::Duration::ZERO);
        // Also drive the real entry point, to pin that a full sweep never leaves the temp dir.
        sweep_stale_staged_configs();
        let survived = live.exists();
        let _ = std::fs::remove_file(&live);

        assert_eq!(
            outcome,
            StagedSweepOutcome::Refused(
                crate::commands::paths::TEMP_CLEANUP_APP_DATA_DIR.to_string()
            ),
            "the refusal must name the app data dir, got: {outcome:?}"
        );
        assert!(survived, "the live config must still be on disk");
    }

    /// A file in the temp dir that is not ours is never a candidate — the name filter drops it
    /// before any deletion code sees it. `%TEMP%` is shared with every other program on the
    /// machine, so this is the difference between a cleanup and vandalism.
    #[test]
    fn sweep_leaves_a_non_matching_file_in_the_temp_dir_alone() {
        let name = format!("tt_test_t44_unrelated_{}.toml", std::process::id());
        let other = std::env::temp_dir().join(&name);
        std::fs::write(&other, "not ours\n").expect("temp write must succeed");

        let shape = StagedNameShape::learn().expect("the producer's shape must be derivable");
        sweep_stale_staged_configs();
        let survived = other.exists();
        let _ = std::fs::remove_file(&other);

        assert!(
            !shape.matches(&name),
            "a foreign name must not match the producer's shape"
        );
        assert!(survived, "a file that is not ours must not be touched");
    }

    /// The age gate, through the REAL driver with the REAL threshold: a freshly staged file — the
    /// shape a second instance's in-flight download has — is left alone even though its name
    /// matches perfectly.
    #[test]
    fn sweep_leaves_a_freshly_staged_config_for_a_concurrent_instance() {
        let name = client_config_filename(&format!("t44fresh{}", std::process::id()), None);
        let staged = std::env::temp_dir().join(&name);
        std::fs::write(&staged, "password = \"in flight\"\n").expect("temp write must succeed");

        let shape = StagedNameShape::learn().expect("the producer's shape must be derivable");
        sweep_stale_staged_configs();
        let survived = staged.exists();
        let _ = std::fs::remove_file(&staged);

        assert!(
            shape.matches(&name),
            "the fixture must be a name the sweep DOES recognise"
        );
        assert!(
            survived,
            "a file young enough to belong to a live download must survive the sweep"
        );
    }

    /// **The escape-through-a-link case.** A reparse point planted in the temp dir under the
    /// producer's name, pointing OUT of the temp dir, must not be followed: neither the link nor
    /// its target may be removed. The temp dir is world-writable, so planting one is a real move,
    /// not a hypothetical.
    ///
    /// A junction is used rather than a file symlink because `mklink /J` needs neither elevation
    /// nor Developer Mode, so this actually runs on an ordinary dev machine — the same fixture
    /// choice `paths.rs` documents for its own reparse-point tests.
    #[cfg(windows)]
    #[test]
    fn sweep_refuses_a_reparse_point_that_leaves_the_temp_dir() {
        let name = client_config_filename(&format!("t44link{}", std::process::id()), None);
        let link = std::env::temp_dir().join(&name);
        // The target is a directory OUTSIDE the temp root, with a file in it to prove nothing was
        // deleted through the link.
        let target_dir = user_data_dir().join(format!("tt_test_t44_target_{}", std::process::id()));
        let victim = target_dir.join("victim.toml");
        std::fs::create_dir_all(&target_dir).expect("target mkdir must succeed");
        std::fs::write(&victim, "password = \"must survive\"\n")
            .expect("target write must succeed");
        let _ = std::fs::remove_dir(&link);

        // `mklink` is a cmd builtin, hence `/C`.
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target_dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !created {
            let _ = std::fs::remove_file(&victim);
            let _ = std::fs::remove_dir(&target_dir);
            println!(
                "SKIPPED: `mklink /J` failed on this machine (temp dir on a filesystem without \
                 reparse points?) — the escape-through-a-link half was NOT exercised."
            );
            return;
        }

        // Without this the test would pass identically against code with no reparse check at all.
        let is_reparse_point = std::fs::symlink_metadata(&link)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);

        let shape = StagedNameShape::learn().expect("the producer's shape must be derivable");
        let outcome = sweep_one_staged_config(&link, std::time::Duration::ZERO);
        let link_survived = std::fs::symlink_metadata(&link).is_ok();
        let victim_survived = victim.exists();

        // Remove the junction ENTRY only — `remove_dir_all` here would descend into the target.
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_file(&victim);
        let _ = std::fs::remove_dir(&target_dir);

        assert!(
            is_reparse_point,
            "the fixture is not a reparse point — this test would pass vacuously"
        );
        assert!(
            shape.matches(&name),
            "the fixture must carry a name the sweep DOES consider"
        );
        assert_eq!(
            outcome,
            StagedSweepOutcome::Refused(
                crate::commands::paths::TEMP_CLEANUP_REPARSE_POINT.to_string()
            ),
            "the refusal must name the reparse point, got: {outcome:?}"
        );
        assert!(
            link_survived,
            "the sweep must not delete a link it did not create"
        );
        assert!(victim_survived, "nothing may be deleted THROUGH the link");
    }

    // ── reveal_endpoint_password (D-13, D-15, F2, F9) ─────────────────────────────────

    /// A profile file inside the app data dir, removed on drop.
    struct RevealFixture(std::path::PathBuf);

    impl RevealFixture {
        fn new(tag: &str, text: &str) -> Self {
            let dir = user_data_dir().join(format!("reveal-tests-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{tag}.toml"));
            std::fs::write(&path, text).unwrap();
            Self(path)
        }

        fn arg(&self) -> String {
            self.0.to_string_lossy().to_string()
        }
    }

    impl Drop for RevealFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn reveal_endpoint_password_returns_value_none_or_a_stable_code() {
        let with = RevealFixture::new(
            "rv-with",
            "[endpoint]
password = \"p@ss\"
",
        );
        assert_eq!(
            reveal_endpoint_password(with.arg()),
            Ok(Some("p@ss".to_string()))
        );

        let empty = RevealFixture::new(
            "rv-empty",
            "[endpoint]
password = \"\"
",
        );
        assert_eq!(reveal_endpoint_password(empty.arg()), Ok(None));

        let broken = RevealFixture::new(
            "rv-broken",
            "[endpoint
password = = \"leak\"
",
        );
        assert_eq!(
            reveal_endpoint_password(broken.arg()),
            Err("PROFILE_PARSE_FAILED".to_string())
        );

        let missing = user_data_dir().join("reveal-tests-missing-profile.toml");
        let err = reveal_endpoint_password(missing.to_string_lossy().to_string()).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "got: {err}");
        assert!(!err.contains("reveal-tests-missing"), "path leaked: {err}");
    }

    #[test]
    fn reveal_endpoint_password_refuses_a_path_outside_the_data_root() {
        let outside =
            std::env::temp_dir().join(format!("tt_reveal_outside_{}.toml", std::process::id()));
        std::fs::write(
            &outside,
            "[endpoint]
password = \"nope\"
",
        )
        .unwrap();
        let result = reveal_endpoint_password(outside.to_string_lossy().to_string());
        let _ = std::fs::remove_file(&outside);
        let err = result.expect_err("a path outside the data root must be refused");
        assert!(!err.contains("nope"), "got: {err}");
    }

    /// Store entry of a test profile, removed when the test ends (also on a panic). While it lives,
    /// the profile's folder is the data root of this thread: only a profile directly in the data
    /// root has a stored password (E-08).
    struct StoredVpnPassword(std::path::PathBuf);

    impl StoredVpnPassword {
        fn new(profile: &std::path::Path) -> Self {
            crate::profile_store::set_profile_root_for_test(
                profile.parent().map(std::path::Path::to_path_buf),
            );
            let guard = Self(profile.to_path_buf());
            guard.clear();
            guard
        }

        fn put(&self, value: &str) {
            crate::secret_store::put_verified(
                crate::secret_store::SecretKind::VpnPassword,
                &crate::profile_store::vpn_secret_key(&self.0),
                value,
            )
            .expect("the test store must accept the value");
        }

        fn clear(&self) {
            crate::profile_store::drop_stored_for_test(&self.0);
        }
    }

    impl Drop for StoredVpnPassword {
        fn drop(&mut self) {
            self.clear();
            crate::profile_store::set_profile_root_for_test(None);
        }
    }

    const NO_PASSWORD_TEXT: &str = "[endpoint]
hostname = \"h.example\"
username = \"u\"
";

    #[test]
    fn reveal_returns_a_password_that_lives_only_in_the_store() {
        let fixture = RevealFixture::new("rv-store-only", NO_PASSWORD_TEXT);
        let stored = StoredVpnPassword::new(&fixture.0);
        assert_eq!(reveal_endpoint_password(fixture.arg()), Ok(None));
        stored.put("only-in-store");
        assert_eq!(
            reveal_endpoint_password(fixture.arg()),
            Ok(Some("only-in-store".to_string()))
        );
    }

    #[test]
    fn endpoint_password_problem_names_the_reason_without_returning_the_password() {
        let fixture = RevealFixture::new("pm-store", NO_PASSWORD_TEXT);
        let stored = StoredVpnPassword::new(&fixture.0);
        assert_eq!(
            endpoint_password_problem(fixture.arg()),
            Ok(Some("profile-password-missing"))
        );
        stored.put("present");
        assert_eq!(endpoint_password_problem(fixture.arg()), Ok(None));
        // SEC-BIND-01: the read above bound the password to the server of the file.
        let mut doc: toml_edit::DocumentMut = NO_PASSWORD_TEXT.parse().unwrap();
        doc["endpoint"]["hostname"] = toml_edit::value("other.example.test");
        std::fs::write(&fixture.0, doc.to_string()).unwrap();
        assert_eq!(
            endpoint_password_problem(fixture.arg()),
            Ok(Some("profile-endpoint-changed"))
        );

        let in_file = RevealFixture::new(
            "pm-file",
            "[endpoint]
hostname = \"h.example\"
password = \"in-file\"
",
        );
        let _no_entry = StoredVpnPassword::new(&in_file.0);
        assert_eq!(endpoint_password_problem(in_file.arg()), Ok(None));
    }

    #[test]
    fn endpoint_password_problem_refuses_a_path_outside_the_data_root() {
        let outside =
            std::env::temp_dir().join(format!("tt_pm_outside_{}.toml", std::process::id()));
        std::fs::write(
            &outside,
            "[endpoint]
password = \"nope\"
",
        )
        .unwrap();
        let result = endpoint_password_problem(outside.to_string_lossy().to_string());
        let _ = std::fs::remove_file(&outside);
        let err = result.expect_err("a path outside the data root must be refused");
        assert!(!err.contains("nope"), "got: {err}");
        assert!(
            err.contains("outside the application data directory"),
            "the refusal must come from validate_app_path, got: {err}"
        );
    }

    #[test]
    fn endpoint_password_problem_errors_are_stable_codes() {
        let broken = RevealFixture::new(
            "pm-broken",
            "[endpoint
password = = \"leak\"
",
        );
        assert_eq!(
            endpoint_password_problem(broken.arg()),
            Err("PROFILE_PARSE_FAILED".to_string())
        );
        let missing = user_data_dir().join("pm-tests-missing-profile.toml");
        let err = endpoint_password_problem(missing.to_string_lossy().to_string()).unwrap_err();
        assert!(err.starts_with("PROFILE_READ_FAILED|"), "got: {err}");
        assert!(!err.contains("pm-tests-missing"), "path leaked: {err}");
    }

    /// The text of `fn <name>` from its signature to its closing brace at column zero. Line
    /// endings are normalised first: a checkout with `core.autocrlf=true` ends every line in
    /// `\r\n`, where a `"\n}\n"` search never finds the function end.
    fn fn_body(src: &str, signature: &str) -> String {
        let src = src.replace("\r\n", "\n");
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} not found"));
        let rest = &src[start..];
        let end = rest.find("\n}\n").expect("function end");
        rest[..end].to_string()
    }

    #[test]
    fn fn_body_finds_the_function_end_in_a_crlf_source() {
        let src =
            "pub fn target() {\r\n    body();\r\n}\r\n\r\nfn after() {\r\n    log_app();\r\n}\r\n";
        let body = fn_body(src, "pub fn target");
        assert!(body.contains("body();"), "got: {body:?}");
        assert!(
            !body.contains("log_app("),
            "the body ran past its end: {body:?}"
        );
    }

    // ── The view payload carries no password; a save never wipes it (F1, Pitfall 5) ────

    const PASSWORD_PROFILE: &str = r#"loglevel = "info"
vpn_mode = "general"
killswitch_allow_ports = [67, 68]

[endpoint]
hostname = "h.example.com"
addresses = ["h.example.com:443"]
username = "u"
password = "p@ss"
upstream_protocol = "http2"

[listener.tun]
mtu_size = 1280
included_routes = ["0.0.0.0/0"]
excluded_routes = []
"#;

    #[test]
    fn strip_endpoint_password_removes_only_that_key() {
        let mut v = serde_json::json!({
            "endpoint": {"hostname": "h.example.com", "password": "x", "username": "u"},
            "vpn_mode": "general"
        });
        strip_endpoint_password(&mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "endpoint": {"hostname": "h.example.com", "username": "u"},
                "vpn_mode": "general"
            })
        );

        let mut no_password = serde_json::json!({"endpoint": {"hostname": "h"}});
        let before = no_password.clone();
        strip_endpoint_password(&mut no_password);
        assert_eq!(no_password, before);

        let mut no_endpoint = serde_json::json!({"vpn_mode": "general"});
        let before = no_endpoint.clone();
        strip_endpoint_password(&mut no_endpoint);
        assert_eq!(no_endpoint, before);
    }

    #[test]
    fn read_client_config_no_longer_returns_the_password() {
        let fixture = RevealFixture::new("rcc-strip", PASSWORD_PROFILE);
        let v = read_client_config(fixture.arg()).expect("the profile must read");
        let endpoint = v.get("endpoint").and_then(|e| e.as_object()).unwrap();
        assert!(
            !endpoint.contains_key("password"),
            "D-15: the view data must not carry the password"
        );
        assert_eq!(endpoint["hostname"], "h.example.com");
        assert_eq!(endpoint["username"], "u");
        assert_eq!(endpoint["upstream_protocol"], "http2");
        assert!(endpoint.contains_key("addresses"));
        let text = v.to_string();
        assert!(!text.contains("p@ss"), "the value must not appear anywhere");
        let tun = &v["listener"]["tun"];
        assert_eq!(tun["mtu_size"], 1280);
        assert!(tun["included_routes"].is_array());
    }

    #[test]
    fn save_without_a_password_key_keeps_the_stored_password() {
        let config =
            serde_json::json!({"endpoint": {"hostname": "h.example.com", "username": "u2"}});
        let out = apply_config_edit(PASSWORD_PROFILE, &config).unwrap();
        assert!(out.contains("password = \"p@ss\""), "password lost:\n{out}");
        assert!(out.contains("username = \"u2\""));
    }

    #[test]
    fn save_with_an_empty_password_keeps_the_stored_password() {
        let config = serde_json::json!({"endpoint": {"hostname": "h.example.com", "password": ""}});
        let out = apply_config_edit(PASSWORD_PROFILE, &config).unwrap();
        assert!(
            out.contains("password = \"p@ss\""),
            "password wiped:\n{out}"
        );
    }

    #[test]
    fn save_with_a_non_empty_password_still_writes_it() {
        let config =
            serde_json::json!({"endpoint": {"hostname": "h.example.com", "password": "new-pw"}});
        let out = apply_config_edit(PASSWORD_PROFILE, &config).unwrap();
        assert!(out.contains("password = \"new-pw\""), "not written:\n{out}");
        assert!(!out.contains("p@ss"));
    }

    /// D-29 / F9: the helper and the command never log, so the password cannot reach a log line.
    #[test]
    fn password_reveal_has_no_log_call_d29() {
        let sources = [
            (
                include_str!("../profile_store.rs"),
                "pub fn read_endpoint_password",
            ),
            (include_str!("config.rs"), "pub fn reveal_endpoint_password"),
            (
                include_str!("config.rs"),
                "pub fn endpoint_password_problem",
            ),
        ];
        for (src, signature) in sources {
            let body = fn_body(src, signature);
            for call in ["log_app(", "eprintln!(", "println!(", "emit_log("] {
                assert!(
                    !body.contains(call),
                    "D-29: {signature} must not call {call}"
                );
            }
        }
    }

    #[test]
    fn test_validate_minimal_config() {
        let toml = r#"
loglevel = "debug"
vpn_mode = "proxy"
killswitch_enabled = false
"#;
        let config = ClientConfig::validate(toml).unwrap();
        assert_eq!(config.loglevel, "debug");
        assert_eq!(config.vpn_mode, "proxy");
        assert!(!config.killswitch_enabled);
    }

    #[test]
    fn test_validate_invalid_toml() {
        let result = ClientConfig::validate("this is not TOML {{{");
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_defaults() {
        // Empty string parses as empty TOML table — all fields get defaults
        let config = ClientConfig::validate("").unwrap();
        assert_eq!(config.loglevel, "info");
        assert_eq!(config.vpn_mode, "general");
        assert!(!config.killswitch_enabled);
        assert!(config.post_quantum_group_enabled);
    }

    /// The window and the core agree on every way a profile can state Kill Switch, the missing key
    /// included: an imported profile without it runs without Kill Switch, so it must not read as on.
    #[test]
    fn the_window_reads_kill_switch_as_the_core_does() {
        for (line, on) in [
            ("", false),
            ("killswitch_enabled = false\n", false),
            ("killswitch_enabled = true\n", true),
        ] {
            let text = format!(
                "vpn_mode = \"general\"\n{line}killswitch_allow_ports = [67, 68]\n\n\
                 [endpoint]\nhostname = \"h\"\n"
            );
            let profile = RevealFixture::new("rcc-kill-switch", &text);
            let shown = read_client_config(profile.arg()).expect("the profile must read");
            assert_eq!(
                shown["killswitch_enabled"],
                serde_json::json!(on),
                "{line:?}"
            );
            assert_eq!(
                saved_profile_killswitch(&profile.arg()),
                Some(on),
                "{line:?}"
            );
        }
    }

    #[test]
    fn test_validate_preserves_unknown_keys() {
        let toml = r#"
loglevel = "info"
vpn_mode = "general"
killswitch_enabled = true
some_future_key = "value"
"#;
        let config = ClientConfig::validate(toml).unwrap();
        assert!(config.extra.contains_key("some_future_key"));
        assert_eq!(
            config.extra["some_future_key"],
            toml::Value::String("value".to_string())
        );
    }

    #[test]
    fn test_default_has_dhcp_ports() {
        let config = ClientConfig::default();
        assert!(config.killswitch_allow_ports.contains(&67));
        assert!(config.killswitch_allow_ports.contains(&68));
    }

    #[test]
    fn test_ensure_dhcp_ports_adds_missing() {
        let mut config = ClientConfig::default();
        config.killswitch_allow_ports.clear();
        assert!(!config.killswitch_allow_ports.contains(&67));
        config.ensure_dhcp_ports();
        assert!(config.killswitch_allow_ports.contains(&67));
        assert!(config.killswitch_allow_ports.contains(&68));
    }

    #[test]
    fn test_ensure_dhcp_ports_idempotent() {
        let mut config = ClientConfig::default();
        config.ensure_dhcp_ports();
        let len = config.killswitch_allow_ports.len();
        config.ensure_dhcp_ports(); // call again
        assert_eq!(config.killswitch_allow_ports.len(), len); // no duplicates
    }

    #[tokio::test]
    async fn write_string_to_path_creates_file() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("tt_test_write_{}.txt", std::process::id()));
        let content = "hello from write_string_to_path\nline2";
        write_string_to_path(content.to_string(), path.to_string_lossy().to_string())
            .await
            .expect("write should succeed");
        assert!(path.exists(), "file should exist after write");
        let read_back = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read_back, content);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn write_string_to_path_overwrites_existing() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("tt_test_overwrite_{}.txt", std::process::id()));
        std::fs::write(&path, "old content").unwrap();
        write_string_to_path(
            "new content".to_string(),
            path.to_string_lossy().to_string(),
        )
        .await
        .expect("overwrite should succeed");
        let read_back = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read_back, "new content");
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn security_export_write_rejects_hardlink_without_truncating_target() {
        let dir = ExportTestDir::new();
        let original = dir.path().join("original.txt");
        let destination = dir.path().join("linked.txt");
        std::fs::write(&original, "preserve original").unwrap();
        std::fs::hard_link(&original, &destination).unwrap();
        let error =
            write_string_to_path("replacement".into(), destination.to_string_lossy().into())
                .await
                .unwrap_err();
        assert!(error.contains("destination is a file link"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "preserve original"
        );
    }

    #[cfg(windows)]
    #[test]
    fn security_export_copy_rejects_hardlink_without_truncating_target() {
        let dir = ExportTestDir::new();
        let source = dir.path().join("source.toml");
        let original = dir.path().join("original.toml");
        let destination = dir.path().join("linked.toml");
        std::fs::write(&source, "new export").unwrap();
        std::fs::write(&original, "preserve original").unwrap();
        std::fs::hard_link(&original, &destination).unwrap();
        let error = copy_file(
            source.to_string_lossy().into(),
            destination.to_string_lossy().into(),
        )
        .unwrap_err();
        assert!(error.contains("destination is a file link"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "preserve original"
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "new export");
    }

    #[test]
    fn security_export_copy_to_itself_keeps_the_profile_intact() {
        let dir = ExportTestDir::new();
        let path = dir.path().join("profile.toml");
        std::fs::write(&path, "preserve profile").unwrap();
        let error =
            copy_file(path.to_string_lossy().into(), path.to_string_lossy().into()).unwrap_err();
        assert!(error.contains("same file"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "preserve profile");
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "Requires Windows symlink rights; run explicitly in filesystem security checks"]
    async fn security_export_leaf_symlink_never_changes_the_target() {
        let dir = ExportTestDir::new();
        let source = dir.path().join("source.toml");
        let target = dir.path().join("protected.toml");
        let link = dir.path().join("decoy.toml");
        std::fs::write(&source, "exported profile").unwrap();
        std::fs::write(&target, "preserve target").unwrap();
        std::os::windows::fs::symlink_file(&target, &link).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let error = write_string_to_path("replacement".into(), link.to_string_lossy().into())
            .await
            .unwrap_err();
        assert!(error.contains("destination is a file link"), "{error}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "preserve target");
        let error = copy_file(
            source.to_string_lossy().into(),
            link.to_string_lossy().into(),
        )
        .unwrap_err();
        assert!(error.contains("destination is a file link"), "{error}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "preserve target");
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "exported profile"
        );
    }

    // ── FLOW-01 / D-04: `copy_file` end to end, on the shape the UI really uses ──────
    //
    // These call the REAL command function, not the validator in isolation. The Phase-19
    // download bug survived precisely because nothing exercised `copy_file` end to end:
    // `fetch_server_config(stageToTemp: true)` staged into `std::env::temp_dir()` (a deliberate
    // Phase-19 UAT fix; the protected staging folder since 38-11, E-08) while the source
    // check confined to `user_data_dir()` only — so the app rejected the very file it
    // had just written, and «Скачать конфиг» saved nothing.

    /// The happy path of «Панель управления» → Пользователи → «Скачать конфиг»: a config
    /// staged in the OS temp dir copies to the destination the user picked in Save-As, and
    /// the bytes survive intact.
    #[test]
    fn copy_file_accepts_a_temp_staged_source() {
        // The copy source is staged exactly where the app stages it — the OS temp dir.
        let temp_copy_root = std::env::temp_dir();
        // `std::process::id()` in the name: the house pattern in this module — parallel test
        // binaries share one temp dir and would otherwise collide on a fixed name.
        let src = temp_copy_root.join(format!("tt_test_copy_src_{}.toml", std::process::id()));
        let dst = temp_copy_root.join(format!("tt_test_copy_dst_{}.toml", std::process::id()));
        let content = "loglevel = \"info\"\nvpn_mode = \"general\"\n";
        std::fs::write(&src, content).expect("staging the source must succeed");

        let result = copy_file(
            src.to_string_lossy().to_string(),
            dst.to_string_lossy().to_string(),
        );
        let copied = std::fs::read_to_string(&dst).ok();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        result.expect("a source staged in the OS temp dir must be an allowed copy source");
        assert_eq!(
            copied.as_deref(),
            Some(content),
            "the destination must hold the exact bytes of the staged source"
        );
    }

    /// The OTHER door onto the same command: the wizard's Save-As
    /// (`components/wizard/useWizardState.ts:1675`) hands `copy_file` an APP-DIR source. Adding
    /// the temp root must not cost the data-dir root — this is the no-regression guard for it.
    /// Under `cargo test --lib` `user_data_dir()` resolves to a per-process temp sandbox
    /// (D-03 C), which is writable.
    #[test]
    fn copy_file_still_accepts_an_app_dir_source() {
        let dir = user_data_dir();
        let src = dir.join(format!("tt_test_copy_appdir_{}.toml", std::process::id()));
        let dst = std::env::temp_dir().join(format!(
            "tt_test_copy_appdir_dst_{}.toml",
            std::process::id()
        ));
        let content = "loglevel = \"warn\"\n";
        std::fs::write(&src, content).expect("staging in the app dir must succeed");

        let result = copy_file(
            src.to_string_lossy().to_string(),
            dst.to_string_lossy().to_string(),
        );
        let copied = std::fs::read_to_string(&dst).ok();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        result.expect("a source inside user_data_dir must remain an allowed copy source");
        assert_eq!(copied.as_deref(), Some(content));
    }

    /// E-14: the wizard's Save-As copies the LIVE profile, whose password may live only in the
    /// protected store; the copy must still connect, so the store value is written into it.
    #[test]
    fn copy_file_of_a_data_root_profile_carries_the_stored_password() {
        let src = user_data_dir().join(format!("tt_test_copy_store_{}.toml", std::process::id()));
        let dst = std::env::temp_dir().join(format!(
            "tt_test_copy_store_dst_{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &src,
            "# mine\n[endpoint]\nhostname = \"h.example\"\nusername = \"u\"\n",
        )
        .expect("staging in the app dir must succeed");
        let stored = StoredVpnPassword::new(&src);
        stored.put("store-only-pass");

        let result = copy_file(
            src.to_string_lossy().to_string(),
            dst.to_string_lossy().to_string(),
        );
        let copied = std::fs::read_to_string(&dst).ok();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        result.expect("a data-root profile must copy");
        let copied = copied.expect("the destination must exist");
        let doc: toml_edit::DocumentMut = copied.parse().expect("the copy must be valid TOML");
        assert_eq!(
            doc["endpoint"]["password"].as_str(),
            Some("store-only-pass"),
            "the copy must carry the password:\n{copied}"
        );
        assert!(copied.contains("# mine"), "comment lost:\n{copied}");
    }

    /// E-08: a staged export (temp root) already carries its password and is copied byte for byte,
    /// even when a store entry exists under the same file name.
    #[test]
    fn copy_file_of_a_staged_export_stays_a_byte_copy() {
        let src =
            std::env::temp_dir().join(format!("tt_test_copy_staged_{}.toml", std::process::id()));
        let dst = std::env::temp_dir().join(format!(
            "tt_test_copy_staged_dst_{}.toml",
            std::process::id()
        ));
        let content = "[endpoint]\nhostname = \"h.example\"\n";
        std::fs::write(&src, content).expect("staging must succeed");
        let stored = StoredVpnPassword::new(&src);
        stored.put("must-not-appear");

        let result = copy_file(
            src.to_string_lossy().to_string(),
            dst.to_string_lossy().to_string(),
        );
        let copied = std::fs::read_to_string(&dst).ok();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        result.expect("a staged source must copy");
        assert_eq!(copied.as_deref(), Some(content));
    }

    /// The negative half of D-04: a real, existing file outside BOTH allowed roots is refused
    /// with the stable outside-roots code, and nothing lands at the destination. Asserting the
    /// specific code (not merely `is_err()`) is what keeps this honest — any future rejection
    /// reason would false-green a bare `is_err()`.
    #[test]
    fn copy_file_rejects_a_source_outside_both_allowed_roots() {
        // Read %SystemRoot% from the environment rather than hardcoding a drive letter — the
        // Windows install is not always on C:. Falls back to a POSIX path that is likewise
        // outside both roots when the variable is absent.
        let outside = std::env::var("SystemRoot")
            .map(|root| {
                std::path::PathBuf::from(root)
                    .join("System32")
                    .join("drivers")
                    .join("etc")
                    .join("hosts")
            })
            .unwrap_or_else(|_| std::path::PathBuf::from("/etc/hosts"));
        let dst =
            std::env::temp_dir().join(format!("tt_test_copy_denied_{}.toml", std::process::id()));

        let err = copy_file(
            outside.to_string_lossy().to_string(),
            dst.to_string_lossy().to_string(),
        )
        .expect_err("a source outside the app data dir and the OS temp dir must be refused");
        let leaked = dst.exists();
        let _ = std::fs::remove_file(&dst);

        assert!(
            err.starts_with("COPY_SOURCE_OUTSIDE_ROOTS"),
            "the rejection must carry the stable outside-roots code (25-02 localizes by code, \
             never by English prose — D-05), got: {err}"
        );
        assert!(
            !leaked,
            "a refused source must not produce a destination file"
        );
    }

    /// The app reads no list of sites out of a profile. Kept as it is, «only these sites» would
    /// send nothing through the VPN from the first start on, under «Подключено».
    #[test]
    fn a_profile_for_chosen_sites_is_taken_over_in_the_ordinary_mode() {
        let tail = "\n[endpoint]\nhostname = \"vpn.example.com\"\nusername = \"u\"\n\n\
                    [listener.tun]\nincluded_routes = [\"0.0.0.0/0\"]\n";
        for (head, changed, told) in [
            (
                "vpn_mode = \"selective\"\nexclusions = [\"example.org\"]\n",
                true,
                true,
            ),
            ("vpn_mode = \"selective\"\n", true, true),
            (
                "vpn_mode = \"general\"\nexclusions = [\"example.org\"]\n",
                false,
                true,
            ),
            ("vpn_mode = \"general\"\nexclusions = []\n", false, false),
            ("# mine\n", false, false),
        ] {
            let taken = take_over(&format!("{head}{tail}"));
            assert_eq!(taken.sites_left_out, told, "{head}");
            assert_eq!(taken.text.is_some(), changed, "{head}");
            if let Some(text) = taken.text {
                assert!(text.contains("vpn_mode = \"general\""), "{text}");
                assert!(text.ends_with(tail), "the rest stays: {text}");
            }
        }
        let broken = take_over("not = = toml");
        assert!(broken.text.is_none() && !broken.sites_left_out);

        // Both ways a file comes in end there.
        let fx = ImportFixture::new();
        let source = format!("vpn_mode = \"selective\"\nexclusions = [\"example.org\"]\n{tail}");
        let picked = fx.source("sites.toml", &source);
        let copied = copy_config_to_app_dir_in(&fx.app_dir, &picked).unwrap();
        let (imported, _) =
            crate::commands::manifest::import_config_under_lock(&fx.app_dir, &source, None)
                .unwrap();
        for path in [copied, imported] {
            let stored = std::fs::read_to_string(&path).unwrap();
            assert!(stored.contains("vpn_mode = \"general\""), "{stored}");
        }
    }

    #[test]
    fn a_saved_copy_names_no_file_of_this_app() {
        let text = "# mine\nvpn_mode = \"selective\"\nexclusions = []\n\
                    exclusions_file = \"C:/Users/someone/app/resolved/exclusions.txt\"\n\
                    process_proxy_file = \"C:/Users/someone/app/resolved/proxy.txt\"\n\
                    routing_policy_version = 1\nkillswitch_enabled = true\n\n\
                    [endpoint]\nhostname = \"vpn.example.com\"\npassword = \"pw\"\n";
        let copy = without_own_rule_files(text);
        assert!(!copy.contains("someone"), "{copy}");
        assert!(!copy.contains("routing_policy_version"), "{copy}");
        assert!(copy.contains("vpn_mode = \"general\""), "{copy}");
        for kept in ["# mine", "killswitch_enabled = true", "password = \"pw\""] {
            assert!(copy.contains(kept), "{kept}: {copy}");
        }
        // A list inside the file itself still means what it says.
        let own = text.replace("exclusions = []", "exclusions = [\"example.org\"]");
        assert!(without_own_rule_files(&own).contains("vpn_mode = \"selective\""));
        assert_eq!(without_own_rule_files("not = = toml"), "not = = toml");
    }

    #[test]
    fn test_round_trip() {
        let toml_input = r#"
loglevel = "warn"
vpn_mode = "proxy"
killswitch_enabled = false
killswitch_allow_ports = [80, 443, 67, 68]
post_quantum_group_enabled = false
custom_field = 42
"#;
        let config1 = ClientConfig::validate(toml_input).unwrap();
        let serialized = toml::to_string_pretty(&config1).unwrap();
        let config2 = ClientConfig::validate(&serialized).unwrap();

        assert_eq!(config1.loglevel, config2.loglevel);
        assert_eq!(config1.vpn_mode, config2.vpn_mode);
        assert_eq!(config1.killswitch_enabled, config2.killswitch_enabled);
        assert_eq!(
            config1.killswitch_allow_ports,
            config2.killswitch_allow_ports
        );
        assert_eq!(
            config1.post_quantum_group_enabled,
            config2.post_quantum_group_enabled
        );
        assert!(config2.extra.contains_key("custom_field"));
    }

    // ── apply_config_edit: non-destructive save (config-mangling fix) ──────────

    /// IN-58: clearing «Имя конфига» sends endpoint.name = "" — apply_config_edit must STRIP the
    /// empty key (not write `name = ""`) so the file-derived name is empty and the card falls back
    /// to the username. The rest of the config is preserved.
    #[test]
    fn apply_edit_empty_name_clears_endpoint_name() {
        let existing = r#"loglevel = "info"
vpn_mode = "general"
killswitch_enabled = true
killswitch_allow_ports = [67, 68]

[endpoint]
hostname = "h.win"
addresses = ["h.win:443"]
username = "gold-fish"
password = "secret"
name = "OldName"
"#;
        let config = serde_json::json!({
            "endpoint": {
                "hostname": "h.win",
                "addresses": ["h.win:443"],
                "username": "gold-fish",
                "password": "secret",
                "name": ""
            }
        });
        let out = apply_config_edit(existing, &config).unwrap();
        let parsed: toml::Value = toml::from_str(&out).unwrap();
        let ep = parsed.get("endpoint").and_then(|e| e.as_table()).unwrap();
        assert!(
            ep.get("name").is_none(),
            "endpoint.name must be cleared:\n{out}"
        );
        assert_eq!(
            ep.get("username").and_then(|v| v.as_str()),
            Some("gold-fish"),
            "other endpoint fields preserved:\n{out}"
        );
    }

    /// The headline bug: editing a field (e.g. the display name) must NOT drop the
    /// [listener.tun] routing block the editor doesn't echo back. Losing included_routes left
    /// the tunnel with no routes → "connects but no traffic".
    #[test]
    fn apply_edit_preserves_listener_tun_routes_and_comments() {
        let existing = r#"# top comment kept
loglevel = "info"
vpn_mode = "general"
killswitch_enabled = true
killswitch_allow_ports = [67, 68]

[endpoint]
hostname = "h.win"
addresses = ["h.win:443"]
username = "gold-fish"
password = "secret"
name = "OldName"

[listener.tun]
mtu_size = 1280
change_system_dns = true
included_routes = ["0.0.0.0/0"]
excluded_routes = []
"#;
        // Editor echoes back only what it knows — note listener.tun has ONLY change_system_dns.
        let config = serde_json::json!({
            "loglevel": "info",
            "vpn_mode": "general",
            "killswitch_enabled": true,
            "killswitch_allow_ports": [67, 68],
            "endpoint": {
                "hostname": "h.win",
                "addresses": ["h.win:443"],
                "username": "gold-fish",
                "password": "secret",
                "name": "NewName"
            },
            "listener": { "tun": { "change_system_dns": true } }
        });
        let out = apply_config_edit(existing, &config).unwrap();
        // Routes / mtu survive even though the payload omitted them.
        assert!(
            out.contains("included_routes"),
            "included_routes lost:\n{out}"
        );
        assert!(out.contains("mtu_size = 1280"), "mtu_size lost:\n{out}");
        assert!(
            out.contains("excluded_routes"),
            "excluded_routes lost:\n{out}"
        );
        // The edit is applied and the comment is preserved.
        assert!(
            out.contains("name = \"NewName\""),
            "name not applied:\n{out}"
        );
        assert!(out.contains("# top comment kept"), "comment lost:\n{out}");
        // The password round-trips.
        assert!(
            out.contains("password = \"secret\""),
            "password lost:\n{out}"
        );
    }

    #[test]
    fn apply_edit_synthesizes_tun_with_upstream_mtu_default() {
        let existing = "[endpoint]\nhostname = \"vpn.example.com\"\n";
        let config = serde_json::json!({ "endpoint": { "name": "Renamed" } });

        let out = apply_config_edit(existing, &config).unwrap();
        let parsed: toml::Value = toml::from_str(&out).unwrap();

        assert_eq!(
            parsed["listener"]["tun"]["mtu_size"].as_integer(),
            Some(1350)
        );
        assert_eq!(
            parsed["endpoint"]["hostname"].as_str(),
            Some("vpn.example.com")
        );
    }

    #[test]
    fn default_tun_table_captures_ipv6_and_preserves_local_control() {
        let tun = default_tun_table();
        let included: Vec<_> = tun["included_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|route| route.as_str().unwrap())
            .collect();
        let excluded: Vec<_> = tun["excluded_routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|route| route.as_str().unwrap())
            .collect();
        assert_eq!(included, ["0.0.0.0/0", "::/1", "8000::/1"]); // pii-gate-allow: Required IPv6 half-space route, not a server address.
        assert_eq!(excluded, ["::1/128", "fe80::/10", "ff00::/8", "fc00::/7"]);
    }

    /// CONN-03 with Kill Switch on: the core adds no IPv6 entry of its own for a profile that
    /// already has them, so the wizard template and the synthesized listener must both carry the
    /// halves and the four local exclusions the session override mirrors for legacy profiles.
    #[test]
    fn app_profile_templates_carry_the_ipv6_routes_and_local_exclusions() {
        use crate::session_override::{IPV6_LOCAL_EXCLUDED, IPV6_TUNNEL_INCLUDED};
        let wizard = crate::ssh::build_client_config("hostname = \"vpn.example.com\"", "test");
        let parsed: toml_edit::DocumentMut = wizard.parse().unwrap();
        let strings = |item: &toml_edit::Item| -> Vec<String> {
            item.as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let wizard_included = strings(&parsed["listener"]["tun"]["included_routes"]);
        let wizard_excluded = strings(&parsed["listener"]["tun"]["excluded_routes"]);
        let tun = default_tun_table();
        let synthesized_included = strings(&tun["included_routes"]);
        let synthesized_excluded = strings(&tun["excluded_routes"]);
        for included in [&wizard_included, &synthesized_included] {
            for route in IPV6_TUNNEL_INCLUDED {
                assert!(
                    included.iter().any(|r| r == route),
                    "{route} missing from included_routes"
                );
            }
        }
        for excluded in [&wizard_excluded, &synthesized_excluded] {
            for route in IPV6_LOCAL_EXCLUDED {
                assert!(
                    excluded.iter().any(|r| r == route),
                    "{route} missing from excluded_routes"
                );
            }
        }
    }

    #[test]
    fn config_edit_preserves_existing_route_scopes_without_ipv6_migration() {
        for included in [
            "[]",
            "[\"0.0.0.0/0\"]",
            "[\"192.0.2.0/24\"]",
            "[\"0.0.0.0/0\", \"2001:db8::/32\"]",
        ] {
            let existing = format!(
                "[endpoint]\nhostname = \"vpn.example.com\"\nname = \"Old\"\n\
                 [listener.tun]\nmtu_size = 1280\nincluded_routes = {included}\n\
                 excluded_routes = [\"2001:db8:1::/48\", \"192.0.2.1/32\"]\n"
            );
            let before: toml::Value = toml::from_str(&existing).unwrap();
            let out = apply_config_edit(
                &existing,
                &serde_json::json!({ "endpoint": { "name": "Renamed" } }),
            )
            .unwrap();
            let after: toml::Value = toml::from_str(&out).unwrap();
            assert_eq!(after["listener"]["tun"], before["listener"]["tun"]);
            assert!(normalize_config_socks_to_tun(&existing).is_none());
        }
    }

    #[test]
    fn apply_edit_preserves_explicit_and_omitted_tun_mtu() {
        for mtu in [Some(1280), Some(1350), Some(1400), None] {
            let mtu_line = mtu
                .map(|value| format!("mtu_size = {value}\n"))
                .unwrap_or_default();
            let existing = format!(
                "[endpoint]\nhostname = \"vpn.example.com\"\nname = \"Old\"\n\
                 [listener.tun]\n{mtu_line}change_system_dns = true\n\
                 included_routes = [\"0.0.0.0/0\"]\n"
            );
            let config = serde_json::json!({
                "endpoint": { "name": "Renamed" },
                "listener": { "tun": { "change_system_dns": false } }
            });

            let out = apply_config_edit(&existing, &config).unwrap();
            let parsed: toml::Value = toml::from_str(&out).unwrap();
            let tun = parsed["listener"]["tun"].as_table().unwrap();

            assert_eq!(
                tun.get("mtu_size").and_then(|value| value.as_integer()),
                mtu
            );
            assert_eq!(tun["change_system_dns"].as_bool(), Some(false));
            assert_eq!(parsed["endpoint"]["name"].as_str(), Some("Renamed"));
            assert!(
                normalize_config_socks_to_tun(&existing).is_none(),
                "existing TUN config must not be rewritten"
            );
        }
    }

    #[test]
    fn normalize_preserves_explicit_and_omitted_tun_mtu() {
        for mtu in [Some(1280), Some(1350), Some(1400), None] {
            let mtu_line = mtu
                .map(|value| format!("mtu_size = {value}\n"))
                .unwrap_or_default();
            let existing = format!(
                "[listener.tun]\n{mtu_line}change_system_dns = true\n\
                 [listener.socks]\naddress = \"127.0.0.1:1080\"\n"
            );

            let out = normalize_config_socks_to_tun(&existing)
                .expect("legacy SOCKS block must be removed");
            let parsed: toml::Value = toml::from_str(&out).unwrap();
            let listener = parsed["listener"].as_table().unwrap();
            let tun = listener["tun"].as_table().unwrap();

            assert_eq!(
                tun.get("mtu_size").and_then(|value| value.as_integer()),
                mtu
            );
            assert!(!listener.contains_key("socks"));
        }
    }

    /// SOCKS5 client mode was removed — an incoming `[listener.socks]` payload is stripped on save
    /// and the `[listener.tun]` listener is preserved. No socks block can ever be written.
    #[test]
    fn apply_edit_forces_tun_strips_incoming_socks() {
        let existing = r#"
[endpoint]
hostname = "h.win"
name = "S"

[listener.tun]
mtu_size = 1280
included_routes = ["0.0.0.0/0"]
"#;
        let config = serde_json::json!({
            "endpoint": { "hostname": "h.win", "name": "S" },
            "listener": { "socks": { "address": "127.0.0.1:1080", "username": "u", "password": "p" } }
        });
        let out = apply_config_edit(existing, &config).unwrap();
        assert!(
            !out.contains("[listener.socks]"),
            "socks block written:\n{out}"
        );
        assert!(
            !out.contains("127.0.0.1:1080"),
            "socks address leaked:\n{out}"
        );
        assert!(
            out.contains("[listener.tun]"),
            "tun listener missing:\n{out}"
        );
    }

    /// A legacy SOCKS-only config normalizes to a full-tunnel TUN listener, preserving every other
    /// section (endpoint + credentials) verbatim.
    #[test]
    fn normalize_socks_only_config_becomes_full_tunnel() {
        let socks = r#"
[endpoint]
hostname = "h.win"
username = "alice"
password = "secret"

[listener.socks]
address = "127.0.0.1:1080"
"#;
        let out = normalize_config_socks_to_tun(socks).expect("socks config should be rewritten");
        let parsed: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(
            parsed["listener"]["tun"]["mtu_size"].as_integer(),
            Some(1350)
        );
        assert!(
            !out.contains("[listener.socks]"),
            "socks block survived:\n{out}"
        );
        assert!(
            out.contains("[listener.tun]"),
            "tun listener missing:\n{out}"
        );
        assert!(
            out.contains("0.0.0.0/0"),
            "full-tunnel route missing:\n{out}"
        );
        assert!(
            out.contains("hostname = \"h.win\""),
            "endpoint lost:\n{out}"
        );
        assert!(
            out.contains("username = \"alice\""),
            "credentials lost:\n{out}"
        );
        assert!(
            out.contains("password = \"secret\""),
            "credentials lost:\n{out}"
        );
    }

    /// The core reads tables that are written inline as well.
    #[test]
    fn a_proxy_that_is_written_inline_is_seen_too() {
        let endpoint = "endpoint = { hostname = \"one.example\", username = \"alice\" }\n";
        for (listener, mtu) in [
            ("{ socks = { address = \"127.0.0.1:1080\" } }", 1350),
            (
                "{ tun = { mtu_size = 1400 }, socks = { address = \"127.0.0.1:1080\" } }",
                1400,
            ),
        ] {
            let text = format!("{endpoint}listener = {listener}\nvpn_mode = \"general\"\n");
            let out = normalize_config_socks_to_tun(&text).expect("a proxy");
            let parsed: toml::Value = toml::from_str(&out).unwrap();
            assert!(parsed["listener"].get("socks").is_none(), "{out}");
            assert_eq!(
                parsed["listener"]["tun"]["mtu_size"].as_integer(),
                Some(mtu)
            );
            assert_eq!(parsed["endpoint"]["username"].as_str(), Some("alice"));
            assert_eq!(parsed["vpn_mode"].as_str(), Some("general"), "{out}");
            assert!(normalize_config_socks_to_tun(&out).is_none(), "once");
        }
    }

    /// A save used to put an empty table in the place of one that is written inline.
    #[test]
    fn a_save_keeps_the_rest_of_a_table_that_is_written_inline() {
        let existing = "endpoint = { hostname = \"one.example\", custom_sni = \"front.example\" }\n\
                        listener = { tun = { mtu_size = 1400, included_routes = [\"0.0.0.0/0\"] } }\n";
        let payload = serde_json::json!({
            "endpoint": { "hostname": "two.example" },
            "listener": { "tun": { "mtu_size": 1300 } }
        });
        let out = apply_config_edit(existing, &payload).unwrap();
        let parsed: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(parsed["endpoint"]["hostname"].as_str(), Some("two.example"));
        assert_eq!(
            parsed["endpoint"]["custom_sni"].as_str(),
            Some("front.example")
        );
        let tun = &parsed["listener"]["tun"];
        assert_eq!(tun["mtu_size"].as_integer(), Some(1300));
        assert_eq!(tun["included_routes"].as_array().map(Vec::len), Some(1));
    }

    /// A TUN-only config is already normalized — normalize returns None (no rewrite / no churn).
    #[test]
    fn normalize_tun_only_config_is_noop() {
        let tun = r#"
[endpoint]
hostname = "h.win"
[listener.tun]
mtu_size = 1280
"#;
        assert!(normalize_config_socks_to_tun(tun).is_none());
    }

    /// Unparseable input is never rewritten (returns None — never touch a file we cannot read).
    #[test]
    fn normalize_unparseable_is_noop() {
        assert!(normalize_config_socks_to_tun("this is = not valid ][").is_none());
    }

    /// A config with BOTH listener blocks (a torn/legacy state) collapses to TUN only, keeping the
    /// existing tun fields.
    #[test]
    fn normalize_both_listeners_collapses_to_tun() {
        let both = r#"
[listener.tun]
mtu_size = 1400
[listener.socks]
address = "127.0.0.1:1080"
"#;
        let out = normalize_config_socks_to_tun(both).expect("has socks → rewritten");
        assert!(!out.contains("[listener.socks]"), "socks survived:\n{out}");
        assert!(
            out.contains("[listener.tun]"),
            "tun listener missing:\n{out}"
        );
        assert!(
            out.contains("mtu_size = 1400"),
            "existing tun fields must be kept:\n{out}"
        );
    }

    /// DHCP ports are ensured, not reset — a user's extra allow-ports survive a save.
    #[test]
    fn apply_edit_ensures_dhcp_ports_without_dropping_others() {
        let existing = r#"
killswitch_allow_ports = [80, 443, 67, 68]
[endpoint]
hostname = "h.win"
"#;
        // Payload does not send killswitch_allow_ports at all.
        let config = serde_json::json!({ "endpoint": { "hostname": "h.win" } });
        let out = apply_config_edit(existing, &config).unwrap();
        for needle in ["80", "443", "67", "68"] {
            assert!(out.contains(needle), "port {needle} lost:\n{out}");
        }
    }

    /// RoutingPanel-managed keys are never clobbered by a Settings/EditView save.
    #[test]
    fn apply_edit_keeps_routing_managed_keys() {
        let existing = r#"
vpn_mode = "general"
exclusions = ["example.com"]
exclusions_file = "C:/data/exclusions.txt"
[endpoint]
hostname = "h.win"
"#;
        // A hostile/stale payload tries to wipe the routing keys.
        let config = serde_json::json!({
            "vpn_mode": "proxy",
            "exclusions": [],
            "exclusions_file": "",
            "endpoint": { "hostname": "h.win" }
        });
        let out = apply_config_edit(existing, &config).unwrap();
        assert!(
            out.contains("vpn_mode = \"general\""),
            "vpn_mode clobbered:\n{out}"
        );
        assert!(out.contains("example.com"), "exclusions clobbered:\n{out}");
        assert!(
            out.contains("exclusions.txt"),
            "exclusions_file clobbered:\n{out}"
        );
    }

    // ── copy_config_to_app_dir_in (35-21, WR-01) ──────────────────────────────────────────────

    /// A private data folder inside the sandbox data root plus a separate source folder; both are
    /// removed on drop. Never the shared top level, so other tests that sweep it cannot see these.
    struct ImportFixture {
        app_dir: std::path::PathBuf,
        src_dir: std::path::PathBuf,
    }

    impl ImportFixture {
        fn new() -> Self {
            let id = uuid::Uuid::new_v4();
            let app_dir = user_data_dir().join(format!("import-tests-{id}"));
            let src_dir = std::env::temp_dir().join(format!("tt-import-src-{id}"));
            std::fs::create_dir_all(&app_dir).unwrap();
            std::fs::create_dir_all(&src_dir).unwrap();
            Self { app_dir, src_dir }
        }

        fn source(&self, name: &str, body: &str) -> String {
            let p = self.src_dir.join(name);
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().to_string()
        }
    }

    impl Drop for ImportFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.app_dir);
            let _ = std::fs::remove_dir_all(&self.src_dir);
        }
    }

    #[test]
    fn copy_into_the_data_folder_keeps_the_name_and_the_bytes() {
        let fx = ImportFixture::new();
        let src = fx.source(
            "work.toml",
            "a = 1
",
        );
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(std::path::Path::new(&dest), fx.app_dir.join("work.toml"));
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "a = 1
"
        );
    }

    #[test]
    fn a_picked_profile_for_a_local_proxy_is_kept_as_one_for_the_adapter() {
        let fx = ImportFixture::new();
        let src = fx.source(
            "proxy.toml",
            "[endpoint]\nhostname = \"h.example\"\n\n[listener.socks]\naddress = \"127.0.0.1:1080\"\n",
        );
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        let text = std::fs::read_to_string(&dest).unwrap();
        assert!(!text.contains("socks"), "{text}");
        assert!(text.contains("[listener.tun]"), "{text}");
    }

    #[test]
    fn a_second_copy_with_the_same_name_lands_at_the_next_free_suffix() {
        let fx = ImportFixture::new();
        let src = fx.source(
            "work.toml",
            "a = 1
",
        );
        copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        let second = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(
            std::path::Path::new(&second),
            fx.app_dir.join("work-2.toml")
        );
        let third = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(std::path::Path::new(&third), fx.app_dir.join("work-3.toml"));
    }

    #[test]
    fn a_pre_existing_destination_stays_byte_identical() {
        let fx = ImportFixture::new();
        std::fs::write(
            fx.app_dir.join("work.toml"),
            "mine = true
",
        )
        .unwrap();
        let src = fx.source(
            "work.toml",
            "theirs = true
",
        );
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(std::path::Path::new(&dest), fx.app_dir.join("work-2.toml"));
        assert_eq!(
            std::fs::read_to_string(fx.app_dir.join("work.toml")).unwrap(),
            "mine = true
"
        );
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "theirs = true
"
        );
    }

    #[test]
    fn a_missing_source_fails_with_a_fixed_code_that_hides_the_path() {
        let fx = ImportFixture::new();
        let missing = fx.src_dir.join("secret-folder-name.toml");
        let err = copy_config_to_app_dir_in(&fx.app_dir, &missing.to_string_lossy()).unwrap_err();
        assert_eq!(err, "SOURCE_NOT_FOUND");
        assert!(
            !err.contains("secret-folder-name"),
            "the error leaked the path: {err}"
        );
    }

    #[test]
    fn a_source_already_in_the_data_folder_is_returned_unchanged() {
        let fx = ImportFixture::new();
        let inside = fx.app_dir.join("here.toml");
        std::fs::write(
            &inside, "a = 1
",
        )
        .unwrap();
        let src = inside.to_string_lossy().to_string();
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(dest, src);
        let names: Vec<_> = std::fs::read_dir(&fx.app_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1, "nothing may be written: {names:?}");
    }

    /// E-01: an imported or auto-detected profile copied into the data folder ends with no password
    /// in the file and the password in the store.
    #[test]
    fn a_profile_copied_into_the_data_folder_leaves_its_password_only_in_the_store_e01() {
        let fx = ImportFixture::new();
        let _root = crate::profile_store::TestProfileRoot::new(&fx.app_dir);
        let name = format!("e01-{}.toml", uuid::Uuid::new_v4().simple());
        let src = fx.source(
            &name,
            "[endpoint]\nhostname = \"h.example\"\npassword = \"pw\"\n",
        );
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        crate::profile_store::assert_stripped_and_stored(std::path::Path::new(&dest), "pw");
    }

    /// SEC-07 / E-01: an import whose name is not `*.toml` is stored under a profile name, so its
    /// password leaves the file like any other profile's.
    #[test]
    fn an_import_named_client_conf_is_stored_as_a_toml_profile_without_its_password() {
        let fx = ImportFixture::new();
        let _root = crate::profile_store::TestProfileRoot::new(&fx.app_dir);
        let stem = format!("conf-{}", uuid::Uuid::new_v4().simple());
        let src = fx.source(
            &format!("{stem}.conf"),
            "[endpoint]\nhostname = \"h.example\"\npassword = \"pw\"\n",
        );
        let dest = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(
            std::path::Path::new(&dest),
            fx.app_dir.join(format!("{stem}.toml"))
        );
        crate::profile_store::assert_stripped_and_stored(std::path::Path::new(&dest), "pw");

        let second = copy_config_to_app_dir_in(&fx.app_dir, &src).unwrap();
        assert_eq!(
            std::path::Path::new(&second),
            fx.app_dir.join(format!("{stem}-2.toml"))
        );
        crate::profile_store::assert_stripped_and_stored(std::path::Path::new(&second), "pw");
    }

    // ── WR-02 (38-20): a non-profile file picked from the data folder is renamed, not copied ──

    const PICKED_PROFILE: &str = "[endpoint]\nhostname = \"h.example\"\npassword = \"pw-2\"\n";

    fn file_names_in(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_conf_file_picked_from_the_data_folder_is_renamed_to_a_toml_profile() {
        let fx = ImportFixture::new();
        let _root = crate::profile_store::TestProfileRoot::new(&fx.app_dir);
        let stem = format!("pick-{}", uuid::Uuid::new_v4().simple());
        let conf = fx.app_dir.join(format!("{stem}.conf"));
        std::fs::write(&conf, PICKED_PROFILE).unwrap();

        let dest = copy_config_to_app_dir_in(&fx.app_dir, &conf.to_string_lossy()).unwrap();

        assert_eq!(
            std::path::Path::new(&dest),
            fx.app_dir.join(format!("{stem}.toml"))
        );
        assert!(!conf.exists(), "the old file is gone");
        assert_eq!(
            file_names_in(&fx.app_dir),
            vec![format!("{stem}.toml")],
            "no copy and no manifest are left behind"
        );
        crate::profile_store::assert_stripped_and_stored(std::path::Path::new(&dest), "pw-2");
    }

    #[test]
    fn a_picked_file_that_a_card_tracks_keeps_its_card_on_the_new_name() {
        use crate::commands::manifest::{
            read_manifest, write_manifest_atomic, ConfigEntry, Manifest,
        };
        let fx = ImportFixture::new();
        let _root = crate::profile_store::TestProfileRoot::new(&fx.app_dir);
        let stem = format!("tracked-{}", uuid::Uuid::new_v4().simple());
        let conf = fx.app_dir.join(format!("{stem}.conf"));
        std::fs::write(&conf, PICKED_PROFILE).unwrap();
        let entry = ConfigEntry {
            id: "id-pick".into(),
            name: "Picked".into(),
            path: conf.to_string_lossy().to_string(),
            order: 1,
            last_used: false,
            copy: false,
        };
        write_manifest_atomic(
            &fx.app_dir,
            &Manifest {
                schema_version: crate::commands::manifest::MANIFEST_SCHEMA_VERSION,
                configs: vec![entry.clone()],
            },
        )
        .unwrap();

        let dest = copy_config_to_app_dir_in(&fx.app_dir, &conf.to_string_lossy()).unwrap();

        assert_eq!(
            read_manifest(&fx.app_dir).unwrap().configs,
            vec![ConfigEntry {
                path: dest.clone(),
                ..entry
            }]
        );
        crate::profile_store::assert_stripped_and_stored(std::path::Path::new(&dest), "pw-2");
    }

    #[test]
    fn a_data_folder_file_that_is_not_a_profile_is_refused_and_untouched() {
        let fx = ImportFixture::new();
        let _root = crate::profile_store::TestProfileRoot::new(&fx.app_dir);
        let stem = format!("junk-{}", uuid::Uuid::new_v4().simple());
        let log = fx.app_dir.join(format!("{stem}.log"));
        std::fs::write(&log, "hello").unwrap();

        let err = copy_config_to_app_dir_in(&fx.app_dir, &log.to_string_lossy()).unwrap_err();

        assert_eq!(err, "INVALID_SOURCE_PATH");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "hello");
        assert_eq!(file_names_in(&fx.app_dir), vec![format!("{stem}.log")]);
    }

    // ── E-08 (38-11): the protected staging folder as a staging root ──────────────────────────

    fn staged_in_protected_folder(login: &str) -> std::path::PathBuf {
        let dir = crate::protected_dir::staging_dir().expect("the staging folder");
        let path = dir.join(client_config_filename(login, None));
        std::fs::write(&path, "password = \"secret\"\n").unwrap();
        path
    }

    #[test]
    fn a_config_staged_in_the_protected_folder_is_copied_and_then_deleted() {
        let staged = staged_in_protected_folder(&format!("e08cp{}", uuid::Uuid::new_v4().simple()));
        let target_dir = ExportTestDir::new();
        let target = target_dir.path().join("saved.toml");

        let copied = copy_file(
            staged.to_string_lossy().to_string(),
            target.to_string_lossy().to_string(),
        );
        let bytes = std::fs::read(&target).ok();
        let deleted = delete_staged_temp_file(staged.to_string_lossy().to_string());
        let still_there = staged.exists();
        let _ = std::fs::remove_file(&staged);

        copied.expect("a source in the protected staging folder is accepted");
        assert_eq!(bytes.as_deref(), Some(&b"password = \"secret\"\n"[..]));
        deleted.expect("a staged export in the protected staging folder is deletable");
        assert!(!still_there, "the staged credential must be gone");
    }

    #[test]
    fn the_sweep_covers_the_temp_folder_and_the_protected_staging_folder() {
        let dirs = staged_config_dirs();
        assert!(dirs.contains(&std::env::temp_dir()));
        assert!(dirs.contains(&crate::protected_dir::staging_dir().unwrap()));
    }

    /// A private folder inside one staging root, removed on drop: a sweep over it never sees, and
    /// so never deletes, another test's fixture.
    struct PrivateStagingDir(std::path::PathBuf);

    impl PrivateStagingDir {
        fn new(root: std::path::PathBuf) -> Self {
            let path = root.join(format!("tt-sweep-test-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// A staged config under the producer's name, last modified `age` ago.
        fn staged(&self, login: &str, age: std::time::Duration) -> std::path::PathBuf {
            let path = self.0.join(client_config_filename(login, None));
            std::fs::write(&path, "password = \"secret\"\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - age)
                .unwrap();
            path
        }
    }

    impl Drop for PrivateStagingDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A leftover under the producer's name is removed from a folder in BOTH staging roots once it
    /// is old enough; a fresh one in the protected folder (a download in flight) stays.
    #[test]
    fn the_sweep_removes_an_old_leftover_from_the_protected_folder_and_from_temp() {
        let protected = PrivateStagingDir::new(
            crate::protected_dir::staging_dir().expect("the staging folder"),
        );
        let temp = PrivateStagingDir::new(std::env::temp_dir());
        let two_days = std::time::Duration::from_secs(48 * 3600);
        let old_staged = protected.staged("e08old", two_days);
        let fresh_staged = protected.staged("e08new", std::time::Duration::ZERO);
        let old_temp = temp.staged("e08tmp", two_days);

        sweep_staged_dirs(
            &[protected.0.clone(), temp.0.clone()],
            STAGED_CONFIG_STALE_AFTER,
        );

        assert!(
            !old_staged.exists(),
            "an old leftover in the protected folder stays"
        );
        assert!(
            !old_temp.exists(),
            "an old pre-CR-01 leftover in temp stays"
        );
        assert!(
            fresh_staged.exists(),
            "a download in flight must not be swept"
        );
    }

    #[test]
    fn the_staged_path_guards_name_the_protected_staging_folder() {
        let source = include_str!("paths.rs").replace("\r\n", "\n");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let code_uses = production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("protected_dir::staging_dir()"))
            .count();
        assert_eq!(
            code_uses, 2,
            "both the copy-source and the delete guard accept the staging folder"
        );
    }
}

/// Result of importing a dropped file — either a VPN config or routing rules.
#[derive(Serialize)]
pub struct ImportDropResult {
    pub file_type: String, // "config" | "routing"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_rules: Option<RoutingRules>,
}

/// Import a file dropped via HTML5 drag-drop (receives content, not path).
/// Used when dragDropEnabled is false and we get file content from FileReader.
#[tauri::command]
pub async fn import_dropped_content(
    app: tauri::AppHandle,
    content: String,
    file_name: String,
) -> Result<ImportDropResult, String> {
    // IN-05: classify the extension via the shared helper so the drag-drop door and the
    // file-picker door (read_config_file_for_import) parse extensions identically.
    let ext = crate::commands::paths::lowercase_extension(&file_name);

    match ext.as_str() {
        "toml" => {
            if !crate::commands::manifest::looks_like_config(&content) {
                return Err(
                    "TOML file does not appear to be a VPN config (missing [endpoint] section)"
                        .into(),
                );
            }
            // Drag-drop import goes through the same ADD-not-overwrite path: import_config_from_string
            // auto-adds a host+user duplicate as a copy «(копия N)» (IN-36) and never overwrites.
            // The unique filename + manifest append happen Rust-side; useFileDrop refreshes the list.
            let config_path = super::deeplink::import_config_from_string(
                app,
                content,
                "drag-drop".into(),
                // Preserve the dropped file's original branded filename (the frontend sends
                // file.name) instead of re-deriving from content — keeps the «[<CC>_]…» prefix.
                Some(file_name.clone()),
            )
            .await?;
            Ok(ImportDropResult {
                file_type: "config".into(),
                config_path: Some(config_path),
                routing_rules: None,
            })
        }
        "json" => {
            // WR-06 + IN-57: the dropped content arrives from the frontend `file.text()` — the
            // SAME untrusted/abuse model as the hardened read paths (CR-01 / WR-04). BOTH routing
            // import doors (this drag-drop branch + the «Импорт» button `import_routing_rules`) go
            // through the SHARED `parse_routing_rules_capped` so the 64 KiB cap + i18n error codes
            // are identical — WR-06 had hardened only this door, leaving the button uncapped.
            let rules = crate::routing_rules::parse_routing_rules_capped(&content)?;
            crate::routing_rules::save_routing_rules_tracked(&rules, Some(&app))?;
            Ok(ImportDropResult {
                file_type: "routing".into(),
                config_path: None,
                routing_rules: Some(rules),
            })
        }
        _ => Err(format!("Unsupported file format: .{ext}")),
    }
}

#[cfg(test)]
mod saved_killswitch_tests {
    use super::saved_profile_killswitch;

    /// A temp profile file that removes itself.
    struct TempProfile(std::path::PathBuf);

    impl TempProfile {
        fn with(content: Option<&str>) -> Self {
            let path =
                std::env::temp_dir().join(format!("tt-saved-ks-{}.toml", uuid::Uuid::new_v4()));
            if let Some(text) = content {
                std::fs::write(&path, text).unwrap();
            }
            Self(path)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn the_saved_reading_follows_the_core_semantics() {
        let off = TempProfile::with(Some("hostname = \"h\"\nkillswitch_enabled = false\n"));
        assert_eq!(saved_profile_killswitch(off.path()), Some(false));
        let on = TempProfile::with(Some("hostname = \"h\"\nkillswitch_enabled = true\n"));
        assert_eq!(saved_profile_killswitch(on.path()), Some(true));
        // An absent key is OFF for the core.
        let absent = TempProfile::with(Some("hostname = \"h\"\n"));
        assert_eq!(saved_profile_killswitch(absent.path()), Some(false));
    }

    #[test]
    fn the_saved_reading_is_unknown_for_a_missing_or_broken_file() {
        let missing = TempProfile::with(None);
        assert_eq!(saved_profile_killswitch(missing.path()), None);
        let broken = TempProfile::with(Some("this is = = not toml ["));
        assert_eq!(saved_profile_killswitch(broken.path()), None);
    }
}
