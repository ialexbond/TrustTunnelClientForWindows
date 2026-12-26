//! The restore record (D-21): what the app must give back, on disk before Windows is touched.
//!
//! The rules are pure functions over plain values; the file access is three thin calls over one
//! fixed file name. The record holds a SID and one adapter id: neither type has `Debug` or
//! `Display`, so neither can reach a log by accident.
//!
//! The file lies in the protected tree (`protected_dir`), not in the user's data folder: the app
//! and the uninstaller's helper run elevated, and in a folder that any program of the account can
//! write, a link in the place of the folder would aim their delete at another file.
//!
//! The record has no age. An age limit would only protect against one thing, the app turning a
//! hotspot on long after the user stopped expecting it. The stage is the better sign: `Intended`
//! and `Restoring` stand only while the app itself keeps the hotspot off, between its own stop and
//! its own start. That takes seconds, or as long as a sharing waits for its VPN, and a hotspot that
//! is off there is given back however late that is. In `Applied` the app left it on; off there means
//! that Windows, a restart or the user ended it, and it stays off.
//! A hotspot that stays on while only its sharing moves (`in_place`) is `Applied` all the time, also while
//! its devices are held between two tunnels: the app never turns it off, so an `off` is its user's.
//! One exception is made by the engine, not by this table: a hotspot that was on before and went off
//! within seconds of its tunnel went with it. The engine writes `Restoring` first then. An app that
//! is ended from outside, by a crash or by the installer, leaves `Applied`: nobody saw whether such a
//! hotspot went with the tunnel or was switched off by its user, so it stays off.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::codes::TsWord;
use super::engine::Fwd;
use crate::protected_dir;

/// The one file name. No secret in it, and no startup sweep empties its folder.
pub(crate) const FILE: &str = "hotspot_sharing.json";
const VERSION: u32 = 1;
/// A record is far below this; a larger file is not ours.
const MAX_BYTES: usize = 1024;

/// How far the change of Windows has come.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stage {
    /// On disk before the first change; the change may or may not have happened.
    Intended,
    /// The hotspot shares the tunnel.
    Applied,
    /// The app is giving it back.
    Restoring,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Record {
    version: u32,
    owner: String,
    stage: Stage,
    was_on: bool,
    /// The connection the hotspot shared before, by adapter GUID.
    prior: Option<u128>,
    /// The hotspot still hangs on that connection, and only its sharing was given the tunnel (D-37): it
    /// can be given back without a restart.
    in_place: bool,
    /// The process that wrote the record last, by id and creation time: while it runs, giving back
    /// is its job (D-31). Absent when Windows did not say.
    owner_pid: Option<u32>,
    owner_started: Option<u64>,
}

/// The file as text. Strict: an unknown field is refused.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u32,
    owner: String,
    stage: Stage,
    was_on: bool,
    prior: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_place: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_started: Option<u64>,
}

/// What `load` found.
pub(crate) enum Loaded {
    None,
    Ours(Record),
    /// Foreign, of an unknown version or torn: deleted, no action.
    Dropped,
    /// The file cannot be read now, or Windows does not say whose account this is: it stays, and
    /// nothing is known about it.
    Unreadable,
}

/// Whether this process has watched the hotspot since its own start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Watch {
    /// The app started the sharing itself and has seen the hotspot since.
    Seen,
    /// A record from an earlier run: nobody watched in between.
    Unknown,
}

/// What giving back means in the state Windows is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Restore {
    Nothing,
    Stop,
    StopThenPrior,
    StartPrior,
    /// The user moved the hotspot himself: not ours to change.
    Leave,
    /// The state is not readable now: decide nothing.
    Retry,
}

impl Record {
    /// A record for this user; `None` when the user's SID cannot be read, so nothing is started
    /// without a record that could be given back.
    pub(crate) fn new(stage: Stage, was_on: bool, prior: Option<u128>) -> Option<Self> {
        let record = Self {
            version: VERSION,
            owner: this_owner()?,
            stage,
            was_on,
            prior,
            in_place: false,
            owner_pid: None,
            owner_started: None,
        };
        Some(record.written_here())
    }

    /// The record names its writer: this process. Without an answer from Windows it names nobody,
    /// and the start goes on.
    fn written_here(mut self) -> Self {
        let writer = crate::processes::own_process();
        self.owner_pid = writer.map(|(pid, _)| pid);
        self.owner_started = writer.map(|(_, started)| started);
        self
    }

    /// The process that wrote the record, when both values are there.
    pub(crate) fn owner_process(&self) -> Option<(u32, u64)> {
        self.owner_pid.zip(self.owner_started)
    }

    pub(crate) fn with_stage(&self, stage: Stage) -> Self {
        Self {
            stage,
            ..self.clone()
        }
        .written_here()
    }

    pub(crate) fn with_place(self, in_place: bool) -> Self {
        Self { in_place, ..self }
    }

    pub(crate) fn stage(&self) -> Stage {
        self.stage
    }

    pub(crate) fn was_on(&self) -> bool {
        self.was_on
    }

    pub(crate) fn prior(&self) -> Option<u128> {
        self.prior
    }

    pub(crate) fn is_in_place(&self) -> bool {
        self.in_place
    }
}

/// The SID text of the account this process runs as. Never printed.
fn this_owner() -> Option<String> {
    static OWNER: OnceLock<String> = OnceLock::new();
    if let Some(owner) = OWNER.get() {
        return Some(owner.clone());
    }
    let sid = crate::task_scheduler::current_user_id().ok()?.sid;
    Some(OWNER.get_or_init(|| sid).clone())
}

fn encode(record: &Record) -> Vec<u8> {
    let wire = Wire {
        version: record.version,
        owner: record.owner.clone(),
        stage: record.stage,
        was_on: record.was_on,
        prior: record.prior.map(|guid| format!("{guid:032x}")),
        in_place: record.in_place,
        owner_pid: record.owner_pid,
        owner_started: record.owner_started,
    };
    serde_json::to_vec(&wire).unwrap_or_default()
}

/// Whitelist first (SAFETY-01): exactly 32 hex digits, checked before it becomes a number.
fn parse_guid(text: &str) -> Option<u128> {
    if text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        u128::from_str_radix(text, 16).ok()
    } else {
        None
    }
}

/// The record in `bytes`, if it is ours and whole.
fn parse(bytes: &[u8], owner: &str) -> Loaded {
    if bytes.len() > MAX_BYTES {
        return Loaded::Dropped;
    }
    let Ok(wire) = serde_json::from_slice::<Wire>(bytes) else {
        return Loaded::Dropped;
    };
    if wire.version != VERSION || wire.owner != owner {
        return Loaded::Dropped;
    }
    let prior = match wire.prior.as_deref() {
        None => None,
        Some(text) => match parse_guid(text) {
            Some(guid) => Some(guid),
            None => return Loaded::Dropped,
        },
    };
    // A hotspot that was on before always has a connection to give back, and one that was off has
    // none and cannot have stayed on: anything else was not written by this app.
    if wire.was_on != prior.is_some() || wire.in_place && !wire.was_on {
        return Loaded::Dropped;
    }
    Loaded::Ours(Record {
        version: wire.version,
        owner: wire.owner,
        stage: wire.stage,
        was_on: wire.was_on,
        prior,
        in_place: wire.in_place,
        owner_pid: wire.owner_pid,
        owner_started: wire.owner_started,
    })
}

/// The folder with this account's record in it, once that folder and the two levels above it have
/// passed the check of the protected tree. `None` without a record, and for a folder that somebody
/// else could have made: nothing is read or deleted through it. Creates nothing.
pub(crate) fn home() -> Option<PathBuf> {
    let dir = protected_dir::hotspot_dir_path().ok()?;
    // An ordinary start of the app ends here, after one look for the file.
    if !exists(&dir) {
        return None;
    }
    let area = dir.parent()?;
    // Outermost first: Windows follows a link in every level above the last one of a path.
    for level in [area.parent()?, area, dir.as_path()] {
        if protected_dir::check_existing(level) != Ok(true) {
            return None;
        }
    }
    Some(dir)
}

/// The same folder for writing, created and put right when needed. `None`: no record can be
/// written, so nothing may be started.
pub(crate) fn make_home() -> Option<PathBuf> {
    protected_dir::hotspot_dir().ok()
}

/// Writes the record atomically (temp file, fsync, rename) into an existing folder. The only
/// writer.
pub(crate) fn save(dir: &Path, record: &Record) -> bool {
    protected_dir::write_atomic_in(dir, FILE, &encode(record)).is_ok()
}

/// Reads the record of this account. A file that is not ours is deleted and reported as `Dropped`: no
/// action.
pub(crate) fn load() -> Loaded {
    if protected_dir::hotspot_dir_path().is_err() {
        return Loaded::Unreadable;
    }
    home().map_or(Loaded::None, |dir| load_as(&dir, this_owner().as_deref()))
}

/// What reading the file came to.
enum Read {
    Bytes(Vec<u8>),
    Missing,
    /// Larger than a record can be: not ours, and not read into memory.
    TooBig,
    /// Not readable now: nothing is decided about it.
    Unreadable,
}

/// The size is checked by the metadata before anything is read, and the read itself is capped, so
/// a file that is huge or grows meanwhile never reaches memory.
fn read_limited(path: &Path) -> Read {
    use std::io::Read as _;
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Read::Missing,
        Err(_) => return Read::Unreadable,
    };
    if len > MAX_BYTES as u64 {
        return Read::TooBig;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Read::Unreadable;
    };
    let mut bytes = Vec::new();
    // One byte more than allowed: a file that grew past the limit is seen as too big.
    match file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() <= MAX_BYTES => Read::Bytes(bytes),
        Ok(_) => Read::TooBig,
        Err(_) => Read::Unreadable,
    }
}

fn load_as(dir: &Path, owner: Option<&str>) -> Loaded {
    let path = dir.join(FILE);
    let bytes = match read_limited(&path) {
        Read::Bytes(bytes) => bytes,
        Read::Missing => return Loaded::None,
        Read::Unreadable => return Loaded::Unreadable,
        Read::TooBig => Vec::new(),
    };
    // Without the account's SID nothing can be shown to be ours: neither acted on nor deleted.
    let Some(owner) = owner else {
        return Loaded::Unreadable;
    };
    match parse(&bytes, owner) {
        Loaded::Dropped => {
            let _ = std::fs::remove_file(&path);
            Loaded::Dropped
        }
        loaded => loaded,
    }
}

/// Is there a record file? A look at the file name only: nothing is read or parsed.
fn exists(dir: &Path) -> bool {
    dir.join(FILE).exists()
}

/// Deletes the record. True when the file is gone afterwards, also when it never was there.
pub(crate) fn clear(dir: &Path) -> bool {
    match std::fs::remove_file(dir.join(FILE)) {
        Ok(()) => true,
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

/// What it takes to give the hotspot back, as an ordered table; the first row that matches decides.
///
/// 1. The state is in transition, unknown or failed: `Retry`.
/// 2. The hotspot is off: `StartPrior` when it was on before and the stage is `Intended` or
///    `Restoring` (the app's own stop left it off, whatever the age of the record); else `Nothing`, also
///    for one that stays on while only its sharing moves: the app never turned it off.
/// 3. On, was on before, the uplink forwards and the tunnel does not: `Nothing`, it is as before. Unless
///    its adapter takes no packets of the devices, which is how the app holds them.
/// 4. On and watched by this process all the time: `Stop`, or `StopThenPrior` when it was on.
/// 5. On and not watched: the tunnel forwards, the uplink flag is readable and off (the shared
///    connection is gone), or the devices of one that was on are held: as row 4. The uplink forwards:
///    `Leave`. The flag is not readable: `Retry`.
pub(crate) fn plan_restore(record: &Record, ts: TsWord, fwd: Fwd, watch: Watch) -> Restore {
    match ts {
        TsWord::On => {}
        TsWord::Off => {
            let ours =
                !record.in_place && matches!(record.stage, Stage::Intended | Stage::Restoring);
            return match (record.was_on && ours, record.prior) {
                (true, Some(_)) => Restore::StartPrior,
                (true, None) => Restore::Leave,
                _ => Restore::Nothing,
            };
        }
        TsWord::Trans | TsWord::Unk | TsWord::Na | TsWord::Err => return Restore::Retry,
    }
    let tunnel = fwd.tunnel == Some(true);
    let held = record.was_on && fwd.hotspot == Some(false);
    if record.was_on && fwd.uplink == Some(true) && !tunnel && !held {
        return Restore::Nothing;
    }
    let undo = if record.was_on && record.prior.is_some() {
        Restore::StopThenPrior
    } else {
        Restore::Stop
    };
    match watch {
        Watch::Seen => undo,
        Watch::Unknown if tunnel || held || fwd.uplink == Some(false) => undo,
        Watch::Unknown if fwd.uplink == Some(true) => Restore::Leave,
        Watch::Unknown => Restore::Retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const ME: &str = "S-1-5-21-1000-2000-3000-1001";
    const CABLE: u128 = 0x00ab_cdef_0123_4567_89ab_cdef_0123_4567;

    /// A folder that is removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tt-hotspot-record-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join(FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rec(stage: Stage, was_on: bool) -> Record {
        Record {
            version: VERSION,
            owner: ME.to_string(),
            stage,
            was_on,
            prior: was_on.then_some(CABLE),
            in_place: false,
            owner_pid: None,
            owner_started: None,
        }
    }

    fn fwd(tunnel: Option<bool>, uplink: Option<bool>) -> Fwd {
        Fwd {
            tunnel,
            uplink,
            hotspot: None,
        }
    }

    fn write_raw(dir: &TempDir, text: &str) {
        std::fs::write(dir.file(), text).expect("write");
    }

    /// The text of a valid record with one thing replaced.
    fn text_with(from: &str, to: &str) -> String {
        let good = String::from_utf8(encode(&rec(Stage::Applied, true))).expect("utf8");
        assert!(good.contains(from), "{from} is not in {good}");
        good.replace(from, to)
    }

    fn same(a: &Loaded, b: &Record) -> bool {
        matches!(a, Loaded::Ours(r) if r == b)
    }

    /// The tests that use the one folder of this account in the test tree run one at a time.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        protected_dir::HOTSPOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn own_record() -> Record {
        Record::new(Stage::Applied, false, None).expect("the SID of the account")
    }

    /// This account's folder without a record in it and without a link in its way.
    fn clean_home() -> PathBuf {
        let dir = make_home().expect("the folder");
        assert!(clear(&dir));
        dir
    }

    #[test]
    fn a_look_for_a_record_creates_no_folder() {
        let _alone = alone();
        let dir = clean_home();
        assert!(home().is_none(), "an empty folder holds no record");
        std::fs::remove_dir(&dir).expect("the empty folder");
        assert!(home().is_none());
        assert!(!dir.exists(), "every start and every uninstall looks here");
        assert!(matches!(load(), Loaded::None));
        assert!(clear(&dir));
    }

    #[test]
    fn the_record_lies_in_the_protected_folder() {
        let _alone = alone();
        let dir = clean_home();
        assert_eq!(Some(&dir), protected_dir::hotspot_dir_path().ok().as_ref());
        let record = own_record();
        assert!(save(&dir, &record));
        assert_eq!(home().as_ref(), Some(&dir));
        assert!(same(&load(), &record));
        assert!(clear(&dir));
        assert!(home().is_none());
    }

    /// The elevated app and the uninstaller's helper must neither read nor delete through a link
    /// that stands in the place of a folder, at any level.
    #[test]
    fn a_link_in_the_place_of_a_folder_is_never_followed() {
        let _alone = alone();
        let dir = clean_home();
        let area = dir.parent().expect("the area").to_path_buf();
        let account = dir.file_name().expect("the SID").to_os_string();
        for (link, below) in [(&dir, false), (&area, true)] {
            // What the link leads to looks like the real thing: a record of this account.
            let target = TempDir::new();
            let inside = if below {
                target.0.join(&account)
            } else {
                target.0.clone()
            };
            std::fs::create_dir_all(&inside).expect("the target");
            std::fs::write(inside.join(FILE), encode(&own_record())).expect("a record");
            std::fs::remove_dir_all(link).expect("the real folder");
            let made = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(&target.0)
                .output()
                .expect("cmd runs");
            assert!(made.status.success());

            assert!(exists(&dir), "the link leads to a record");
            assert!(home().is_none(), "but the folder is not ours");
            assert!(inside.join(FILE).exists(), "nothing was deleted");

            // A start puts the folder right first, and what the link led to stays as it was.
            let put_right = make_home().expect("the folder");
            assert_eq!(put_right, dir);
            assert!(home().is_none());
            assert!(save(&dir, &own_record()));
            assert_eq!(home().as_ref(), Some(&dir));
            assert!(clear(&dir));
            assert!(inside.join(FILE).exists());
        }
    }

    /// Everybody asks `home` or `make_home` for the folder: no other path reaches the file calls.
    #[test]
    fn nobody_takes_the_record_from_the_data_folder() {
        for (name, source) in [
            ("live.rs", include_str!("live.rs")),
            ("mod.rs", include_str!("mod.rs")),
            ("record.rs", include_str!("record.rs")),
        ] {
            let production = &source[..source.find("#[cfg(test)]").unwrap_or(source.len())];
            for word in ["user_data_dir", "resolve_data_root", "write_bytes_atomic"] {
                assert!(!production.contains(word), "{name} names {word}");
            }
        }
    }

    #[test]
    fn a_record_survives_the_round_trip() {
        for stage in [Stage::Intended, Stage::Applied, Stage::Restoring] {
            for was_on in [false, true] {
                let dir = TempDir::new();
                let record = rec(stage, was_on);
                assert!(save(&dir.0, &record));
                assert!(same(&load_as(&dir.0, Some(ME)), &record));
                assert!(
                    dir.file().exists(),
                    "a good record stays until it is cleared"
                );
            }
        }
    }

    #[test]
    fn a_hotspot_that_stays_on_is_remembered_until_it_is_turned_off() {
        let kept = rec(Stage::Applied, true).with_place(true);
        let dir = TempDir::new();
        assert!(save(&dir.0, &kept));
        assert!(same(&load_as(&dir.0, Some(ME)), &kept));
        assert!(kept.with_stage(Stage::Restoring).is_in_place());
        assert!(!kept.clone().with_place(false).is_in_place());
        // A record without the word is one of a hotspot that the app turned off and on.
        let plain = String::from_utf8(encode(&rec(Stage::Applied, true))).expect("utf8");
        assert!(!plain.contains("in_place"));
        // One that was off before cannot have stayed on.
        let odd = encode(&rec(Stage::Applied, false).with_place(true));
        assert!(matches!(parse(&odd, ME), Loaded::Dropped));
        // The app never turns it off, so an `off` is its user's at every stage.
        for stage in [Stage::Intended, Stage::Applied, Stage::Restoring] {
            let record = rec(stage, true).with_place(true);
            for watch in [Watch::Seen, Watch::Unknown] {
                let plan = plan_restore(&record, TsWord::Off, fwd(Some(false), Some(false)), watch);
                assert_eq!(plan, Restore::Nothing, "{stage:?} {watch:?}");
            }
        }
    }

    /// The app holds the devices at the hotspot between two tunnels. Such a hotspot looks as before in all
    /// but the flag of its own adapter, and it is not given back like that.
    #[test]
    fn held_devices_are_let_go_on_by_the_restore() {
        let held = |uplink| Fwd {
            tunnel: Some(false),
            uplink,
            hotspot: Some(false),
        };
        for watch in [Watch::Seen, Watch::Unknown] {
            for uplink in [Some(true), Some(false), None] {
                for stage in [Stage::Intended, Stage::Applied, Stage::Restoring] {
                    assert_eq!(
                        plan_restore(&rec(stage, true), TsWord::On, held(uplink), watch),
                        Restore::StopThenPrior,
                        "{stage:?} {watch:?} {uplink:?}"
                    );
                }
            }
        }
        // The flag of a hotspot that lets its devices through changes nothing.
        let open = Fwd {
            hotspot: Some(true),
            ..held(Some(true))
        };
        let plan = plan_restore(&rec(Stage::Applied, true), TsWord::On, open, Watch::Seen);
        assert_eq!(plan, Restore::Nothing);
        // The app holds no devices of a hotspot that was off before.
        let before = rec(Stage::Applied, false);
        let plan = plan_restore(&before, TsWord::On, held(Some(true)), Watch::Unknown);
        assert_eq!(plan, Restore::Leave);
    }

    #[test]
    fn a_torn_unknown_or_foreign_record_is_deleted_without_action() {
        let whole = text_with("\"stage\"", "\"stage\"");
        let bad = [
            whole[..whole.len() / 2].to_string(),
            text_with("\"version\":1", "\"version\":2"),
            text_with(ME, "S-1-5-21-9-9-9-500"),
            text_with(&format!("{CABLE:032x}"), "not-a-guid"),
            text_with(&format!("{CABLE:032x}"), &format!("{CABLE:031x}")),
            text_with(&format!("{CABLE:032x}"), &format!("{CABLE:032x}0")),
            text_with("\"was_on\":true", "\"was_on\":true,\"extra\":1"),
            text_with("\"was_on\":true", "\"was_on\":true,\"in_place\":1"),
            text_with("\"applied\"", "\"finished\""),
            text_with("\"was_on\":true", "\"was_on\":false"),
            "x".repeat(MAX_BYTES + 1),
            String::new(),
        ];
        for text in bad {
            let dir = TempDir::new();
            write_raw(&dir, &text);
            assert!(
                matches!(load_as(&dir.0, Some(ME)), Loaded::Dropped),
                "a bad record must be dropped"
            );
            assert!(!dir.file().exists(), "a dropped record is deleted");
        }
    }

    #[test]
    fn the_size_is_checked_before_the_file_is_read() {
        let dir = TempDir::new();
        let path = dir.file();
        assert!(matches!(read_limited(&path), Read::Missing));
        // Exactly as large as a record may be: read.
        write_raw(&dir, &"x".repeat(MAX_BYTES));
        assert!(matches!(read_limited(&path), Read::Bytes(b) if b.len() == MAX_BYTES));
        // One byte more, and a file of many megabytes: not read at all.
        for size in [MAX_BYTES + 1, 8 * 1024 * 1024] {
            write_raw(&dir, &"x".repeat(size));
            assert!(matches!(read_limited(&path), Read::TooBig), "{size}");
            assert!(matches!(load_as(&dir.0, Some(ME)), Loaded::Dropped));
            assert!(
                !path.exists(),
                "an oversized file is deleted like a torn one"
            );
        }
        // A file that is not a file cannot be a record either.
        std::fs::create_dir_all(path.join("inner")).expect("folder");
        assert!(matches!(read_limited(&path), Read::Unreadable));
        assert!(matches!(load_as(&dir.0, Some(ME)), Loaded::Unreadable));
        assert!(path.exists(), "an unreadable file is left alone");
        // Without an owner an oversized file is left where it is.
        let other = TempDir::new();
        write_raw(&other, &"x".repeat(MAX_BYTES + 1));
        assert!(matches!(load_as(&other.0, None), Loaded::Unreadable));
        assert!(other.file().exists());
    }

    /// Another program holds the file for a moment, as a virus scanner does.
    #[test]
    fn a_file_that_is_held_is_unreadable_and_then_ours() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TempDir::new();
        let kept = rec(Stage::Applied, true);
        assert!(save(&dir.0, &kept));
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.file())
            .expect("the file, for us alone");
        assert!(matches!(load_as(&dir.0, Some(ME)), Loaded::Unreadable));
        drop(held);
        assert!(same(&load_as(&dir.0, Some(ME)), &kept));
    }

    #[test]
    fn an_unknown_owner_is_neither_acted_on_nor_deleted() {
        let dir = TempDir::new();
        assert!(save(&dir.0, &rec(Stage::Applied, false)));
        assert!(matches!(load_as(&dir.0, None), Loaded::Unreadable));
        assert!(dir.file().exists());
    }

    #[test]
    fn no_file_is_none() {
        let dir = TempDir::new();
        assert!(matches!(load_as(&dir.0, Some(ME)), Loaded::None));
        assert!(matches!(load_as(&dir.0, None), Loaded::None));
    }

    #[test]
    fn clear_says_whether_the_file_is_gone() {
        let dir = TempDir::new();
        assert!(clear(&dir.0), "no file is a file that is gone");
        assert!(save(&dir.0, &rec(Stage::Applied, false)));
        assert!(clear(&dir.0));
        assert!(!dir.file().exists());
        // A folder in the place of the file cannot be removed as a file.
        std::fs::create_dir_all(dir.file().join("inner")).expect("folder");
        assert!(!clear(&dir.0));
    }

    #[test]
    fn the_restore_follows_the_table() {
        use Restore::*;
        use TsWord as T;
        let none = fwd(None, None);
        let up = fwd(Some(false), Some(true));
        let tun = fwd(Some(true), Some(false));
        // (row, stage, was_on, ts, fwd, watch, plan)
        let cases = [
            (
                "1 trans",
                Stage::Applied,
                false,
                T::Trans,
                up,
                Watch::Seen,
                Retry,
            ),
            (
                "1 unk",
                Stage::Applied,
                true,
                T::Unk,
                up,
                Watch::Seen,
                Retry,
            ),
            (
                "1 na",
                Stage::Applied,
                true,
                T::Na,
                up,
                Watch::Unknown,
                Retry,
            ),
            (
                "1 err",
                Stage::Intended,
                true,
                T::Err,
                none,
                Watch::Seen,
                Retry,
            ),
            (
                "2 off, was off",
                Stage::Intended,
                false,
                T::Off,
                none,
                Watch::Seen,
                Nothing,
            ),
            (
                "2 off, was on, intended",
                Stage::Intended,
                true,
                T::Off,
                none,
                Watch::Unknown,
                StartPrior,
            ),
            (
                "2 off, was on, restoring",
                Stage::Restoring,
                true,
                T::Off,
                none,
                Watch::Seen,
                StartPrior,
            ),
            (
                "2 off, was on, applied",
                Stage::Applied,
                true,
                T::Off,
                none,
                Watch::Seen,
                Nothing,
            ),
            (
                "3 as before",
                Stage::Applied,
                true,
                T::On,
                up,
                Watch::Seen,
                Nothing,
            ),
            (
                "3 as before, not watched",
                Stage::Intended,
                true,
                T::On,
                up,
                Watch::Unknown,
                Nothing,
            ),
            (
                "4 seen, was off",
                Stage::Applied,
                false,
                T::On,
                tun,
                Watch::Seen,
                Stop,
            ),
            (
                "4 seen, was on",
                Stage::Applied,
                true,
                T::On,
                tun,
                Watch::Seen,
                StopThenPrior,
            ),
            (
                "4 seen, flags say nothing",
                Stage::Applied,
                false,
                T::On,
                none,
                Watch::Seen,
                Stop,
            ),
            (
                "5 unknown, tunnel shares, was off",
                Stage::Applied,
                false,
                T::On,
                tun,
                Watch::Unknown,
                Stop,
            ),
            (
                "5 unknown, tunnel shares, was on",
                Stage::Applied,
                true,
                T::On,
                tun,
                Watch::Unknown,
                StopThenPrior,
            ),
            (
                "5 unknown, nothing shared",
                Stage::Applied,
                false,
                T::On,
                fwd(Some(false), Some(false)),
                Watch::Unknown,
                Stop,
            ),
            (
                "5 unknown, user moved it",
                Stage::Applied,
                false,
                T::On,
                up,
                Watch::Unknown,
                Leave,
            ),
            (
                "5 unknown, flag unreadable",
                Stage::Applied,
                false,
                T::On,
                fwd(Some(false), None),
                Watch::Unknown,
                Retry,
            ),
        ];
        for (row, stage, was_on, ts, flags, watch, plan) in cases {
            assert_eq!(
                plan_restore(&rec(stage, was_on), ts, flags, watch),
                plan,
                "row {row}"
            );
        }
    }

    #[test]
    fn a_hotspot_that_was_on_is_given_back_whatever_the_age() {
        let none = fwd(None, None);
        for stage in [Stage::Intended, Stage::Restoring] {
            assert_eq!(
                plan_restore(&rec(stage, true), TsWord::Off, none, Watch::Unknown),
                Restore::StartPrior
            );
        }
        assert_eq!(
            plan_restore(
                &rec(Stage::Applied, true),
                TsWord::Off,
                none,
                Watch::Unknown
            ),
            Restore::Nothing
        );
        // The record has no time field, so no clock can change the answer.
        let json: serde_json::Value =
            serde_json::from_slice(&encode(&rec(Stage::Intended, true))).expect("json");
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["owner", "prior", "stage", "version", "was_on"]);
    }

    #[test]
    fn a_hotspot_the_user_moved_is_left_alone() {
        let on_cable = fwd(Some(false), Some(true));
        for stage in [Stage::Intended, Stage::Applied, Stage::Restoring] {
            assert_eq!(
                plan_restore(&rec(stage, false), TsWord::On, on_cable, Watch::Unknown),
                Restore::Leave
            );
        }
    }

    #[test]
    fn a_failed_read_never_decides() {
        for ts in [TsWord::Trans, TsWord::Unk, TsWord::Na, TsWord::Err] {
            for watch in [Watch::Seen, Watch::Unknown] {
                for was_on in [false, true] {
                    let plan = plan_restore(
                        &rec(Stage::Restoring, was_on),
                        ts,
                        fwd(Some(true), Some(false)),
                        watch,
                    );
                    assert_eq!(plan, Restore::Retry, "{ts:?} {watch:?}");
                }
            }
        }
        let unreadable = fwd(Some(false), None);
        assert_eq!(
            plan_restore(
                &rec(Stage::Applied, false),
                TsWord::On,
                unreadable,
                Watch::Unknown
            ),
            Restore::Retry
        );
    }

    #[test]
    fn a_record_without_its_connection_is_not_given_back_blindly() {
        let mut broken = rec(Stage::Intended, true);
        broken.prior = None;
        assert_eq!(
            plan_restore(&broken, TsWord::Off, fwd(None, None), Watch::Seen),
            Restore::Leave
        );
    }

    #[test]
    fn the_only_writer_is_the_atomic_one() {
        let source = include_str!("record.rs");
        let production = &source[..source.find("#[cfg(test)]").expect("test module")];
        assert!(production.contains("protected_dir::write_atomic_in("));
        assert!(!production.contains("fs::write"));
    }

    #[test]
    fn a_new_record_names_this_process() {
        let own = crate::processes::own_process().expect("this process");
        let new = Record::new(Stage::Intended, false, None).expect("the SID of the account");
        assert_eq!(new.owner_process(), Some(own));
        let mut other = rec(Stage::Applied, true);
        other.owner_pid = Some(own.0.wrapping_add(4));
        other.owner_started = Some(1);
        let taken = other.with_stage(Stage::Restoring);
        assert_eq!(taken.owner_process(), Some(own));

        let dir = TempDir::new();
        assert!(save(&dir.0, &taken));
        assert!(same(&load_as(&dir.0, Some(ME)), &taken));
    }

    #[test]
    fn a_record_that_names_no_writer_still_loads() {
        let text = String::from_utf8(encode(&rec(Stage::Applied, true))).expect("utf8");
        assert!(!text.contains("owner_pid") && !text.contains("owner_started"));
        let owner_of = |text: &str| match parse(text.as_bytes(), ME) {
            Loaded::Ours(record) => Some(record.owner_process()),
            _ => None,
        };
        assert_eq!(owner_of(&text), Some(None));
        let with = |keys: &str| text.replacen('{', &format!("{{{keys},"), 1);
        assert_eq!(owner_of(&with(r#""owner_pid":7"#)), Some(None));
        assert_eq!(owner_of(&with(r#""owner_started":9"#)), Some(None));
        assert_eq!(
            owner_of(&with(r#""owner_pid":7,"owner_started":9"#)),
            Some(Some((7, 9)))
        );
        assert_eq!(owner_of(&with(r#""owner_name":1"#)), None);
    }
}
