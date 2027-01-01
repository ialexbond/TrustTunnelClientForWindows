//! Session overrides (E-11): one throwaway profile copy per spawn.
//!
//! The core reads every setting from its profile file and nothing else, so a setting that must
//! change for ONE session (HTTP/2 fallback, a Kill Switch carried over from the lost connection,
//! the local-network switch, IPv6 into the tunnel) has to reach it through a copy of the profile.
//! This module is the only place that builds that copy.
//!
//! Rules this module keeps:
//! - This module never writes the real profile. The password resolver it reads through moves a
//!   plain-text password into the protected store and strips it from the file (E-04); nothing
//!   else changes there. The copy lives in the protected runtime folder as
//!   `connect_override-<pid>-<n>.toml`, outside the data root, so the folder-as-truth adoption
//!   scan and the non-recursive watcher never see it.
//! - ONE copy carries the egress edits (`bound_if`, the DNS rider) and the session edits. No second
//!   copy is chained on top of the first.
//! - The copy is held by an [`OverrideCopy`] guard that the sidecar keeps; it is deleted when the
//!   sidecar is dropped, and leftovers are swept at app start (`net_egress::sweep_stale_overrides`).
//! - Overrides never lower the Kill Switch on their own: no code path writes
//!   `killswitch_enabled = false`, adds a port other than the DHCP ports 67 and 68 (E-18), or
//!   removes an excluded route other than the five LAN ranges the user's own switch controls and
//!   the IPv6 ranges `fc00::/7` (unique-local) and `fe80::/10` (link-local), which go only under
//!   the effective Kill Switch while the local network is not allowed (G-36-4); link-local goes
//!   only when every `[endpoint] addresses` entry is an IPv4 address (owner's `ipv4-server` choice,
//!   2026-10-26). `::1/128` and `ff00::/8` are never removed. They do change what a Kill Switch
//!   lets through (the DHCP ports of a forced one, the five LAN ranges when the local network is
//!   allowed) and, for HTTP/2, the protocol.
//! - The app's switch against DNS leaks (`AppSettings::dns_inside`) only ever writes
//!   `block_outside_dns = true`. The rule belongs to the core and goes with it.
//! - Only the copy's `[listener.tun]` routes change for the IPv6 close: no app-owned filter and no
//!   port. The closed ranges go into the routed set (an included route must contain them; the
//!   official default `2000::/3` does not, so they are added) and leave the excluded set. A copy that pii-gate-allow: the official default IPv6 route, not an address.
//!   names an IPv6 included route makes the fork's `with_windows_ipv6_protection` return the config
//!   unchanged, so it cannot add the ranges back.
//!
//! IPv6 housekeeping while link-local is closed (G-36-4). The core's Kill Switch block has no
//! protocol exception: it blocks any remote address in the routed set, any port, any protocol. The
//! only allowance it has, `killswitch_allow_ports`, is a local-port permit, and this module adds
//! only 67 and 68 to it (E-18). DHCPv6 uses client UDP 546 and server UDP 547: the client's
//! Solicit goes to `ff02::1:2` (inside `ff00::/8`, which stays outside the tunnel), but the
//! Advertise and Reply come from the server's link-local address. So DHCPv6 is affected only when
//! link-local is closed, and port 546 is not added. Router advertisements and neighbour answers
//! also come from link-local addresses and are blocked the same way. That is why link-local is
//! closed only for a server set by IPv4 address(es): the tunnel then never needs the card's IPv6,
//! and a server set by name or by an IPv6 address keeps its link-local path open.
//! - The core's defaults are read as the core reads them: an absent `killswitch_enabled` is OFF.
//! - D-29: the log never sees the password, a server name, a path or TOML error text.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use toml_edit::DocumentMut;

use crate::lifecycle::StepProtocol;
use crate::net_egress::EgressDecision;

/// The five private and link-local ranges behind the local-network switch (D-16, E-14). The same
/// strings as `lanRoutes.ts`. The core has no default list (an absent `excluded_routes` is empty),
/// so these are the app's own set.
pub const LAN_RANGES: [&str; 5] = [
    "10.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "224.0.0.0/3",
];

/// The two IPv6 half-space routes that put all global IPv6 into the tunnel (D-18).
pub const IPV6_TUNNEL_INCLUDED: [&str; 2] = [
    "::/1",
    "8000::/1", // pii-gate-allow: Required IPv6 half-space route, not a server address.
];

/// The IPv6 ranges that must stay outside the tunnel when the halves above are added (D-18).
pub const IPV6_LOCAL_EXCLUDED: [&str; 4] = ["::1/128", "fe80::/10", "ff00::/8", "fc00::/7"];

/// The IPv6 unique-local range: the home network's own addresses (a router reached by name on
/// OpenWrt, for example). Closed together with the IPv4 LAN while the switch is off (G-36-4).
pub const IPV6_ULA: &str = "fc00::/7";

/// The IPv6 link-local range. Closed only by the owner's rule for it (see the module doc).
pub const IPV6_LINK_LOCAL: &str = "fe80::/10";

/// The profile key by which the core loads and saves its TLS sessions in a file.
///
/// A server that resumes a saved session does not show its certificate again, so a session somebody
/// else put into that file would stand in for the certificate check, and the core would send the
/// password after it (SEC-BIND-01). The core also writes the file wherever the profile says, with
/// the rights of the app. The app never sets the key, so no copy keeps it.
pub const SESSION_CACHE_KEY: &str = "ssl_session_cache_path";

/// The IPv6 loopback and multicast ranges: always outside the tunnel, never removed.
pub const IPV6_LOCAL_KEPT: [&str; 2] = ["::1/128", "ff00::/8"];

/// The DHCP ports a forced Kill Switch must keep open (E-14). Never any other port (E-18).
pub const DHCP_PORTS: [i64; 2] = [67, 68];

/// Stable error code: a session override was required and the copy could not be made (FAIL-08).
pub const SESSION_OVERRIDE_FAILED: &str = "session-override-failed";

/// Stable error code (D-06): no password resolves for the profile on this computer (the file has
/// none and the store has no usable entry), so the core is not started. The value is itself the
/// status reason, the precheck skip code (E-06) and the walk reason.
pub const PROFILE_PASSWORD_MISSING: &str = "profile-password-missing";

/// Stable error code (SEC-BIND-01): the store has a password for the profile, but it was saved for
/// another server, so the file was changed outside the app and the password is held back. It goes
/// wherever [`PROFILE_PASSWORD_MISSING`] goes. The sentence differs: the user has to learn about the
/// change before typing the password, because typing it is what approves the new server.
pub const PROFILE_ENDPOINT_CHANGED: &str = "profile-endpoint-changed";

/// Why a profile has no password to connect with, in the code its refusal reports. `None`: it has one.
pub fn password_problem(resolved: &crate::profile_store::Resolved) -> Option<&'static str> {
    use crate::profile_store::Resolved;
    match resolved {
        Resolved::Password(_) => None,
        Resolved::Missing => Some(PROFILE_PASSWORD_MISSING),
        Resolved::HeldBack => Some(PROFILE_ENDPOINT_CHANGED),
    }
}

/// [`password_problem`] of the profile at `real_path`. A profile that cannot be read is `None` too:
/// that is for the spawn door to say.
fn no_password_code(real_path: &str) -> Option<&'static str> {
    let resolved = crate::profile_store::resolve(Path::new(real_path)).ok()?;
    password_problem(&resolved)
}

/// Stable skip code (E-07): the candidate's profile file is gone.
pub const PROFILE_MISSING: &str = "profile-missing";
/// Stable skip code (E-07): the candidate's profile file does not parse.
pub const PROFILE_INVALID: &str = "profile-invalid";

/// The protocol a profile names in `[endpoint] upstream_protocol`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileProtocol {
    Http2,
    Http3,
    /// `auto`, or the key is absent (the core's default).
    Auto,
    /// Any other value; left alone.
    Other,
}

/// The edits a session asks for on top of the user's profile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionOverrides {
    /// D-10: keep Kill Switch on for this session (and the DHCP ports with it).
    pub force_killswitch: bool,
    /// E-14: `Some(v)` copies the lost connection's local-network value into the session.
    pub lan_allowed: Option<bool>,
    /// D-07: the canonical path key of the one server that is tried over HTTP/2.
    pub http2_for: Option<String>,
    /// Set by a save-and-reconnect disconnect: the overrides may be taken over, once, by a connect
    /// to `session_key` (E-12). Reconnects by the app itself never look at it.
    pub carry_for_reconnect: bool,
    /// The canonical path key of the session the overrides were carried out of; only a connect to
    /// that same key may take them over (E-12, T-36-16).
    pub session_key: Option<String>,
    /// The profile values of the session the overrides were carried out of. Set only by a
    /// save-and-reconnect disconnect and spent by the connect that takes the carry; it is what the
    /// saved profile is compared with to tell what the save changed (G-36-4).
    pub carried_profile: Option<ProfileValues>,
    /// True only while the app's hold core is the live core (R-02, K2): its copy gets the top-level
    /// `connect_retry = "recovery"`, so the core waits in recovery with its block up instead of
    /// exiting after its attempts. Set only by `mark_hold_core_start`; never set by a user action
    /// and cleared by every constructor below, so no other spawn can inherit it.
    pub hold_core: bool,
    /// For one start of the hold core: the names of its server that cannot be looked up now, with
    /// the address of a last connection. Set by `prepare_spawn_config` on its own copy and never
    /// kept (D-29).
    pub lost_names: Vec<crate::commands::ping::LostName>,
}

/// The values the user controls in a profile file, read with the core's defaults. Used to tell what
/// a save changed (G-36-4): they describe the real file, never a spawn copy.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileValues {
    pub killswitch: bool,
    pub lan_allowed: bool,
    pub protocol: ProfileProtocol,
}

/// What the spawned profile says, read with the core's defaults. `profile` is the exception: it
/// holds the real profile's own values, the other fields describe the spawned copy.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionFacts {
    pub profile: ProfileValues,
    pub killswitch: bool,
    pub protocol: ProfileProtocol,
    pub lan_allowed: bool,
    pub ipv6_routed: bool,
    pub has_dns_upstreams: bool,
    pub change_system_dns: bool,
    /// The session switched Kill Switch on although the profile had it off.
    pub killswitch_forced: bool,
}

/// What `apply_session_overrides` changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppliedOverrides {
    pub changed: bool,
    pub killswitch_forced: bool,
    pub http2_applied: bool,
    pub ipv6_added: bool,
    /// The IPv6 local ranges are in the routed set and out of the excluded set of the copy (G-36-4).
    pub ipv6_local_closed: bool,
    /// The copy dropped a `connect_retry` key of the saved profile: only the hold core may wait in
    /// recovery (T-40-37).
    pub connect_retry_removed: bool,
}

/// RAII guard for one override copy: removes the file when dropped. The sidecar holds it, so the
/// copy lives exactly as long as the core that reads it.
#[derive(Debug)]
pub struct OverrideCopy(PathBuf);

impl OverrideCopy {
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A guard over an existing file, for the tests of the code that releases it.
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for OverrideCopy {
    fn drop(&mut self) {
        // Nothing is logged: the path names a password-bearing file (D-29).
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What to spawn the core with.
#[derive(Debug)]
pub struct PreparedSpawn {
    /// The profile path for `-c`: the real file, or the copy.
    pub spawn_path: String,
    /// The copy guard when a copy was made; move it into the sidecar.
    pub copy: Option<OverrideCopy>,
    /// Facts of the profile actually spawned; `None` when it could not be read. The spawn doors
    /// record them in the session context.
    pub facts: Option<SessionFacts>,
    /// The adapter the copy tells the core to take (`bound_if`), when the egress guard named one.
    pub bound_if: Option<u32>,
}

/// Overrides and facts of the live session (E-11, E-12): one value in `AppState`, so later plans
/// add the walk fields here instead of growing `AppState`. No secret and no path lives in it: only
/// booleans, an enum and canonical path keys (D-29).
#[derive(Debug, Default)]
pub struct SessionContext {
    pub overrides: SessionOverrides,
    /// What the last spawn actually started with; `None` until a core has been spawned.
    pub facts: Option<SessionFacts>,
    /// The endpoint-contact facts of the newest core, written by its reader task and read by the
    /// walk's 5 s rule (FAIL-07).
    pub contact: CoreContact,
    /// Notes the next outcome plate carries (D-11, E-15). Set by the spawn that earned them and by
    /// the walk's terminal arm, taken and cleared by the notification writer. Wire keys only, never
    /// text (D-29).
    pub pending_notes: Vec<crate::notify::PlateNote>,
    /// E-15 / D-14: a real failover walk is running, so the notification writer keeps the plates of
    /// its intermediate candidates silent. Raised at the walk start, dropped when the walk ends and
    /// by any user connect or disconnect (the user's action wins).
    pub notify_hold: bool,
    /// D-15: what the last real walk tried and why each server failed. Cleared by every user
    /// connect and disconnect, so a new session never shows the report of an older one.
    pub walk_report: Option<WalkReport>,
    /// Why the newest reconnect attempt ended (one of the `ATTEMPT_*` codes). Written by the
    /// attempt itself and read by the walk when it records the step; `None` before any attempt.
    pub last_attempt_failure: Option<&'static str>,
    /// The walk that is running has another server to go to after the one it is connecting now
    /// (`lifecycle::another_server_left`). Read by the gate when nothing came back through the VPN.
    pub another_server_left: bool,
    /// D-17: the live session was started without a window (tray connect). Its Connected plate
    /// carries the DNS note instead of the window dialog. Set by the tray door, cleared by the
    /// window door and spent on the session's terminal edge. A bool only (D-29).
    pub windowless_connect: bool,
    /// D-12: when the previous core's exit finished inside a supervised respawn, so the next core's
    /// TUN-listener-ready line can report how long no core held the Kill Switch filters. Taken and
    /// cleared by the first listener line, and cleared by every user connect and disconnect (a
    /// stamp left by a failed respawn must not turn into a bogus gap for a later session).
    pub last_core_exit_at: Option<Instant>,
    /// When the delay-green gate of the newest core confirmed that traffic flows. Written by the
    /// gate, read by the monitor's fresh-HTTP/3 check, cleared by every spawn record, so a core
    /// whose traffic was never confirmed (the gate fell back at its cap) never earns the fast check.
    pub traffic_confirmed_at: Option<Instant>,
    /// When the newest core said it lost its endpoint and is recovering (`VPN_SS_WAITING_RECOVERY`
    /// or `VPN_SS_RECOVERING`). Set by the sidecar reader, cleared by the core's own CONNECTED line
    /// and by every spawn record. An instant only (D-29).
    pub core_recovering_since: Option<Instant>,
    /// Owner check V1 (2026-11-14): when the newest core said it is recovering, on ANY protocol.
    /// Unlike `core_recovering_since` it survives the monitor keeping the session on a passing
    /// probe: a probe endpoint the routing sends direct (Yandex in the Russian direct list) passes
    /// without the tunnel, so only the core's own CONNECTED line and a new core end it. An instant
    /// only (D-29).
    pub core_down_since: Option<Instant>,
    /// Owner leak test (2026-11-15, S-netchange): when the newest core last wrote its own CONNECTED
    /// line. Only the sidecar reader sets it, never a passing probe, so the network-return wait can
    /// tell a core that reconnected by itself from one that is still recovering. Cleared by every
    /// spawn record. An instant only (D-29).
    pub core_connected_line_at: Option<Instant>,
    /// CORE-H3-02: `(connection_generation, restarts used)` of the handshake-stall watch. Keyed by
    /// generation, so only a new user connect brings a fresh budget and the restart cannot loop.
    pub stall_restart_ledger: (u64, u32),
    /// CONN-DNS-03: the same for the restart on silent names next to AdGuard.
    pub silent_names_restart_ledger: (u64, u32),
    /// CONN-DNS-04: the connect of this generation took over from a session that was connected
    /// (`AppState::note_takeover`).
    pub takeover_generation: Option<u64>,
    /// CORE-H3-01: the newest core reported a recovery (`VPN_SS_WAITING_RECOVERY` or
    /// `VPN_SS_RECOVERING`) and has not reported CONNECTED since. Cleared by every spawn record.
    pub core_in_recovery: bool,
    /// CORE-H3-01 (assumption A7): the newest core spawned with HTTP/3 recovered its endpoint
    /// without a new ping, so it reconnected over HTTP/2. Set by `note_core_protocol_event`,
    /// cleared by every spawn record. A bool only (D-29).
    pub core_runs_http2_after_recovery: bool,
    /// CORE-H3-01: a «Using endpoint» line (a new ping) came in during the current recovery.
    /// Cleared by every spawn record.
    pub endpoint_chosen_since_recovery: bool,
    /// D-07: the drop that has been declared and not yet settled. Opened at the declaration,
    /// closed once at the walk's landing, at a give-up or at a user disconnect. Ids, codes and
    /// numbers only (D-29, E-08). A walk respawn is inside the drop, so `record_spawn` keeps it.
    pub(crate) drop_draft: Option<crate::drop_journal::DropDraft>,
    /// D-07: when the newest `Connected` edge fired, so a drop can say how long the connection had
    /// lasted. An instant only (D-29). A walk respawn keeps it until the next Connected edge.
    pub session_connected_at: Option<Instant>,
    /// D-21: when the current protocol phase began: set with `session_connected_at` at every
    /// Connected edge and again at the CORE-H3-01 mark, so a length reported after the core moved
    /// itself to HTTP/2 counts the HTTP/2 phase only. An instant only (D-29).
    pub phase_started_at: Option<Instant>,
    /// E-01 (LC-01, LC-03): a restart the app is causing on purpose, for the live session. While
    /// it is in progress a declared drop opens no draft, the walk tries only the same server and
    /// the HTTP/3 record is not written. It ends when its reconnect lands or fails, not by a clock;
    /// its entry is written then. A canonical path key, flags, instants and a draft of ids and
    /// codes only (D-29).
    pub(crate) planned_restart: Option<PlannedRestart>,
    /// D-07 (clarified 2026-10-28): the pid of the core whose own recovery opened the open drop
    /// draft. Only that core's CONNECTED line closes the draft as recovered. A pid only (D-29).
    pub(crate) self_recovery_pid: Option<u32>,
    /// DD-07: how many drop drafts were stored in this app run. The monitor compares it at the end
    /// of a failed-probe run with its value at the start: a changed count means a drop already
    /// tells that story, so no near-drop is written for it. A counter only (D-29).
    pub drop_opened_seq: u64,
    /// DET-03: the first failed probe of the monitor's current run, mirrored here so a draft opened
    /// on another task (a core self-recovery, a core exit, the uplink fast path) is dated from the
    /// run start. Written by the monitor whenever its run anchor changes. An instant only (D-29).
    pub probe_run_since: Option<Instant>,
    /// D-10: the status reached `Connected` at least once in this session. Set by
    /// `note_core_connected` and `note_session_connected`, cleared at the next user connect. A
    /// session that never connected never holds the Kill Switch block after a give-up.
    pub session_connected_once: bool,
    /// When the newest hold core was started (A2): the one clock of the hold-core restart limit,
    /// read through `kill_switch_hold::stuck_restart_allowed`. Written only by
    /// `mark_hold_core_start`.
    pub hold_core_started_at: Option<Instant>,
    /// The adapters this PC went out through when the newest hold core was started: the core keeps
    /// the one it found then. Interface numbers only (D-29).
    pub(crate) hold_core_ways_out: crate::net_egress::WaysOut,
    /// The useless runs of the core in a row, see `note_run_lost`. A canonical path key and a number
    /// only (D-29).
    pub(crate) useless_runs: Option<UselessRuns>,
    /// What had come through the adapter of the newest core when that core stayed after a loss: its
    /// next run is counted from there.
    pub(crate) kept_core_octets: u64,
}

/// How many runs of the core in a row were useless, and which server the last one was with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UselessRuns {
    path_key: String,
    num: crate::lifecycle::UselessRuns,
}

/// A run of the core is useless when its tunnel breaks this soon after it connected...
const USELESS_RUN_MAX_AGE: Duration = Duration::from_secs(180);
/// ...and less than this has come through it.
const USELESS_RUN_MAX_BYTES: u64 = 1024 * 1024;

/// The run of the core with the server `path_key` is over. Returns how many runs in a row, this one
/// included, were useless.
///
/// `tunnel_lost`: the network of the PC was fine and the core was alive, only the tunnel carried
/// nothing any more. Any other end starts the count again, and so does a run that was of use.
/// `received`: how much had come through its adapter; an unknown number is no proof.
pub(crate) fn note_run_lost(
    ctx: &mut SessionContext,
    path_key: &str,
    tunnel_lost: bool,
    received: Option<u64>,
    now: Instant,
) -> crate::lifecycle::UselessRuns {
    let short = ctx
        .session_connected_at
        .is_some_and(|at| now.saturating_duration_since(at) < USELESS_RUN_MAX_AGE);
    let empty = received
        .map(|bytes| bytes.saturating_sub(ctx.kept_core_octets))
        .is_some_and(|bytes| bytes < USELESS_RUN_MAX_BYTES);
    if !(tunnel_lost && short && empty) {
        ctx.useless_runs = None;
        return crate::lifecycle::UselessRuns::default();
    }
    let (same, all) = match &ctx.useless_runs {
        Some(runs) if runs.path_key == path_key => (runs.num.same, runs.num.all),
        Some(runs) => (0, runs.num.all),
        None => (0, 0),
    };
    let num = crate::lifecycle::UselessRuns {
        same: same.saturating_add(1),
        all: all.saturating_add(1),
    };
    ctx.useless_runs = Some(UselessRuns {
        path_key: path_key.to_string(),
        num,
    });
    num
}

/// `last_attempt_failure`: the server gave no first answer within the step's limit (FAIL-07).
pub const ATTEMPT_NO_ANSWER: &str = "no-answer";
/// `last_attempt_failure`: the spawned core exited before it connected.
pub const ATTEMPT_CORE_EXITED: &str = "core-exited";
/// `last_attempt_failure`: no core was stored (the spawn failed or a newer session took the slot).
pub const ATTEMPT_SPAWN_FAILED: &str = "spawn-failed";
/// `last_attempt_failure`: the status went terminal; the recorded core reason says which kind.
pub const ATTEMPT_TERMINAL_STATUS: &str = "terminal-status";
/// `last_attempt_failure`: the core stayed alive but traffic never became ready (the gate's cap, or
/// the 55 s backstop).
pub const ATTEMPT_NO_TRAFFIC: &str = "no-traffic";

/// One tried step of a walk, as the report keeps it (D-15). Only an id and fixed codes: the screen
/// resolves the name from the id, and no text of the core reaches here (E-16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkReportStep {
    /// The manifest id of the server this step tried; `None` when the manifest no longer has it.
    pub config_id: Option<String>,
    /// The step was the HTTP/2 attempt (D-07).
    pub http2: bool,
    /// One of the stable report reason codes (see `walk_step_reason`).
    pub reason: &'static str,
}

/// What one walk did, kept in the live session for the «could not connect» plate and for
/// «Повторить» (D-15). `origin_path` is the lost server's profile path: it stays inside Rust and
/// is never part of the payload (E-16).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalkReport {
    pub origin_path: String,
    pub origin_id: Option<String>,
    /// The walk started with Kill Switch forced on (D-10). A retry applies it again.
    pub started_with_killswitch: bool,
    /// The local-network value that went with the forced Kill Switch (E-14).
    pub lan_allowed: Option<bool>,
    pub steps: Vec<WalkReportStep>,
    /// Every planned step failed (FAIL-05); false for a walk that landed or was cut short.
    pub exhausted: bool,
}

/// One step of the report as it crosses IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WalkReportStepPayload {
    pub config_id: Option<String>,
    pub http2: bool,
    pub reason: &'static str,
}

/// The report as it crosses IPC (E-16): ids and codes, nothing else. Built from `WalkReport`, so
/// the origin path has no field to travel in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WalkReportPayload {
    pub exhausted: bool,
    pub origin_id: Option<String>,
    pub steps: Vec<WalkReportStepPayload>,
}

impl From<&WalkReport> for WalkReportPayload {
    fn from(report: &WalkReport) -> Self {
        WalkReportPayload {
            exhausted: report.exhausted,
            origin_id: report.origin_id.clone(),
            steps: report
                .steps
                .iter()
                .map(|step| WalkReportStepPayload {
                    config_id: step.config_id.clone(),
                    http2: step.http2,
                    reason: step.reason,
                })
                .collect(),
        }
    }
}

/// The stable report reason of one tried step (D-15). Pure, and the only place the codes are
/// chosen, so the screen's table of texts has one list to cover.
///
/// A skipped profile (E-07) says so first. A core reason recorded by the attempt counts only when
/// the attempt ended on a terminal status: the slot also holds causes of older attempts, and those
/// must not colour a step that simply got no answer. Anything the app cannot place is `other`.
pub fn walk_step_reason(
    precheck: Option<&'static str>,
    attempt_failure: Option<&'static str>,
    recorded: Option<&str>,
) -> &'static str {
    if let Some(code) = precheck {
        return code;
    }
    // The respawn bails without a status and without a child when the forced edit fails, so the
    // attempt ends as `spawn-failed`; the recorded cause is the only place the diagnosis lives.
    // The slot is cleared at the start of every attempt, so this is the failure of THIS one.
    if recorded == Some(SESSION_OVERRIDE_FAILED) {
        return "protection-failed";
    }
    if recorded == Some(PROFILE_PASSWORD_MISSING) {
        return PROFILE_PASSWORD_MISSING;
    }
    if recorded == Some(PROFILE_ENDPOINT_CHANGED) {
        return PROFILE_ENDPOINT_CHANGED;
    }
    // The spawn door's refusal of a profile it cannot read (a file changed after the precheck):
    // the same skip codes, never a failed protection.
    if recorded == Some(PROFILE_MISSING) {
        return PROFILE_MISSING;
    }
    if recorded == Some(PROFILE_INVALID) {
        return PROFILE_INVALID;
    }
    if attempt_failure == Some(ATTEMPT_TERMINAL_STATUS) {
        if let Some(cause) = recorded {
            return match cause {
                crate::lifecycle::CORE_AUTH_FAILED_REASON
                | crate::lifecycle::AUTHORIZATION_FAILED_PHRASE => "auth-failed",
                crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON
                | crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON => "certificate-failed",
                crate::lifecycle::ADAPTER_CREATION_FAILED_REASON => "adapter-failed",
                SESSION_OVERRIDE_FAILED => "protection-failed",
                crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON
                | crate::lifecycle::CORE_SERVER_UNREACHABLE_HTTP2_REASON
                | crate::lifecycle::CORE_SERVER_SILENT_HTTP2_REASON => "server-unreachable",
                _ => "other",
            };
        }
        return "other";
    }
    match attempt_failure {
        Some(ATTEMPT_NO_ANSWER) => "no-answer",
        // The core ends over a certificate it does not trust. The server was there.
        Some(ATTEMPT_CORE_EXITED)
            if recorded == Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON) =>
        {
            "certificate-failed"
        }
        Some(ATTEMPT_CORE_EXITED) => "server-unreachable",
        Some(ATTEMPT_NO_TRAFFIC) => "no-traffic",
        _ => "other",
    }
}

/// Start the report of a real walk from the walk-start overrides (D-10, E-14): they already hold
/// the lost session's Kill Switch and local-network value, so the report records what the walk
/// really started with.
pub fn begin_walk_report(ctx: &mut SessionContext, origin_path: &str, origin_id: Option<String>) {
    ctx.walk_report = Some(WalkReport {
        origin_path: origin_path.to_string(),
        origin_id,
        started_with_killswitch: ctx.overrides.force_killswitch,
        lan_allowed: ctx.overrides.lan_allowed,
        steps: Vec::new(),
        exhausted: false,
    });
}

/// Add one tried step to the live report; nothing happens when the report was cleared meanwhile.
pub fn push_walk_step(ctx: &mut SessionContext, step: WalkReportStep) {
    if let Some(report) = ctx.walk_report.as_mut() {
        report.steps.push(step);
    }
}

/// Close the report when the walk returns, and say how many steps it holds. `None` when the report
/// was cleared meanwhile (a user connect or disconnect won): there is nothing to close.
pub fn finish_walk_report(ctx: &mut SessionContext, exhausted: bool) -> Option<(usize, bool)> {
    let report = ctx.walk_report.as_mut()?;
    report.exhausted = exhausted;
    Some((report.steps.len(), report.exhausted))
}

/// What the next «Повторить» walk starts with: the Kill Switch of the lost session (D-10), taken
/// from the report and not from the last candidate's profile.
pub fn retry_overrides(report: &WalkReport) -> SessionOverrides {
    if report.started_with_killswitch {
        SessionOverrides {
            force_killswitch: true,
            lan_allowed: report.lan_allowed,
            ..SessionOverrides::default()
        }
    } else {
        SessionOverrides::default()
    }
}

/// What the newest core process said about its endpoint contact (FAIL-07, E-08, E-09). Keyed by
/// pid, so a record that belongs to an earlier core can never start a clock for the next one: a
/// restart (the next walk candidate, the adapter retry) is a new pid and starts clean. Only
/// instants, flags and a round trip live here: no line text, no name, no path (D-29).
#[derive(Debug, Default, Clone, Copy)]
pub struct CoreContact {
    pub pid: Option<u32>,
    /// When the core logged the start of its endpoint contact.
    pub started_at: Option<Instant>,
    /// The core logged the endpoint handshake line.
    pub answered: bool,
    /// The core logged its endpoint choice: the server answered its ping (CORE-H3-02).
    pub endpoint_chosen: bool,
    /// The round trip to that endpoint in ms, as the core measured it outside the tunnel. The one
    /// source of the ping of a connected server, for the notification and for the window.
    pub ping_ms: Option<u32>,
    /// The handshake-stall watch stopped this core to restart it, so its exit belongs to that
    /// restart and must not end the session (CORE-H3-02).
    pub stall_restart: bool,
}

/// The core log lines the 5 s rule and the handshake-stall watch listen to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactLine {
    /// «VPNCORE vpn_connect: [N] ...»: the core starts talking to the endpoint.
    Start,
    /// «VPNCORE pinger_handler: [N] Using endpoint: ...»: the server answered the core's ping and
    /// the core goes on to open the session with it (CORE-H3-02).
    EndpointChosen { ping_ms: Option<u32> },
    /// «Successfully connected to endpoint»: the server answered.
    Answered,
}

/// Feed one core line of process `pid` into the contact record.
///
/// A start line of a core that does not own the record replaces it (new core, new clock); a repeat
/// start line of the owner keeps the first instant, so a core that logs the opener again inside
/// its own recovery cannot postpone the verdict. An answer counts only for the owner: the core
/// logs the start before it can answer, so an answer with no record is noise. The endpoint choice
/// follows the same owner rule.
///
/// Returns true exactly once per core: for its FIRST endpoint choice, the moment the
/// handshake-stall watch is armed (CORE-H3-02). A later choice inside the core's own recovery
/// arms nothing.
pub fn observe_contact(
    contact: &mut CoreContact,
    pid: u32,
    line_kind: ContactLine,
    now: Instant,
) -> bool {
    match line_kind {
        ContactLine::Start => {
            if contact.pid != Some(pid) {
                *contact = CoreContact {
                    pid: Some(pid),
                    started_at: Some(now),
                    ..CoreContact::default()
                };
            } else if contact.started_at.is_none() {
                contact.started_at = Some(now);
            }
            false
        }
        ContactLine::EndpointChosen { ping_ms } => {
            if contact.pid != Some(pid) {
                return false;
            }
            if ping_ms.is_some() {
                contact.ping_ms = ping_ms;
            }
            !std::mem::replace(&mut contact.endpoint_chosen, true)
        }
        ContactLine::Answered => {
            if contact.pid == Some(pid) {
                contact.answered = true;
            }
            false
        }
    }
}

/// Did the handshake-stall watch stop `pid`'s core for a restart? Read by that core's exit: the
/// restart owns the session then, and the exit must neither end it nor start a supervisor
/// (CORE-H3-02). False for any other core.
pub fn stopped_for_stall_restart(contact: &CoreContact, pid: u32) -> bool {
    contact.pid == Some(pid) && contact.stall_restart
}

/// How long ago `pid`'s core started its endpoint contact, and whether it has answered. `(None,
/// false)` when the record belongs to another core, so the verdict waits instead of judging a
/// core by the clock of its predecessor.
pub fn contact_elapsed(contact: &CoreContact, pid: u32, now: Instant) -> (Option<Duration>, bool) {
    if contact.pid != Some(pid) {
        return (None, false);
    }
    (
        contact.started_at.map(|t| now.saturating_duration_since(t)),
        contact.answered,
    )
}

/// Remember what the spawn just started with, replacing the previous record.
pub fn record_spawn(ctx: &mut SessionContext, facts: Option<SessionFacts>) {
    ctx.facts = facts;
    // The stamps describe one core process: a newer core starts from nothing.
    ctx.traffic_confirmed_at = None;
    ctx.core_recovering_since = None;
    ctx.core_down_since = None;
    ctx.core_connected_line_at = None;
    ctx.core_in_recovery = false;
    ctx.core_runs_http2_after_recovery = false;
    ctx.endpoint_chosen_since_recovery = false;
    // D-07: the core that owned a self-recovery draft is gone. The draft stays: the walk closes it.
    ctx.self_recovery_pid = None;
    ctx.kept_core_octets = 0;
}

/// D-07: store a freshly declared drop. Returns false and keeps the first one when a draft is open
/// already, so a second declaration of the same drop never opens another summary. Inside a
/// planned-restart window (E-01) nothing is stored: the planned entry is the summary. The draft's
/// own opening instant is the clock, so the rule needs no extra argument.
pub(crate) fn open_drop(ctx: &mut SessionContext, draft: crate::drop_journal::DropDraft) -> bool {
    if ctx.drop_draft.is_some() || in_planned_restart(ctx, draft.opened_instant) {
        return false;
    }
    ctx.drop_draft = Some(draft);
    // DD-07: the monitor reads this count to tell that a drop opened during a failed-probe run.
    ctx.drop_opened_seq = ctx.drop_opened_seq.saturating_add(1);
    true
}

/// D-07 (LC-08): the last step of a declaration, under one lock. A declaration checks for an open
/// draft, builds its own draft outside the lock (the manifest is read), then stores it. A core
/// recovery line handled in between opens a self-recovery draft; storing would then be refused
/// and the declarer's cause lost, while the core's own CONNECTED line would later close the drop
/// as recovered in place while the walk still runs. So when a draft is open by now, the
/// declaration adopts it here instead: its cause wins and the core no longer owns it. Returns
/// true when the declaration's own draft was stored.
pub(crate) fn open_or_adopt_drop(
    ctx: &mut SessionContext,
    draft: crate::drop_journal::DropDraft,
) -> bool {
    let cause = draft.cause;
    let opened = draft.opened_instant;
    if open_drop(ctx, draft) {
        return true;
    }
    adopt_drop(ctx, cause, Some(opened));
    false
}

/// DET-03: the instant a draft opened now is dated from: the earlier of the opener's own symptom
/// and the start of the monitor's current run of failed probes, so every opener (the monitor's
/// declaration, the uplink fast path, a core self-recovery, a core exit) dates one event from the
/// same first failed probe. A run anchor from before this session's Connected edge belongs to an
/// older session and is not used.
pub(crate) fn draft_symptom(ctx: &SessionContext, given: Option<Instant>) -> Option<Instant> {
    let run = ctx.probe_run_since.filter(|since| {
        ctx.session_connected_at
            .is_none_or(|connected| *since >= connected)
    });
    crate::connectivity::first_symptom(&[given, run])
}

/// D-07: take the open draft, if any. Every closing site goes through this, so a draft is
/// recorded once whichever site reaches it first.
pub(crate) fn take_drop(ctx: &mut SessionContext) -> Option<crate::drop_journal::DropDraft> {
    // A closed drop leaves no owner behind.
    ctx.self_recovery_pid = None;
    ctx.drop_draft.take()
}

/// D-07 (clarified 2026-10-28): the core of the current session said it is recovering. Opens the
/// draft of a self-recovery and records which core owns it. Opens nothing when a draft is already
/// open (one interruption, one summary), before the session ever connected (no session to lose) or
/// inside a planned restart (E-01: the planned entry is the summary).
pub(crate) fn open_self_recovery(
    ctx: &mut SessionContext,
    draft: crate::drop_journal::DropDraft,
    pid: u32,
    now: Instant,
) -> bool {
    if ctx.session_connected_at.is_none() || in_planned_restart(ctx, now) {
        return false;
    }
    if !open_drop(ctx, draft) {
        return false;
    }
    ctx.self_recovery_pid = Some(pid);
    true
}

/// D-07: the CONNECTED line of core `pid` ends its own recovery. Returns the draft only when that
/// core opened it; a draft opened by the monitor, the exit path or an earlier core stays open for
/// the walk's landing.
pub(crate) fn take_self_recovery(
    ctx: &mut SessionContext,
    pid: u32,
) -> Option<crate::drop_journal::DropDraft> {
    if ctx.self_recovery_pid != Some(pid) {
        return None;
    }
    take_drop(ctx)
}

/// D-07: a declaration (the monitor, the uplink-loss path, an unexpected core exit) meets an open
/// draft. Returns true when a draft is open, so the caller opens no second one. A draft that came
/// from a core's own recovery changes hands: the declarer's cause replaces core recovery, the
/// opening instant stays (the gone time runs from the first symptom) and the core's CONNECTED line
/// no longer closes it. A draft another declaration opened keeps its cause, and so does one that a
/// restart of the server from the panel made: that is where the loss came from, however it ends.
pub(crate) fn adopt_drop(
    ctx: &mut SessionContext,
    cause: crate::drop_journal::DropCause,
    first_symptom: Option<Instant>,
) -> bool {
    let adopted = ctx.self_recovery_pid.take().is_some();
    match ctx.drop_draft.as_mut() {
        Some(draft) => {
            if adopted && draft.cause != crate::drop_journal::DropCause::ServerRestarted {
                draft.cause = cause;
            }
            // DD-08: the declaration may know an earlier symptom than the draft's own opening (the
            // run of failed probes began before the core said it recovers), so the opening moves
            // back to it; it never moves forward. One event, one number.
            if let Some(symptom) = first_symptom {
                draft.start_no_later_than(symptom);
            }
            true
        }
        None => false,
    }
}

/// D-07: is a session-end line due for a session the user ends at `now`? Only a session that was
/// connected, has no drop draft open (the draft's summary is the line then) and is outside the
/// planned-restart window (the planned entry is the line). Returns the protocol in use and the
/// session length in seconds. Read before the facts are cleared.
pub(crate) fn session_end_due(
    ctx: &SessionContext,
    now: Instant,
) -> Option<(Option<crate::drop_journal::ProtocolInUse>, u64)> {
    if ctx.drop_draft.is_some() || in_planned_restart(ctx, now) {
        return None;
    }
    let secs = session_secs_at(ctx, now)?;
    let protocol = ctx
        .facts
        .as_ref()
        .and_then(|facts| protocol_in_use(facts, ctx.core_runs_http2_after_recovery));
    Some((protocol, secs))
}

/// D-07: the session is over (a give-up closed it), so a later user disconnect has no line to
/// write.
pub(crate) fn note_session_ended(ctx: &mut SessionContext) {
    ctx.session_connected_at = None;
    ctx.phase_started_at = None;
}

/// D-07: the newest `Connected` edge happened at `now`.
pub(crate) fn note_session_connected(ctx: &mut SessionContext, now: Instant) {
    ctx.session_connected_at = Some(now);
    ctx.phase_started_at = Some(now);
    ctx.session_connected_once = true;
}

/// A2 / D-09: a hold core is about to be started. The one place that marks the session's live core
/// as the hold core and stamps the start time the 300 s restart limit reads. Every start stamps it,
/// the first one included (it is never refused, but a crash right after it must wait the full
/// interval); nothing else writes a `Some` into the stamp.
pub(crate) fn mark_hold_core_start(
    ctx: &mut SessionContext,
    now: Instant,
    ways_out: crate::net_egress::WaysOut,
) {
    ctx.overrides.hold_core = true;
    ctx.hold_core_started_at = Some(now);
    ctx.hold_core_ways_out = ways_out;
}

/// D-21: the protocol changed at `now` (the CORE-H3-01 mark): a new phase begins, the session's own
/// start stays.
pub(crate) fn note_protocol_phase(ctx: &mut SessionContext, now: Instant) {
    ctx.phase_started_at = Some(now);
}

/// D-07 / D-21: whole seconds the current protocol phase had lasted at `now`, counted from the last
/// protocol change or else from the connect; `None` when no Connected edge was seen.
pub(crate) fn session_secs_at(ctx: &SessionContext, now: Instant) -> Option<u64> {
    let connected = ctx.session_connected_at?;
    let start = ctx.phase_started_at.unwrap_or(connected);
    Some(now.saturating_duration_since(start).as_secs())
}

/// E-01: how long an announced restart whose reconnect has not begun keeps the automatic reactions
/// quiet. It is a backstop only (LC-01): once a core is spawned for the reconnect the window lasts
/// until that reconnect lands or fails, however long the server takes, and a landing or a failure
/// ends it at once. Without a backstop a reconnect that never started (the save failed, another
/// flow held it) would mute every real drop of the session.
pub(crate) const PLANNED_RESTART_WINDOW: Duration = Duration::from_secs(120);

/// E-01 (LC-01, LC-03): a restart the app is causing on purpose, for the live session.
#[derive(Debug, Clone)]
pub(crate) struct PlannedRestart {
    /// The canonical key of the live session's profile at the announcement. A connect of another
    /// server ends the restart, and a Connected edge of another server closes it unrecorded.
    pub(crate) session_key: String,
    /// The backstop for a reconnect that never begins.
    pub(crate) until: Instant,
    /// The session was connected at the announcement, so its next Connected or Error edge is the
    /// reconnect's. An announcement during a connect waits for a spawn instead: that connect's own
    /// Connected edge is not the reconnect.
    pub(crate) connected_at_announce: bool,
    /// A core was spawned after the announcement: the reconnect has begun.
    pub(crate) respawned: bool,
    /// The planned entry, recorded when the restart ends. Opened at the announcement.
    pub(crate) draft: crate::drop_journal::DropDraft,
}

impl PlannedRestart {
    pub(crate) fn new(
        session_key: String,
        draft: crate::drop_journal::DropDraft,
        connected_at_announce: bool,
        now: Instant,
    ) -> Self {
        Self {
            session_key,
            until: now + PLANNED_RESTART_WINDOW,
            connected_at_announce,
            respawned: false,
            draft,
        }
    }

    fn active(&self, now: Instant) -> bool {
        self.respawned || now < self.until
    }

    fn begun(&self) -> bool {
        self.connected_at_announce || self.respawned
    }
}

/// E-01: a restart the app is about to cause. A second announcement replaces the first: the later
/// restart is the one in progress.
pub(crate) fn begin_planned_restart(ctx: &mut SessionContext, planned: PlannedRestart) {
    ctx.planned_restart = Some(planned);
}

/// E-01: is a planned restart in progress at `now`?
pub(crate) fn in_planned_restart(ctx: &SessionContext, now: Instant) -> bool {
    ctx.planned_restart
        .as_ref()
        .is_some_and(|planned| planned.active(now))
}

/// R2-02: the reconnect an announcement of `cause` was made for did not start (the session left
/// `connected` / `connecting` while the announcing step ran, so the window would hide the drop in
/// progress and record its recovery as planned). The window of that cause is closed with nothing
/// written, whether or not a core was spawned since: the spawn was not the planned reconnect. A
/// window of another cause is the other restart's and stays. Returns whether one was closed.
pub(crate) fn withdraw_planned_restart(
    ctx: &mut SessionContext,
    cause: crate::drop_journal::DropCause,
) -> bool {
    if ctx
        .planned_restart
        .as_ref()
        .is_some_and(|planned| planned.draft.cause == cause)
    {
        ctx.planned_restart = None;
        return true;
    }
    false
}

/// LC-01: a core was spawned. Inside the window the reconnect has begun and the window now lasts
/// until it lands or fails; a window that ran out before any spawn is dropped here, so a later
/// spawn can never bring it back.
pub(crate) fn note_planned_respawn(ctx: &mut SessionContext, now: Instant) {
    match ctx.planned_restart.as_mut() {
        Some(planned) if planned.active(now) => planned.respawned = true,
        Some(_) => ctx.planned_restart = None,
        None => {}
    }
}

/// LC-01 / LC-03: a status edge `prev` -> `next` of the session whose profile key is `live_key`.
/// The Connected edge of the begun reconnect lands the restart and the Error edge fails it; both
/// end the window and hand back its draft. A Connected edge of another server ends the window with
/// nothing to record. A window that ran out is dropped.
pub(crate) fn planned_end_on_status(
    ctx: &mut SessionContext,
    prev: crate::commands::vpn::VpnStatus,
    next: crate::commands::vpn::VpnStatus,
    live_key: Option<&str>,
    now: Instant,
) -> Option<(
    crate::drop_journal::DropDraft,
    crate::drop_journal::PlannedEnd,
)> {
    use crate::commands::vpn::VpnStatus;
    use crate::drop_journal::PlannedEnd;
    let planned = ctx.planned_restart.as_ref()?;
    if !planned.active(now) {
        ctx.planned_restart = None;
        return None;
    }
    if prev == next {
        return None;
    }
    let end = match next {
        VpnStatus::Connected => PlannedEnd::Landed,
        VpnStatus::Error => PlannedEnd::Failed,
        _ => return None,
    };
    if !planned.begun() {
        return None;
    }
    let planned = ctx.planned_restart.take()?;
    (live_key == Some(planned.session_key.as_str())).then_some((planned.draft, end))
}

/// LC-01: a user disconnect ends the planned restart, except the disconnect leg of a
/// save-and-reconnect of the same server (`carried`), which is the planned reconnect itself.
pub(crate) fn planned_end_on_user_disconnect(
    ctx: &mut SessionContext,
    carried: bool,
    now: Instant,
) -> Option<crate::drop_journal::DropDraft> {
    if carried {
        return None;
    }
    let planned = ctx.planned_restart.take()?;
    planned.active(now).then_some(planned.draft)
}

/// LC-01: a connect of another server (window, tray, auto-connect, auto-switch) ends the planned
/// restart of the session it replaces. A connect of the same server is the planned reconnect.
pub(crate) fn planned_end_on_connect(
    ctx: &mut SessionContext,
    connect_key: &str,
    now: Instant,
) -> Option<crate::drop_journal::DropDraft> {
    let planned = ctx.planned_restart.as_ref()?;
    if !planned.active(now) {
        ctx.planned_restart = None;
        return None;
    }
    if planned.session_key == connect_key {
        return None;
    }
    ctx.planned_restart.take().map(|planned| planned.draft)
}

/// LC-03: the walk of a planned restart ended: its landing lands the restart (when the Connected
/// edge did not already), its give-up fails it.
pub(crate) fn planned_end_on_walk(
    ctx: &mut SessionContext,
    action: crate::drop_journal::DropAction,
    now: Instant,
) -> Option<(
    crate::drop_journal::DropDraft,
    crate::drop_journal::PlannedEnd,
)> {
    use crate::drop_journal::{DropAction, PlannedEnd};
    let end = match action {
        DropAction::GaveUp => PlannedEnd::Failed,
        DropAction::Recovered | DropAction::Http2Switch | DropAction::Failover => {
            PlannedEnd::Landed
        }
        _ => return None,
    };
    let planned = ctx.planned_restart.take()?;
    planned.active(now).then_some((planned.draft, end))
}

/// D-07: what the app did, read from where the walk landed. Index 0 is the lost server itself:
/// on the HTTP/2 step the session was moved to HTTP/2, otherwise it simply reconnected. Any later
/// index is another server.
pub(crate) fn landing_action(
    index: usize,
    protocol: StepProtocol,
) -> crate::drop_journal::DropAction {
    use crate::drop_journal::DropAction;
    match (index, protocol) {
        (0, StepProtocol::Profile) => DropAction::Recovered,
        (0, StepProtocol::Http2) => DropAction::Http2Switch,
        _ => DropAction::Failover,
    }
}

/// What the newest core says about its endpoint, as far as the protocol it runs is concerned
/// (CORE-H3-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoreProtocolEvent {
    /// `VPN_SS_WAITING_RECOVERY` or `VPN_SS_RECOVERING`: the core lost its endpoint.
    RecoveryStarted,
    /// «Using endpoint»: the core pinged again and chose an endpoint.
    EndpointChosen,
    /// `VPN_SS_CONNECTED`.
    Connected,
}

/// CORE-H3-01: feed one protocol event of the newest core. Returns true when this event turned the
/// HTTP/2 mark on.
///
/// Assumption A7 (read from the core sources, not from a live log): after a recovery the core
/// pings again only when `pinger_handler` logs «Using endpoint» (`core/src/vpn_fsm.cpp`), and that
/// handler is what fills `quic_connector`. Without a ping `quic_connector` stays empty, so
/// `Vpn::make_client_upstream_config` (`core/src/vpn_manager.cpp`) picks `VPN_UP_HTTP2`. A
/// recovery that goes RECOVERY -> CONNECTED with no «Using endpoint» line in between therefore
/// reconnects over HTTP/2, whatever the profile says. The owner confirms the label on a verbose
/// core log after a fast recovery before release.
///
/// The mark is decided on CONNECTED only, and only for a core spawned with HTTP/3. The first
/// connect of a core (no recovery before it) never sets it, and an HTTP/3 assumption is kept when
/// the recovery pinged again.
pub(crate) fn note_core_protocol_event(ctx: &mut SessionContext, event: CoreProtocolEvent) -> bool {
    match event {
        CoreProtocolEvent::RecoveryStarted => {
            // A second recovery line of the same episode must not forget what the episode saw.
            if !ctx.core_in_recovery {
                ctx.core_in_recovery = true;
                ctx.endpoint_chosen_since_recovery = false;
            }
            false
        }
        CoreProtocolEvent::EndpointChosen => {
            // Outside a recovery this is the first connect's ping: it says nothing about a later
            // recovery, which starts with a clean flag.
            if ctx.core_in_recovery {
                ctx.endpoint_chosen_since_recovery = true;
            }
            false
        }
        CoreProtocolEvent::Connected => {
            if !ctx.core_in_recovery {
                return false;
            }
            ctx.core_in_recovery = false;
            let spawned_http3 = ctx
                .facts
                .as_ref()
                .is_some_and(|f| f.protocol == ProfileProtocol::Http3);
            let was_marked = ctx.core_runs_http2_after_recovery;
            ctx.core_runs_http2_after_recovery =
                spawned_http3 && !ctx.endpoint_chosen_since_recovery;
            ctx.endpoint_chosen_since_recovery = false;
            ctx.core_runs_http2_after_recovery && !was_marked
        }
    }
}

/// G-36-2: the delay-green gate confirmed that traffic flows through the newest core's tunnel.
pub fn confirm_traffic(ctx: &mut SessionContext, now: Instant) {
    ctx.traffic_confirmed_at = Some(now);
}

/// G-36-2: the newest core reported that it is recovering. The first line of an episode stamps
/// `now` and returns true; a repeat keeps the first instant (the grace is measured from the first
/// line, so a core that repeats the line cannot postpone the verdict) and returns false.
pub fn note_core_recovering(ctx: &mut SessionContext, now: Instant) -> bool {
    if ctx.core_recovering_since.is_some() {
        return false;
    }
    ctx.core_recovering_since = Some(now);
    true
}

/// Owner check V1: the newest core reported that it is recovering, on any protocol. The first line
/// of an episode stamps `now` and returns true; a repeat keeps the first instant, so a core that
/// keeps repeating the line cannot postpone the verdict.
pub fn note_core_down(ctx: &mut SessionContext, now: Instant) -> bool {
    if ctx.core_down_since.is_some() {
        return false;
    }
    ctx.core_down_since = Some(now);
    true
}

/// Owner check V1: the core's own CONNECTED line (or a consumed loss verdict) ends the episode.
/// Not part of `note_core_connected`: the monitor calls that one when a probe passes, and a probe
/// can pass on a route outside the tunnel.
pub fn note_core_up(ctx: &mut SessionContext) {
    ctx.core_down_since = None;
}

/// Owner leak test (2026-11-15, S-netchange): the newest core wrote its own CONNECTED line at
/// `now`. Kept apart from `note_core_up`, which a consumed loss verdict also calls.
pub fn note_core_connected_line(ctx: &mut SessionContext, now: Instant) {
    ctx.core_connected_line_at = Some(now);
}

/// Owner leak test (2026-11-15, S-netchange): did the newest core write its own CONNECTED line
/// after `since`? A line before it (the first connect) does not count.
pub fn core_connected_after(ctx: &SessionContext, since: Instant) -> bool {
    ctx.core_connected_line_at.is_some_and(|at| at > since)
}

/// Since when the newest core has been connected again: its own CONNECTED line came after `since`,
/// and no recovery line has followed it.
pub fn core_back_since(ctx: &SessionContext, since: Instant) -> Option<Instant> {
    ctx.core_connected_line_at
        .filter(|at| *at > since && ctx.core_down_since.is_none())
}

/// Deep review 2026-11-14: at a resume from suspend both recovery clocks that are running start
/// again at `now` (an `Instant` counts the sleep); a clock that is not running stays off.
pub fn restart_recovery_clocks(ctx: &mut SessionContext, now: Instant) {
    if ctx.core_down_since.is_some() {
        ctx.core_down_since = Some(now);
    }
    if ctx.core_recovering_since.is_some() {
        ctx.core_recovering_since = Some(now);
    }
}

/// G-36-2: the newest core reported CONNECTED again, so the recovery episode is over.
pub fn note_core_connected(ctx: &mut SessionContext) {
    ctx.core_recovering_since = None;
    ctx.session_connected_once = true;
}

/// D-12: milliseconds between the previous core's exit and the new core's TUN-listener-ready line.
/// `None` when there was no previous core (a first connect) or the clock reads earlier.
pub fn gap_ms(exit_at: Option<Instant>, ready_at: Instant) -> Option<u128> {
    exit_at.map(|exit| ready_at.saturating_duration_since(exit).as_millis())
}

/// D-12: the gap, once. The stamp is cleared so a second listener line logs nothing.
pub fn take_gap(ctx: &mut SessionContext, now: Instant) -> Option<u128> {
    gap_ms(ctx.last_core_exit_at.take(), now)
}

/// D-11, G-36-2: after a walk candidate's spawn, the pending spawn notes describe THIS spawn only.
/// Notes left by an earlier candidate (a forced Kill Switch, an HTTP/2 step) are dropped first, so
/// a failed candidate followed by one that earns neither carries no stale note.
///
/// The HTTP/2 note is earned by the step, not by the session's pin: it is recorded only when this
/// spawn IS the HTTP/2 step (`step`) and the copy runs HTTP/2 over a profile that names HTTP/3. A
/// later reconnect on the session's HTTP/2 pin is an ordinary profile step and says nothing new.
/// It is recorded at the spawn because the landing plate reads the notes on its Connected edge,
/// before the walk returns.
pub fn record_spawn_note(
    ctx: &mut SessionContext,
    facts: Option<&SessionFacts>,
    step: crate::lifecycle::StepProtocol,
) {
    use crate::notify::PlateNote;
    ctx.pending_notes
        .retain(|note| !matches!(note, PlateNote::KillswitchKept | PlateNote::Http2Fallback));
    if let Some(note) = facts.and_then(note_for_spawn) {
        ctx.pending_notes.push(note);
    }
    let http2_over_http3_profile = facts.is_some_and(|f| {
        f.protocol == ProfileProtocol::Http2 && f.profile.protocol == ProfileProtocol::Http3
    });
    if step == crate::lifecycle::StepProtocol::Http2 && http2_over_http3_profile {
        ctx.pending_notes.push(PlateNote::Http2Fallback);
    }
}

/// E-07: can this walk candidate's profile be used at all? A profile that vanished
/// (`PROFILE_MISSING`) or does not parse (`PROFILE_INVALID`) is a candidate the walk can pass at
/// once, without a spawn and without spending the 5 s on a core that cannot start.
///
/// Anything else that stops the read (a locked file, a path outside the data root) is left to the
/// spawn door, which owns those refusals: only a fact this function is sure of may skip a server.
/// E-06: a parsable profile with no resolvable password (the file has none and the store has no
/// usable entry) is `PROFILE_PASSWORD_MISSING`, one whose stored password belongs to another server
/// `PROFILE_ENDPOINT_CHANGED`: the walk passes the candidate with one log line
/// and no failure count, and shows no password prompt in the middle of a walk (D-06 asks only on a
/// user connect). A resolver that errors keeps the "unsure, let the spawn door decide" rule.
///
/// The profile is read under its lock. The only write is the resolver's absorb: a plain-text
/// password is moved into the store and stripped from the file (E-04). D-29: the codes are the
/// whole output.
pub fn precheck_profile(real_path: &str) -> Result<(), &'static str> {
    match crate::profile_store::read_text(Path::new(real_path)) {
        Ok(text) => {
            if text.parse::<DocumentMut>().is_err() {
                return Err(PROFILE_INVALID);
            }
            no_password_code(real_path).map_or(Ok(()), Err)
        }
        Err(_) if !Path::new(real_path).exists() => Err(PROFILE_MISSING),
        Err(_) => Ok(()),
    }
}

/// E-12: the overrides after a user disconnect. They survive only a disconnect raised by
/// save-and-reconnect of a known session; any other disconnect starts the next session clean.
/// `session_key` is the canonical path key of the session that is ending; `baseline` is the profile
/// values that session was spawned from, stored with the carry so the connect that takes it can tell
/// what the save changed (G-36-4).
pub fn overrides_after_disconnect(
    prev: &SessionOverrides,
    same_server_reconnect: bool,
    session_key: Option<&str>,
    baseline: Option<&ProfileValues>,
) -> SessionOverrides {
    match (same_server_reconnect, session_key) {
        (true, Some(key)) => SessionOverrides {
            carry_for_reconnect: true,
            session_key: Some(key.to_string()),
            carried_profile: baseline.cloned(),
            hold_core: false,
            ..prev.clone()
        },
        _ => SessionOverrides::default(),
    }
}

/// E-12 / D-09 / D-11: the overrides a manual connect starts with. Carried overrides go to a
/// connect to the very server they came from and are spent by it; every other connect gets the
/// profile's own settings, so a forced Kill Switch or HTTP/2 pin never leaks into a user's connect.
///
/// G-36-4: a value the user changed in the saved profile wins over the carried one. `saved` is the
/// profile as it is on disk now, the carry's `carried_profile` is what the ended session was spawned
/// from. Per field of a taken carry:
/// - Kill Switch: forced only while the saved Kill Switch equals the baseline (E-12).
/// - HTTP/2 pin: kept only while the saved protocol equals the baseline (E-12).
/// - Local-network value: kept only while the saved profile has Kill Switch off, the forced Kill
///   Switch is still carried and the saved LAN value equals the baseline. A profile that runs Kill
///   Switch itself shows the LAN switch to the user, so its own ranges always apply.
/// - Unreadable saved profile (`None`): the carry is returned as it was, protection first; a forced
///   Kill Switch still fails closed at the spawn door.
/// - No baseline (the ended session recorded no facts): nothing can be compared, so the Kill Switch
///   and the pin are kept; the LAN rule still applies.
pub fn overrides_for_connect(
    prev: &SessionOverrides,
    new_path_key: &str,
    saved: Option<&ProfileValues>,
) -> SessionOverrides {
    if !(prev.carry_for_reconnect && prev.session_key.as_deref() == Some(new_path_key)) {
        return SessionOverrides::default();
    }
    let mut taken = SessionOverrides {
        carry_for_reconnect: false,
        carried_profile: None,
        hold_core: false,
        ..prev.clone()
    };
    let Some(saved) = saved else {
        return taken;
    };
    let baseline = prev.carried_profile.as_ref();
    if baseline.is_some_and(|b| b.killswitch != saved.killswitch) {
        taken.force_killswitch = false;
    }
    if baseline.is_some_and(|b| b.protocol != saved.protocol) {
        taken.http2_for = None;
    }
    let lan_untouched = baseline.is_none_or(|b| b.lan_allowed == saved.lan_allowed);
    if saved.killswitch || !taken.force_killswitch || !lan_untouched {
        taken.lan_allowed = None;
    }
    taken
}

/// D-09 / E-13: the overrides after the app's own reconnect landed. `protocol_used` is the protocol
/// of the attempt that connected, `landed_key` the canonical path key of the server it landed on and
/// `index` that server's place in the walk (0 is the lost server itself).
///
/// An HTTP/2 attempt pins `http2_for` to the server it landed on, so the app's own reconnects of
/// that server keep using HTTP/2 until the user disconnects or switches by hand. Landing on another
/// server (an attempt on the profile's own protocol at `index > 0`) drops the pin: it belonged to the
/// server that was left. Nothing else changes, and the profile file is never touched.
pub fn overrides_after_recovery(
    prev: &SessionOverrides,
    protocol_used: StepProtocol,
    landed_key: &str,
    index: usize,
) -> SessionOverrides {
    let mut next = prev.clone();
    next.hold_core = false;
    if protocol_used == StepProtocol::Http2 {
        next.http2_for = Some(landed_key.to_string());
    } else if index > 0 {
        next.http2_for = None;
    }
    next
}

/// D-10 / E-14: the overrides a failover walk starts with, from the facts of the session that was
/// lost. A lost session that ran with Kill Switch on makes every candidate run with it on, and with
/// the DHCP ports and the lost connection's local-network value, so protection behaves as before the
/// drop. A lost session with Kill Switch off forces nothing: each candidate uses its own profile.
/// Every other field of `prev` (the HTTP/2 pin, the carry flags) is left alone. Unknown facts
/// (`None`) change nothing. The profile files are never touched: the values reach the core only
/// through the spawn copy.
pub fn walk_start_overrides(
    prev: &SessionOverrides,
    lost: Option<&SessionFacts>,
) -> SessionOverrides {
    let Some(lost) = lost else {
        return SessionOverrides {
            hold_core: false,
            ..prev.clone()
        };
    };
    SessionOverrides {
        force_killswitch: lost.killswitch,
        lan_allowed: lost.killswitch.then_some(lost.lan_allowed),
        hold_core: false,
        ..prev.clone()
    }
}

/// The facts of the session that was lost, for the walk start (E-06: read once). The facts recorded
/// at its spawn win; when the session recorded none (a core started before facts existed, or a
/// profile that could not be read then), the origin profile's text is read with the core's defaults.
pub fn lost_session_facts(
    recorded: Option<SessionFacts>,
    origin_content: Option<&str>,
) -> Option<SessionFacts> {
    recorded.or_else(|| {
        origin_content
            .and_then(|text| text.parse::<DocumentMut>().ok())
            .map(|doc| read_session_facts(&doc))
    })
}

/// A server that no first connect reached may still be there: HTTP/2 goes over TCP and HTTP/3 over
/// UDP, and a filter on the way can stop one and let the other pass. A profile with HTTP/2 tries
/// TCP alone, so its reason names the protocol and the message proposes the other one. With HTTP/3
/// the core asks over TCP too before it gives up, and with the automatic choice it asks over both.
///
/// `is_silent`: the server took the connection and answered nothing. A relay carries TCP alone, so a
/// profile that names one gets no such advice; it is asked last, because the answer is on the disk.
pub fn name_the_protocol(
    reason: &'static str,
    facts: Option<&SessionFacts>,
    is_silent: bool,
    names_a_relay: impl FnOnce() -> bool,
) -> &'static str {
    let tried_http2_alone = reason == crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON
        && facts.is_some_and(|f| f.profile.protocol == ProfileProtocol::Http2);
    if !tried_http2_alone || names_a_relay() {
        reason
    } else if is_silent {
        crate::lifecycle::CORE_SERVER_SILENT_HTTP2_REASON
    } else {
        crate::lifecycle::CORE_SERVER_UNREACHABLE_HTTP2_REASON
    }
}

/// D-11: the note a plate carries when the spawn it describes ran with a Kill Switch the profile
/// itself had off.
pub fn note_for_spawn(facts: &SessionFacts) -> Option<crate::notify::PlateNote> {
    facts
        .killswitch_forced
        .then_some(crate::notify::PlateNote::KillswitchKept)
}

/// The session notes the app writes into the activity log on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionNote {
    /// D-09: the app reconnected over HTTP/2 because HTTP/3 did not respond.
    Http2Fallback,
    /// D-11: the walk landed on a profile whose own Kill Switch is off, and kept it on.
    KillswitchKept,
}

/// The activity-log sentence of a session note, Russian or English by the app locale. Fixed text:
/// no server name, no path and no raw code reach the user's log (D-29).
pub fn session_note_text(note: SessionNote, ru: bool) -> &'static str {
    match (note, ru) {
        (SessionNote::Http2Fallback, true) => {
            "Переподключено по HTTP/2: HTTP/3 не отвечал. При следующем ручном подключении вернётся протокол профиля."
        }
        (SessionNote::Http2Fallback, false) => {
            "Reconnected over HTTP/2: HTTP/3 did not respond. The profile's protocol returns on the next manual connect."
        }
        (SessionNote::KillswitchKept, true) => {
            "Kill Switch оставлен включённым на время этого подключения"
        }
        (SessionNote::KillswitchKept, false) => "Kill Switch kept on for this connection",
    }
}

/// The strings of a TOML array, trimmed. A missing key or a non-array reads as empty.
fn strings_of(item: Option<&toml_edit::Item>) -> Vec<String> {
    item.and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn tun_table(doc: &DocumentMut) -> Option<&dyn toml_edit::TableLike> {
    doc.get("listener")?
        .as_table_like()?
        .get("tun")?
        .as_table_like()
}

/// The `[endpoint]` table of a profile, also when it is written inline as `endpoint = { … }`, which
/// the core reads the same way.
pub(crate) fn endpoint_table(doc: &DocumentMut) -> Option<&dyn toml_edit::TableLike> {
    doc.get("endpoint")?.as_table_like()
}

/// The DNS upstream list the core would use: the `[endpoint]` key when it exists (even empty),
/// otherwise the legacy root-level key older official clients wrote
/// (`trusttunnel/src/client.cpp`: `location.dns_upstreams` else `legacy_dns_upstreams`).
pub(crate) fn dns_upstreams_item(doc: &DocumentMut) -> Option<&toml_edit::Item> {
    endpoint_table(doc)
        .and_then(|e| e.get("dns_upstreams"))
        .or_else(|| doc.get("dns_upstreams"))
}

fn protocol_of(doc: &DocumentMut) -> ProfileProtocol {
    match endpoint_table(doc).and_then(|e| e.get("upstream_protocol")) {
        None => ProfileProtocol::Auto,
        Some(item) => match item.as_str() {
            Some("http2") => ProfileProtocol::Http2,
            Some("http3") => ProfileProtocol::Http3,
            Some("auto") => ProfileProtocol::Auto,
            _ => ProfileProtocol::Other,
        },
    }
}

/// Read the facts of a profile document, with the core's defaults.
///
/// Pitfall 5: the Kill Switch reads OFF when the key is absent, as the core does
/// (`trusttunnel/src/config.cpp`). `change_system_dns` defaults to ON, again as in the core.
pub fn read_session_facts(doc: &DocumentMut) -> SessionFacts {
    let tun = tun_table(doc);
    let excluded = strings_of(tun.and_then(|t| t.get("excluded_routes")));
    let included = strings_of(tun.and_then(|t| t.get("included_routes")));
    SessionFacts {
        killswitch: doc
            .get("killswitch_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        protocol: protocol_of(doc),
        lan_allowed: LAN_RANGES.iter().all(|r| excluded.iter().any(|e| e == r)),
        ipv6_routed: included.iter().any(|r| r.contains(':')),
        // Blank entries are not servers: the core cannot dial them, so they count as no DNS.
        has_dns_upstreams: strings_of(dns_upstreams_item(doc))
            .iter()
            .any(|s| !s.is_empty()),
        change_system_dns: tun
            .and_then(|t| t.get("change_system_dns"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        killswitch_forced: false,
        profile: profile_values(doc),
    }
}

/// How many non-blank DNS upstream servers the profile names, for the incident report (37.1-12).
pub(crate) fn dns_upstream_count(doc: &DocumentMut) -> usize {
    strings_of(dns_upstreams_item(doc))
        .iter()
        .filter(|s| !s.is_empty())
        .count()
}

/// The non-blank DNS upstream strings the profile names, whole (scheme, host and per-user path),
/// from the `[endpoint]` key or the legacy root key. The incident report's labeller hides them
/// (37.2-15, D-07); nothing else should print them.
pub(crate) fn dns_upstream_strings(doc: &DocumentMut) -> Vec<String> {
    strings_of(dns_upstreams_item(doc))
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect()
}

/// The values of a profile document the user controls, with the core's defaults.
fn profile_values(doc: &DocumentMut) -> ProfileValues {
    let tun = tun_table(doc);
    let excluded = strings_of(tun.and_then(|t| t.get("excluded_routes")));
    ProfileValues {
        killswitch: doc
            .get("killswitch_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        lan_allowed: LAN_RANGES.iter().all(|r| excluded.iter().any(|e| e == r)),
        protocol: protocol_of(doc),
    }
}

/// The saved profile's own values, for the connect that follows a save-and-reconnect (G-36-4).
/// Read under the profile lock and never written; `None` on any failure, which keeps the carried
/// overrides as they were (protection first). D-29: nothing is logged.
pub fn read_profile_values(real_path: &str) -> Option<ProfileValues> {
    let text = crate::profile_store::read_text(Path::new(real_path)).ok()?;
    let doc = text.parse::<DocumentMut>().ok()?;
    Some(profile_values(&doc))
}

/// Which DNS warning a profile earns (D-17). Router DNS is never let through under Kill Switch and
/// no port is added for it, so the user is told instead (R-4, E-18).
///
/// Why nothing is allowed: the core's `restrict_dns_to` filter is always on and blocks port 53 to
/// anything outside the tunnel for every process except the core, and `killswitch_allow_ports`
/// names a LOCAL port, so port 53 there would change nothing for outbound queries. With the default
/// `change_system_dns` the system still resolves through the tunnel; what is lost is the router's
/// filtering. Only `change_system_dns = false` leaves the system without a working resolver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsWarningKind {
    /// DNS works through the tunnel, but the router's own filtering does not apply.
    RouterFilterBypassed,
    /// The profile turned the system DNS change off, so no resolver is reachable under Kill Switch.
    NoDns,
}

impl DnsWarningKind {
    /// The stable code the window matches (an explicit mapping, not a serde derive).
    pub fn code(self) -> &'static str {
        match self {
            DnsWarningKind::RouterFilterBypassed => "router-filter-bypassed",
            DnsWarningKind::NoDns => "no-dns",
        }
    }
}

/// The warning the facts of a session or profile earn: only with Kill Switch on and no usable DNS
/// server of the profile (D-17). Pure; the core's defaults are already applied in the facts.
pub fn dns_kind_from_facts(facts: &SessionFacts) -> Option<DnsWarningKind> {
    if !facts.killswitch || facts.has_dns_upstreams {
        return None;
    }
    Some(if facts.change_system_dns {
        DnsWarningKind::RouterFilterBypassed
    } else {
        DnsWarningKind::NoDns
    })
}

/// The warning a profile text earns, read with the core's defaults. A text that does not parse earns
/// none and logs nothing: the connect itself reports a broken profile.
pub fn dns_warning_kind(content: &str) -> Option<DnsWarningKind> {
    let doc = content.parse::<DocumentMut>().ok()?;
    dns_kind_from_facts(&read_session_facts(&doc))
}

/// The warning to show for one server: the profile's own, unless the user dismissed it for THIS id
/// (E-17). A dismissal of another server never reaches here.
pub fn dns_warning_for_id(
    dismissed: &[String],
    id: &str,
    kind: Option<DnsWarningKind>,
) -> Option<DnsWarningKind> {
    if dismissed.iter().any(|d| d == id) {
        return None;
    }
    kind
}

/// The profile path of the manifest entry `id`, read from the manifest in `dir`. `None` for an
/// unknown id or an unreadable manifest. No lock, like `build_failover_queue`: every manifest writer
/// replaces the file atomically.
fn manifest_path_of_id(dir: &Path, id: &str) -> Option<String> {
    crate::commands::manifest::read_manifest(dir)
        .ok()?
        .configs
        .into_iter()
        .find(|entry| entry.id == id)
        .map(|entry| entry.path)
}

/// The warning of the server `id`, read from the profile under `dir`'s manifest. Reads only.
fn dns_warning_in(dir: &Path, dismissed: &[String], id: &str) -> Option<DnsWarningKind> {
    let path = manifest_path_of_id(dir, id)?;
    let text = crate::profile_store::read_text(Path::new(&path)).ok()?;
    dns_warning_for_id(dismissed, id, dns_warning_kind(&text))
}

/// Stable error code: the id given to `dismiss_dns_warning` names no server of the manifest.
pub const DNS_WARNING_UNKNOWN_SERVER: &str = "DNS_WARNING_UNKNOWN_SERVER";

/// E-17: store the dismissal of `id` through `store`, but only when the manifest in `dir` lists it
/// (T-36-31). The id is the only thing kept; nothing is logged.
fn dismiss_with(
    dir: &Path,
    id: &str,
    store: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    if manifest_path_of_id(dir, id).is_none() {
        return Err(DNS_WARNING_UNKNOWN_SERVER.to_string());
    }
    store(id)
}

/// D-17: does the server `id` need the DNS warning before a window connect? `null`, or the code
/// `router-filter-bypassed` / `no-dns`. Takes a manifest id, never a path; reads the profile and
/// writes nothing; logs nothing (D-29).
#[tauri::command]
pub fn get_dns_warning(id: String) -> Option<String> {
    let dismissed = crate::app_settings::dns_warning_dismissed_ids();
    dns_warning_in(&crate::ssh::user_data_dir(), &dismissed, &id).map(|k| k.code().to_string())
}

/// E-17: remember «Больше не спрашивать для этого сервера». Only ids the manifest lists are stored
/// (T-36-31); an unknown id is refused and nothing is written.
#[tauri::command]
pub fn dismiss_dns_warning(id: String) -> Result<(), String> {
    dismiss_with(
        &crate::ssh::user_data_dir(),
        &id,
        crate::app_settings::set_dns_warning_dismissed,
    )
}

/// The event that tells the window to read `get_session_overrides` again. The window already reads
/// it on every status change; this covers a change inside one status: a core that recovers by
/// itself switches to HTTP/2 while the window keeps showing «Подключено» (owner UAT 2026-10-28).
pub(crate) const SESSION_OVERRIDES_CHANGED_EVENT: &str = "session-overrides-changed";

/// Tell the window that the live session's overrides changed. No payload: the window reads the
/// view through the command, so nothing about the session crosses here (D-29).
pub(crate) fn notify_session_overrides_changed(app: &tauri::AppHandle) {
    use tauri::Emitter;
    let _ = app.emit(SESSION_OVERRIDES_CHANGED_EVENT, ());
}

/// What the live session runs that differs from the server's profile (G-36-3, G-36-4), and which
/// protocol it really runs (D-04). Booleans, enums and fixed strings only cross to the webview:
/// no path, name or profile content (T-36-48, D-29).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOverridesView {
    /// The session keeps Kill Switch on although the profile has it off (D-10, D-11).
    pub killswitch_forced: bool,
    /// The session's local-network value, only when it differs from the profile (E-14).
    pub lan_session: Option<bool>,
    /// The session runs over HTTP/2 although the profile says HTTP/3: the D-07 step is in force
    /// until the next manual connect (G-36-7).
    pub http2_session: bool,
    /// Why the session runs HTTP/2 (D-04, CORE-H3-01); `none` when it does not.
    pub http2_reason: Http2Reason,
    /// The protocol the session actually runs, the same value the drop journal and the report
    /// read; `None` (null) when it is unknown.
    pub protocol_in_use: Option<crate::drop_journal::ProtocolInUse>,
}

/// Why the live session runs HTTP/2. Wire values are the kebab-case names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Http2Reason {
    #[default]
    None,
    /// The D-07 step or the in-session pin chose HTTP/2 for this session.
    Fallback,
    /// The core recovered its endpoint by itself and reconnected over HTTP/2 (CORE-H3-01).
    CoreRecovery,
}

/// The protocol the session actually runs: what the spawn started with, or HTTP/2 when the core
/// recovered without a new ping (`core_http2`). `None` for a protocol the app does not name.
pub(crate) fn protocol_in_use(
    facts: &SessionFacts,
    core_http2: bool,
) -> Option<crate::drop_journal::ProtocolInUse> {
    use crate::drop_journal::ProtocolInUse;
    if core_http2 {
        return Some(ProtocolInUse::Http2);
    }
    match facts.protocol {
        ProfileProtocol::Http2 => Some(ProtocolInUse::Http2),
        ProfileProtocol::Http3 => Some(ProtocolInUse::Http3),
        ProfileProtocol::Auto => Some(ProtocolInUse::Auto),
        ProfileProtocol::Other => None,
    }
}

/// Why the session runs HTTP/2. The spawn's own reason comes first (the core never ran HTTP/3 in
/// this session); the recovery mark only explains an HTTP/3 spawn that turned into HTTP/2 later.
fn http2_reason(facts: &SessionFacts, core_http2: bool) -> Http2Reason {
    let spawned_http2_over_http3 = facts.protocol == ProfileProtocol::Http2
        && facts.profile.protocol == ProfileProtocol::Http3;
    if spawned_http2_over_http3 {
        Http2Reason::Fallback
    } else if core_http2 {
        Http2Reason::CoreRecovery
    } else {
        Http2Reason::None
    }
}

/// The overrides of the live session for one server. Nothing for another server, for no live
/// session, or when the spawn facts are unknown.
pub fn session_overrides_view(
    facts: Option<&SessionFacts>,
    live: bool,
    same_server: bool,
    core_http2: bool,
) -> SessionOverridesView {
    let Some(facts) = facts.filter(|_| live && same_server) else {
        return SessionOverridesView::default();
    };
    SessionOverridesView {
        killswitch_forced: facts.killswitch_forced,
        lan_session: (facts.lan_allowed != facts.profile.lan_allowed).then_some(facts.lan_allowed),
        http2_session: facts.protocol == ProfileProtocol::Http2
            && facts.profile.protocol == ProfileProtocol::Http3,
        http2_reason: http2_reason(facts, core_http2),
        protocol_in_use: protocol_in_use(facts, core_http2),
    }
}

/// The statuses the window calls live (the frontend's `isLiveStatus`): a core is running or being
/// re-established, so the spawn facts describe what the user is connected with.
pub(crate) fn is_live_session_status(status: crate::commands::vpn::VpnStatus) -> bool {
    use crate::commands::vpn::VpnStatus;
    matches!(
        status,
        VpnStatus::Connecting
            | VpnStatus::Connected
            | VpnStatus::Reconnecting
            | VpnStatus::Recovering
    )
}

/// G-36-3: what the live session runs for the server `id` that its profile does not say, so the
/// server's settings can show it. Takes a manifest id, never a path; reads no profile and writes
/// nothing; logs nothing (D-29). The facts are dropped when the user disconnects, so the answer
/// ends with the session. An unknown id, no live session or another server gives the empty view.
#[tauri::command]
pub fn get_session_overrides(
    id: String,
    state: tauri::State<'_, crate::commands::AppState>,
) -> SessionOverridesView {
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    if !is_live_session_status(status) {
        return SessionOverridesView::default();
    }
    // The manifest is read before any session lock is taken.
    let Some(path) = manifest_path_of_id(&crate::ssh::user_data_dir(), &id) else {
        return SessionOverridesView::default();
    };
    // `config_path` is the real profile path of the live session (CR-01), not a spawn copy.
    let live_path = state.config_path.lock().ok().and_then(|g| g.clone());
    let same_server = live_path.is_some_and(|live| {
        crate::lifecycle::canonical_path_key(&live) == crate::lifecycle::canonical_path_key(&path)
    });
    // The facts and the recovery mark are read under one lock, so the view never mixes two cores.
    let (facts, core_http2) = {
        let ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (ctx.facts.clone(), ctx.core_runs_http2_after_recovery)
    };
    session_overrides_view(facts.as_ref(), true, same_server, core_http2)
}

/// Replace a value and keep the comment and spacing around it.
fn replace_keeping_decor(item: &mut toml_edit::Item, mut new: toml_edit::Value) {
    if let Some(old) = item.as_value() {
        *new.decor_mut() = old.decor().clone();
    }
    *item = toml_edit::Item::Value(new);
}

/// D-07 / E-13: HTTP/2 replaces the profile's protocol only when the profile says `http3`.
/// `http2` and `auto` profiles are left alone (auto already falls back by itself).
fn force_http2(doc: &mut DocumentMut) -> bool {
    let Some(item) = doc
        .get_mut("endpoint")
        .and_then(|e| e.as_table_mut())
        .and_then(|e| e.get_mut("upstream_protocol"))
    else {
        return false;
    };
    if item.as_str() != Some("http3") {
        return false;
    }
    replace_keeping_decor(item, toml_edit::Value::from("http2"));
    true
}

/// The `[listener.tun]` table; `create` builds the missing tables (only for edits that ADD).
fn tun_mut(doc: &mut DocumentMut, create: bool) -> Option<&mut toml_edit::Table> {
    if create {
        doc.entry("listener")
            .or_insert(toml_edit::table())
            .as_table_mut()?
            .entry("tun")
            .or_insert(toml_edit::table())
            .as_table_mut()
    } else {
        doc.get_mut("listener")?
            .as_table_mut()?
            .get_mut("tun")?
            .as_table_mut()
    }
}

/// A route array of `[listener.tun]`; `create` adds an empty one when the key is absent.
fn route_array<'a>(
    tun: &'a mut toml_edit::Table,
    key: &str,
    create: bool,
) -> Option<&'a mut toml_edit::Array> {
    if create && tun.get(key).is_none() {
        tun.insert(key, toml_edit::value(toml_edit::Array::new()));
    }
    tun.get_mut(key)?.as_value_mut()?.as_array_mut()
}

/// Append the strings that are not there yet, at the end and in the given order.
fn append_missing(array: &mut toml_edit::Array, wanted: &[&str]) -> bool {
    let present: Vec<String> = array
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .collect();
    let mut changed = false;
    for item in wanted {
        if !present.iter().any(|p| p == item) {
            array.push(*item);
            changed = true;
        }
    }
    changed
}

/// Remove exactly the given strings (trimmed match) and keep every other entry in order
/// (Pitfall 7: the user's own exclusions stay).
fn remove_exact(array: &mut toml_edit::Array, unwanted: &[&str]) -> bool {
    let doomed: Vec<usize> = array
        .iter()
        .enumerate()
        .filter(|(_, v)| v.as_str().is_some_and(|s| unwanted.contains(&s.trim())))
        .map(|(i, _)| i)
        .collect();
    for index in doomed.iter().rev() {
        array.remove(*index);
    }
    !doomed.is_empty()
}

fn effective_killswitch(doc: &DocumentMut) -> bool {
    doc.get("killswitch_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// D-10: switch Kill Switch ON for this session. The only value this module ever writes into
/// `killswitch_enabled` is `true`. Returns whether the profile had it off.
fn force_killswitch_on(doc: &mut DocumentMut) -> bool {
    let was_off = !effective_killswitch(doc);
    match doc.get_mut("killswitch_enabled") {
        Some(item) => {
            if item.as_bool() != Some(true) {
                replace_keeping_decor(item, toml_edit::Value::from(true));
            }
        }
        None => {
            doc.insert("killswitch_enabled", toml_edit::value(true));
        }
    }
    was_off
}

/// R-02 / K2: the top-level `connect_retry` of the session copy. The hold core gets `"recovery"`
/// (the core then waits in recovery with its tunnel and block and never exits on a non-fatal
/// failure); every other copy has the key removed, because the app owns it and only the hold core
/// may wait. Returns `(changed, removed)`; `removed` is true when a key of the saved profile was
/// dropped. The saved profile is never written: this edits the throwaway copy only.
fn set_connect_retry(doc: &mut DocumentMut, hold_core: bool) -> (bool, bool) {
    if hold_core {
        let already = doc.get("connect_retry").and_then(|i| i.as_str()) == Some("recovery");
        if !already {
            doc.insert("connect_retry", toml_edit::value("recovery"));
        }
        (!already, false)
    } else {
        let removed = doc.remove("connect_retry").is_some();
        (removed, removed)
    }
}

/// The core looks up every name in `[endpoint] addresses` before its block stands, and ends over the
/// first one that it cannot find. So a lost name gives way to the address it had, the port stays,
/// and one without an address is left out while another entry is there to dial. `hostname`, which
/// the certificate is checked for, is not touched.
fn dial_without_names(doc: &mut DocumentMut, lost: &[crate::commands::ping::LostName]) -> bool {
    let addresses = doc
        .get_mut("endpoint")
        .and_then(|e| e.get_mut("addresses"))
        .and_then(|a| a.as_array_mut());
    let Some(addresses) = addresses else {
        return false;
    };
    let mut changed = false;
    let mut without_address = Vec::new();
    for (index, entry) in addresses.iter_mut().enumerate() {
        let Some(text) = entry.as_str() else {
            continue;
        };
        // The core marks an entry that is a relay this way.
        let (mark, text) = match text.strip_prefix('|') {
            Some(relay) => ("|", relay),
            None => ("", text),
        };
        let (named, port) = text.split_once(':').unwrap_or((text, ""));
        let Some((_, address)) = lost
            .iter()
            .find(|(name, _)| named.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        let host = match address {
            Some(std::net::IpAddr::V4(v4)) => v4.to_string(),
            Some(std::net::IpAddr::V6(v6)) => format!("[{v6}]"),
            None => {
                without_address.push(index);
                continue;
            }
        };
        let colon = if port.is_empty() { "" } else { ":" };
        *entry = format!("{mark}{host}{colon}{port}").into();
        changed = true;
    }
    if without_address.len() < addresses.len() {
        for index in without_address.into_iter().rev() {
            addresses.remove(index);
            changed = true;
        }
    }
    changed
}

/// E-14 / E-18: the forced Kill Switch keeps DHCP working with ports 67 and 68 and NOTHING else.
/// Port 53 is a local-port allowance that does not let DNS queries out; it is never added.
/// A value that is not an array is left for the core to reject, exactly as without the override.
fn ensure_dhcp_ports(doc: &mut DocumentMut) -> bool {
    match doc.get_mut("killswitch_allow_ports") {
        None => {
            let mut ports = toml_edit::Array::new();
            for port in DHCP_PORTS {
                ports.push(port);
            }
            doc.insert("killswitch_allow_ports", toml_edit::value(ports));
            true
        }
        Some(item) => {
            let Some(ports) = item.as_value_mut().and_then(|v| v.as_array_mut()) else {
                return false;
            };
            let mut changed = false;
            for port in DHCP_PORTS {
                if !ports.iter().any(|v| v.as_integer() == Some(port)) {
                    ports.push(port);
                    changed = true;
                }
            }
            changed
        }
    }
}

/// E-14 / D-16: copy the local-network value as the five ranges, added once or removed exactly.
fn apply_lan(doc: &mut DocumentMut, allowed: bool) -> bool {
    let Some(tun) = tun_mut(doc, allowed) else {
        return false;
    };
    let Some(excluded) = route_array(tun, "excluded_routes", allowed) else {
        return false;
    };
    if allowed {
        append_missing(excluded, &LAN_RANGES)
    } else {
        remove_exact(excluded, &LAN_RANGES)
    }
}

/// The route that puts all of IPv4 into the tunnel.
const IPV4_DEFAULT: &str = "0.0.0.0/0";
/// The two halves some clients write in its place, so that the default route of the system stays
/// where it is.
const IPV4_HALVES: [&str; 2] = ["0.0.0.0/1", "128.0.0.0/1"]; // pii-gate-allow: the upper half of IPv4, not a server address

/// Whether the routes take all of IPv4, written either way.
fn routes_all_ipv4(included: &[String]) -> bool {
    let has = |route: &str| included.iter().any(|r| r == route);
    has(IPV4_DEFAULT) || IPV4_HALVES.iter().all(|half| has(half))
}

/// A tunnel without routes takes nothing: the core reads missing `included_routes` as an empty
/// list, and the window would say «Подключено» while every program goes past the VPN. An editor of
/// an older version dropped these keys from saved profiles, so such a file need not come from
/// outside. The copy gets the ordinary full tunnel, and the IPv6 half follows with the other edits.
/// Returns whether the routes had to be added.
fn give_routes(doc: &mut DocumentMut) -> bool {
    let Some(tun) = tun_mut(doc, false) else {
        return false;
    };
    if strings_of(tun.get("included_routes"))
        .iter()
        .any(|route| !route.is_empty())
    {
        return false;
    }
    let mut routes = toml_edit::Array::new();
    routes.push(IPV4_DEFAULT);
    tun.insert("included_routes", toml_edit::value(routes));
    true
}

/// D-18 / CONN-03: with the effective Kill Switch OFF, a profile that routes everything over IPv4
/// but names no IPv6 route leaves global IPv6 outside the tunnel. Mirror what the fork's
/// `with_windows_ipv6_protection` does for Kill Switch ON: both halves go in AND the four local
/// ranges stay out, or the router's ULA and link-local would be pulled into the tunnel. The fork
/// looks for the default route by its text, so with IPv4 written in halves the copy gets the IPv6
/// routes here whatever the Kill Switch says.
fn complete_ipv6(doc: &mut DocumentMut) -> bool {
    let killswitch = effective_killswitch(doc);
    let Some(tun) = tun_mut(doc, false) else {
        return false;
    };
    let routes = strings_of(tun.get("included_routes"));
    if !routes_all_ipv4(&routes) || routes.iter().any(|r| r.contains(':')) {
        return false;
    }
    if killswitch && routes.iter().any(|r| r == IPV4_DEFAULT) {
        return false;
    }
    let Some(included) = route_array(tun, "included_routes", false) else {
        return false;
    };
    append_missing(included, &IPV6_TUNNEL_INCLUDED);
    if let Some(excluded) = route_array(tun, "excluded_routes", true) {
        append_missing(excluded, &IPV6_LOCAL_EXCLUDED);
    }
    true
}

/// The owner's link-local rule (G-36-4, `ipv4-server`, 2026-10-26): true only when `[endpoint]
/// addresses` is non-empty and every entry's host part is an IPv4 address. The port is split off at
/// the last colon, so a bracketed IPv6 address, a bare IPv6 address and any name all fail.
fn endpoint_addresses_all_ipv4(doc: &DocumentMut) -> bool {
    let addresses = strings_of(endpoint_table(doc).and_then(|e| e.get("addresses")));
    !addresses.is_empty()
        && addresses.iter().all(|entry| {
            let host = entry.rsplit_once(':').map_or(entry.as_str(), |(h, _)| h);
            host.parse::<std::net::Ipv4Addr>().is_ok()
        })
}

/// One IPv6 prefix as (address bits, length). A bare address is a /128. The spelling `::/0` is read
/// as the core reads it: its route setup narrows it to the global unicast range, so it does not
/// reach the unique-local or link-local ranges.
fn ipv6_prefix(route: &str) -> Option<(u128, u8)> {
    let route = route.trim();
    if route == "::/0" {
        return Some((0x2000u128 << 112, 3));
    }
    let (address, length) = match route.split_once('/') {
        Some((address, length)) => (address, length.parse::<u8>().ok()?),
        None => (route, 128),
    };
    if length > 128 {
        return None;
    }
    let address: std::net::Ipv6Addr = address.parse().ok()?;
    Some((u128::from(address), length))
}

/// Whether the prefix `outer` contains every address of `inner`.
fn prefix_contains(outer: (u128, u8), inner: (u128, u8)) -> bool {
    if outer.1 > inner.1 {
        return false;
    }
    let mask = if outer.1 == 0 {
        0
    } else {
        u128::MAX << (128 - outer.1)
    };
    outer.0 & mask == inner.0 & mask
}

/// Whether one included route contains the whole `range`. Several routes that only cover it
/// together are not recognised; the caller then adds the range itself, which is harmless.
fn included_covers(included: &[String], range: &str) -> bool {
    let Some(wanted) = ipv6_prefix(range) else {
        return false;
    };
    included
        .iter()
        .filter_map(|route| ipv6_prefix(route))
        .any(|route| prefix_contains(route, wanted))
}

/// G-36-4 / D-16: with the effective Kill Switch ON and the local network not allowed (the five
/// LAN ranges are not all excluded), put the IPv6 unique-local range (and the link-local range
/// when `close_link_local`) into the routed set, so the core's Kill Switch block covers a router
/// reached over IPv6 like it covers the IPv4 LAN. `::1/128` and `ff00::/8` always stay outside.
///
/// A range is only closed when an included route contains it. A profile that names IPv6 included
/// routes loses the ranges from its excluded list, and the ranges that no included route covers
/// (the official default `2000::/3` covers neither) are added to the included list when the profile pii-gate-allow: the official default IPv6 route, not an address.
/// routes everything over IPv4. A legacy profile (`0.0.0.0/0` and no IPv6 entry) gets the two halves
/// and the kept local ranges now, so the fork's `with_windows_ipv6_protection` (which acts only when
/// no IPv6 entry is present, `config.cpp`) leaves it alone and cannot exclude the ranges again. A
/// selective profile (no default route, no IPv6 entry) is left alone; one with IPv6 entries but no
/// IPv4 default only loses the ranges from its excluded list.
fn close_ipv6_local(doc: &mut DocumentMut, close_link_local: bool) -> bool {
    if !effective_killswitch(doc) {
        return false;
    }
    let Some(tun) = tun_mut(doc, false) else {
        return false;
    };
    let excluded_now = strings_of(tun.get("excluded_routes"));
    if LAN_RANGES
        .iter()
        .all(|range| excluded_now.iter().any(|e| e == range))
    {
        return false;
    }
    let included_now = strings_of(tun.get("included_routes"));
    let routes_ipv4_default = routes_all_ipv4(&included_now);
    if included_now.iter().any(|r| r.contains(':')) {
        let mut doomed = vec![IPV6_ULA];
        if close_link_local {
            doomed.push(IPV6_LINK_LOCAL);
        }
        // The excluded list first, like the legacy branch: a failed edit never adds routes alone.
        let removed = route_array(tun, "excluded_routes", false)
            .is_some_and(|excluded| remove_exact(excluded, &doomed));
        if !routes_ipv4_default {
            return removed;
        }
        let uncovered: Vec<&str> = doomed
            .iter()
            .copied()
            .filter(|range| !included_covers(&included_now, range))
            .collect();
        let added = route_array(tun, "included_routes", false)
            .is_some_and(|included| append_missing(included, &uncovered));
        return removed || added;
    }
    if !routes_ipv4_default {
        return false;
    }
    let mut kept = IPV6_LOCAL_KEPT.to_vec();
    if !close_link_local {
        kept.push(IPV6_LINK_LOCAL);
    }
    // The excluded list first: if it cannot be edited, the halves must not go in alone.
    let Some(excluded) = route_array(tun, "excluded_routes", true) else {
        return false;
    };
    append_missing(excluded, &kept);
    let Some(included) = route_array(tun, "included_routes", false) else {
        return false;
    };
    append_missing(included, &IPV6_TUNNEL_INCLUDED);
    true
}

/// The app's switch against DNS leaks, one for every connection: the resolver of Windows asks only
/// over the tunnel. On only: a key that somebody wrote into the profile by hand stays as it is.
/// Returns whether the copy had to be changed. A profile without a tunnel, or one that keeps the DNS
/// servers of the system, has nothing the core could hold on to: the log says so, because the switch
/// stays on.
fn keep_dns_inside(doc: &mut DocumentMut) -> bool {
    const KEY: &str = "block_outside_dns";
    let keeps_system_dns = !read_session_facts(doc).change_system_dns;
    let Some(tun) = tun_mut(doc, false).filter(|_| !keeps_system_dns) else {
        crate::logging::log_app(
            "WARN",
            "[dns] this profile sets no DNS servers for a tunnel, so the protection against leaks does nothing",
        );
        return false;
    };
    if tun.get(KEY).and_then(|item| item.as_bool()) == Some(true) {
        return false;
    }
    tun.insert(KEY, toml_edit::value(true));
    true
}

/// How long new connections wait for a tunnel that broke before they go past it. The card says
/// «Подключено» until the loss is declared, 15 s after the break and a few seconds more while the
/// adapters settle, and nothing should go past the VPN until then. Much longer would only outlast
/// the patience of the programs that wait.
pub(crate) const BREAK_WINDOW_MS: u32 = 20_000;

/// Ask the core for [`BREAK_WINDOW_MS`]. With Kill Switch on nothing goes past the VPN anyway, but
/// there too a program that waits through a short break notices nothing, and one that is refused
/// shows an error. An older core does not know the key and keeps its six seconds.
fn hold_through_a_break(doc: &mut DocumentMut) {
    doc.insert(
        "postponement_window_ms",
        toml_edit::value(i64::from(BREAK_WINDOW_MS)),
    );
}

/// Apply the session edits to `doc`. Whitelisted edits only (SAFETY-01); the combination sweep in
/// the tests proves no combination turns Kill Switch off, adds a port other than 67 and 68, or
/// removes an excluded route other than the five LAN ranges and the IPv6 ranges named in the module
/// rules.
///
/// `real_path_key` is the canonical key of the profile being spawned; `http2_for` is compared to it.
pub fn apply_session_overrides(
    doc: &mut DocumentMut,
    overrides: &SessionOverrides,
    step: StepProtocol,
    real_path_key: &str,
) -> AppliedOverrides {
    let mut applied = AppliedOverrides::default();

    // D-07 / E-13.
    let wants_http2 =
        step == StepProtocol::Http2 || overrides.http2_for.as_deref() == Some(real_path_key);
    if wants_http2 {
        applied.http2_applied = force_http2(doc);
    }

    // D-10 / E-14 / E-18.
    let mut ports_changed = false;
    if overrides.force_killswitch {
        applied.killswitch_forced = force_killswitch_on(doc);
        // IN-03: only a Kill Switch the profile had OFF needs DHCP opened; a profile that already
        // runs it keeps the allow-port list its owner chose, empty or not.
        if applied.killswitch_forced {
            ports_changed = ensure_dhcp_ports(doc);
        }
    }

    // E-14.
    let lan_changed = overrides
        .lan_allowed
        .is_some_and(|allowed| apply_lan(doc, allowed));

    // R-02 / K2: only the hold core waits in recovery. Every other copy loses the key, whatever the
    // saved profile says, so a normal spawn keeps the core's own attempts.
    let (retry_changed, retry_removed) = set_connect_retry(doc, overrides.hold_core);
    applied.connect_retry_removed = retry_removed;

    // D-18: reads the Kill Switch AFTER the forced value, so a forced session never gets it twice.
    let close_link_local = endpoint_addresses_all_ipv4(doc);
    applied.ipv6_local_closed = close_ipv6_local(doc, close_link_local);
    applied.ipv6_added = complete_ipv6(doc);

    // After the look at the addresses above, so the hold blocks what the session blocked.
    let address_given = overrides.hold_core && dial_without_names(doc, &overrides.lost_names);
    if address_given {
        crate::logging::log_app(
            "INFO",
            "[hold] a name of the server cannot be looked up — it is dialled by address",
        );
    }

    applied.changed = applied.http2_applied
        || address_given
        || retry_changed
        || applied.killswitch_forced
        || ports_changed
        || lan_changed
        || applied.ipv6_local_closed
        || applied.ipv6_added;
    applied
}

/// Build the profile the core is spawned with: always one copy in the protected runtime folder.
///
/// E-13: the copy is written also when nothing was edited. It carries the session and egress
/// edits and the password from the store when the file has none; after the strip the real file
/// cannot start the core by itself.
///
/// - `Err(PROFILE_PASSWORD_MISSING)`: no password resolves for the profile on this computer (the
///   file has none and the store has no entry), so the core is not started (D-06).
/// - `Err(PROFILE_ENDPOINT_CHANGED)`: the stored password belongs to another server than the file
///   names, so it is not given to the core, and the core is not started (SEC-BIND-01).
/// - `Err(SESSION_OVERRIDE_FAILED)`: the copy cannot be made (the profile cannot be read or
///   parsed, or the copy cannot be written) and either an edit that cannot be skipped needs it
///   (the forced Kill Switch, the HTTP/2 step, the IPv6 close under Kill Switch with the local
///   network off, a file of TLS sessions, the switch against DNS leaks) or the copy write failed
///   and the real file holds no password of its own. The
///   caller must NOT spawn the real profile instead (FAIL-08).
/// - `Err(PROFILE_MISSING)` / `Err(PROFILE_INVALID)`: the profile is gone, or cannot be read or
///   parsed, no such edit is requested and the real file holds no password of its own.
/// - Only when the copy cannot be made, no such edit needs it and the real file holds its own
///   password is the real profile spawned.
///
/// The real profile is read under its lock. The only write to it is the resolver's absorb: a
/// plain-text password found there is moved into the store and stripped from the file (E-04).
pub fn prepare_spawn_config(
    real_path: &str,
    overrides: &SessionOverrides,
    step: StepProtocol,
) -> Result<PreparedSpawn, &'static str> {
    use crate::commands::ping;
    let mut overrides = overrides.clone();
    // The hold core starts when the server is lost, and the resolver is often gone with it.
    let (dialled, lost) = std::thread::scope(|scope| {
        let lost = overrides
            .hold_core
            .then(|| scope.spawn(|| ping::lost_names(real_path)));
        let dialled = ping::config_dial_ip(real_path);
        (dialled, lost.and_then(|names| names.join().ok()))
    });
    overrides.lost_names = lost.unwrap_or_default();
    let known = overrides.lost_names.iter().find_map(|(_, ip)| *ip);
    let decision = crate::net_egress::decide(dialled.or(known));
    prepare_with_writer(
        real_path,
        &overrides,
        step,
        &decision,
        crate::app_settings::load_app_settings().dns_inside,
        crate::net_egress::write_override_copy,
    )
}

/// [`prepare_spawn_config`] with the egress decision supplied, so tests do not depend on this
/// machine's adapters.
#[cfg(test)]
pub(crate) fn prepare_with_decision(
    real_path: &str,
    overrides: &SessionOverrides,
    step: StepProtocol,
    decision: &EgressDecision,
) -> Result<PreparedSpawn, &'static str> {
    prepare_with_writer(
        real_path,
        overrides,
        step,
        decision,
        false,
        crate::net_egress::write_override_copy,
    )
}

/// [`prepare_with_decision`] with the switch against DNS leaks and the copy writer supplied, so a
/// test can press the one and make the other fail.
fn prepare_with_writer(
    real_path: &str,
    overrides: &SessionOverrides,
    step: StepProtocol,
    decision: &EgressDecision,
    dns_inside: bool,
    write_copy: impl FnOnce(&DocumentMut) -> Result<PathBuf, String>,
) -> Result<PreparedSpawn, &'static str> {
    let key = crate::lifecycle::canonical_path_key(real_path);
    let http2_requested =
        step == StepProtocol::Http2 || overrides.http2_for.as_deref() == Some(key.as_str());
    // The hold core's copy carries the recovery key: spawning the real file instead would make it
    // exit after its attempts and open the internet, so it is never skipped either.
    let must_not_skip = overrides.force_killswitch || http2_requested || overrides.hold_core;
    let real_fallback = |facts: Option<SessionFacts>| PreparedSpawn {
        spawn_path: real_path.to_string(),
        copy: None,
        facts,
        bound_if: None,
    };
    // No base document: the real file may stand in only when no edit needs the copy and the file
    // holds the password itself, the same rule as a failed copy write below. Otherwise the core
    // would only fail with «Password is not specified». Only an edit that cannot be skipped makes
    // this a protection failure; without one the refusal names the profile (`profile_code`), so
    // the screen and the walk report do not blame the Kill Switch for a broken or missing file.
    let no_document = |profile_code: &'static str| {
        if must_not_skip {
            Err(SESSION_OVERRIDE_FAILED)
        } else if dns_inside || !crate::profile_store::file_holds_password(Path::new(real_path)) {
            Err(profile_code)
        } else {
            Ok(real_fallback(None))
        }
    };

    // D-29: no path, no profile text and no parser message in any line below.
    // The base document carries the password from the store when the file has none (E-13).
    let Ok(text) = crate::profile_store::read_text_with_password(Path::new(real_path)) else {
        crate::logging::log_app("WARN", "[session] profile could not be read — no override");
        // The read also parses, so a damaged file lands here too. Any read failure of a file
        // that exists is told as a damaged profile, as the core's own parse error was before.
        let code = if Path::new(real_path).exists() {
            PROFILE_INVALID
        } else {
            PROFILE_MISSING
        };
        return no_document(code);
    };
    let Ok(mut doc) = text.parse::<DocumentMut>() else {
        crate::logging::log_app("WARN", "[session] profile is not valid TOML — no override");
        return no_document(PROFILE_INVALID);
    };
    let real_facts = read_session_facts(&doc);

    // D-06: no password on this computer means no core start. An unreadable resolver is left to
    // the spawn below (the same "unsure" rule as the walk precheck), so only a certain `None`
    // stops here. E-05: a plain-text file value resolves first, so an unmigrated profile connects.
    if let Some(code) = no_password_code(real_path) {
        let line = if code == PROFILE_ENDPOINT_CHANGED {
            "[session] the profile names another server than its password was saved for — not started"
        } else {
            "[session] no stored password for the profile — not started"
        };
        crate::logging::log_app("WARN", line);
        return Err(code);
    }

    // Whether anything changed no longer matters: a copy is written either way.
    let session_cache_removed = doc.remove(SESSION_CACHE_KEY).is_some();
    // The core reads a table that is written inline too; the edits below would pass it by.
    crate::commands::config::spelled_out(doc.as_table_mut(), "endpoint");
    let proxy_removed = crate::commands::config::ensure_tun_listener(&mut doc);
    if proxy_removed {
        crate::logging::log_app(
            "INFO",
            "[session] the profile asks for a local proxy — started with the adapter instead",
        );
    }
    let routes_given = give_routes(&mut doc);
    if routes_given {
        crate::logging::log_app(
            "WARN",
            "[session] the profile names no routes for the tunnel — started with all of them",
        );
    }
    let bound = crate::net_egress::apply_egress_edits(&mut doc, decision);
    let applied = apply_session_overrides(&mut doc, overrides, step, &key);
    let dns_kept = dns_inside && keep_dns_inside(&mut doc);
    // Not a reason to refuse the start below: without the copy the core keeps its own six seconds.
    hold_through_a_break(&mut doc);
    // E-13: a copy is always written, also when nothing was edited. After the password strip the
    // real file cannot start the core, and the copy is the only file that carries the password.
    let facts = SessionFacts {
        killswitch_forced: applied.killswitch_forced,
        profile: real_facts.profile.clone(),
        ..read_session_facts(&doc)
    };

    match write_copy(&doc) {
        Ok(path) => Ok(PreparedSpawn {
            spawn_path: path.to_string_lossy().into_owned(),
            copy: Some(OverrideCopy(path)),
            facts: Some(facts),
            bound_if: decision.inject.filter(|_| bound),
        }),
        Err(_) => {
            crate::logging::log_app("WARN", "[session] override copy could not be written");
            // The IPv6 close belongs to the protections that are never skipped: the real profile
            // would leave the unique-local and link-local ranges outside the Kill Switch block
            // while the settings say the local network is closed.
            let blocked = overrides.force_killswitch
                || overrides.hold_core
                || applied.connect_retry_removed
                || (http2_requested && applied.http2_applied)
                || applied.ipv6_local_closed
                || dns_kept
                || session_cache_removed
                || proxy_removed
                || routes_given;
            // The real file may start the core only when it holds the password itself; otherwise
            // spawning it would only fail with «Password is not specified».
            if blocked || !crate::profile_store::file_holds_password(Path::new(real_path)) {
                Err(SESSION_OVERRIDE_FAILED)
            } else {
                Ok(real_fallback(Some(real_facts)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test profiles live in `user_data_dir()/so-tests` and copies in the protected runtime folder,
    /// both shared by every test of the run.
    static DATA_DIR_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const PASSWORD: &str = "s3cr3t-pw";

    fn array(items: &[&str]) -> String {
        let quoted: Vec<String> = items.iter().map(|i| format!("\"{i}\"")).collect();
        format!("[{}]", quoted.join(", "))
    }

    /// A modern app profile: IPv6 routed, Kill Switch on.
    fn profile(protocol: &str) -> String {
        let included = array(&[
            "0.0.0.0/0",
            IPV6_TUNNEL_INCLUDED[0],
            IPV6_TUNNEL_INCLUDED[1],
        ]);
        let excluded = array(&IPV6_LOCAL_EXCLUDED);
        format!(
            "# kept comment\nloglevel = \"info\"\nvpn_mode = \"general\"\nkillswitch_enabled = true\n\
             killswitch_allow_ports = [67, 68]\n\n[endpoint]\nhostname = \"vpn.example.com\"\n\
             addresses = [\"203.0.113.7:443\"]\nusername = \"user\"\npassword = \"{PASSWORD}\"\n\
             upstream_protocol = \"{protocol}\"\n\n[listener.tun]\nmtu_size = 1350\n\
             included_routes = {included}\nexcluded_routes = {excluded}\n"
        )
    }

    fn write_profile(name: &str, text: &str) -> PathBuf {
        let dir = crate::ssh::user_data_dir().join("so-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.toml"));
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Both guards: the data-dir tests, and the protected runtime folder a repair test replaces.
    fn lock() -> (
        std::sync::MutexGuard<'static, ()>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        (
            DATA_DIR_TESTS.lock().unwrap_or_else(|e| e.into_inner()),
            crate::protected_dir::RUNTIME_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn none() -> EgressDecision {
        EgressDecision::default()
    }

    fn copy_text(prepared: &PreparedSpawn) -> String {
        std::fs::read_to_string(prepared.copy.as_ref().expect("a copy was expected").path())
            .unwrap()
    }

    #[test]
    fn http2_step_on_an_http3_profile_spawns_a_copy_and_leaves_the_real_file_alone() {
        let _g = lock();
        let text = profile("http3");
        let real = write_profile("t1-http3", &text);
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
        )
        .expect("prepared");

        let copy = prepared.copy.as_ref().expect("a copy");
        assert_ne!(prepared.spawn_path, real.to_string_lossy());
        assert_eq!(Path::new(&prepared.spawn_path), copy.path());
        assert_eq!(
            copy.path().parent().unwrap(),
            crate::protected_dir::runtime_dir().unwrap()
        );
        let name = copy
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("connect_override-") && name.ends_with(".toml"),
            "{name}"
        );
        let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
        assert_eq!(doc["endpoint"]["upstream_protocol"].as_str(), Some("http2"));
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            text,
            "the real profile must not change"
        );
    }

    #[test]
    fn default_overrides_on_a_modern_profile_with_lan_on_still_spawn_a_copy() {
        let _g = lock();
        let mut excluded: Vec<&str> = LAN_RANGES.to_vec();
        excluded.extend(IPV6_LOCAL_EXCLUDED);
        let real = write_profile(
            "t1-modern",
            &fixture(Some(true), "auto", None, &modern_included(), &excluded),
        );
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        // E-13: even with nothing to edit, the core starts from a copy that carries the password.
        assert_ne!(prepared.spawn_path, real.to_string_lossy());
        assert!(prepared.copy.is_some());
    }

    #[test]
    fn a_modern_profile_with_kill_switch_on_and_lan_off_spawns_a_copy_without_the_ula() {
        let _g = lock();
        let text = profile("auto");
        let real = write_profile("t22-ula", &text);
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        assert_ne!(prepared.spawn_path, real.to_string_lossy());
        let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
        let excluded = routes(&doc, "excluded_routes");
        assert!(!excluded.iter().any(|r| r == IPV6_ULA), "{excluded:?}");
        for kept in IPV6_LOCAL_KEPT {
            assert!(excluded.iter().any(|r| r == kept), "{kept}");
        }
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            text,
            "the real profile must not change"
        );
    }

    #[test]
    fn dropping_the_copy_guard_deletes_the_file() {
        let _g = lock();
        let real = write_profile("t1-drop", &profile("http3"));
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
        )
        .expect("prepared");
        let path = prepared.copy.as_ref().expect("a copy").path().to_path_buf();
        assert!(path.exists());
        drop(prepared);
        assert!(!path.exists(), "the copy must go with its guard");
    }

    #[test]
    fn an_unreadable_profile_never_falls_back_to_a_real_file_without_a_password() {
        let _g = lock();
        let broken = write_profile("t1-broken", &format!("password = \"{PASSWORD}\nnot toml ["));
        let forced = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let err = prepare_with_decision(
            &broken.to_string_lossy(),
            &forced,
            StepProtocol::Profile,
            &none(),
        )
        .expect_err("a forced Kill Switch needs its copy");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);

        // No edit is requested, but a file that does not parse holds no password the core could
        // start with, so the real file is not spawned either. The refusal names the profile, not
        // the Kill Switch: nothing here was a protection edit.
        let err = prepare_with_decision(
            &broken.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect_err("the real file cannot start the core");
        assert_eq!(err, PROFILE_INVALID);

        // A file that is gone cannot hold a password either; it is named as missing.
        let gone = broken.with_file_name("t1-gone.toml");
        let _ = std::fs::remove_file(&gone);
        let err = prepare_with_decision(
            &gone.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect_err("an unreadable file cannot start the core");
        assert_eq!(err, PROFILE_MISSING);
        assert!(
            !gone.exists(),
            "nothing may be created for a missing profile"
        );

        // The HTTP/2 step is an edit that cannot be skipped: it keeps the protection code.
        let err = prepare_with_decision(
            &gone.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
        )
        .expect_err("the HTTP/2 step needs its copy");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);
    }

    #[test]
    fn two_prepares_get_distinct_copy_paths() {
        let _g = lock();
        let real = write_profile("t1-twice", &profile("http3"));
        let first = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
        )
        .expect("first");
        let second = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
        )
        .expect("second");
        assert_ne!(first.spawn_path, second.spawn_path);
        assert!(first.copy.as_ref().unwrap().path().exists());
        assert!(second.copy.as_ref().unwrap().path().exists());
    }

    // ── 38-07: the core always starts from a protected copy that carries the password ──

    /// Removes the store entry of a test profile when the test ends, also when it panics. While it
    /// lives, the profile's folder is the data root of this thread: only a profile directly in the
    /// data root has a stored password (E-08).
    struct StoredPassword(PathBuf);

    impl StoredPassword {
        fn new(profile: &Path) -> Self {
            crate::profile_store::set_profile_root_for_test(
                profile.parent().map(Path::to_path_buf),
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

    impl Drop for StoredPassword {
        fn drop(&mut self) {
            self.clear();
            crate::profile_store::set_profile_root_for_test(None);
        }
    }

    /// A profile text with no `password` line at all.
    fn without_password(text: &str) -> String {
        text.lines()
            .filter(|l| !l.trim_start().starts_with("password"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn copies_in_runtime_dir() -> usize {
        let dir = crate::protected_dir::runtime_dir().unwrap();
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with("connect_override-")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn a_stored_password_reaches_a_protected_copy_and_the_real_file_stays_as_it_is() {
        let _g = lock();
        let text = without_password(&profile("auto"));
        let real = write_profile("t38-07-stored", &text);
        let stored = StoredPassword::new(&real);
        stored.put("from-the-store");
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let copy = prepared.copy.as_ref().expect("E-13: always a copy");
        assert_eq!(
            copy.path().parent().unwrap(),
            crate::protected_dir::runtime_dir().unwrap()
        );
        let name = copy
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with("connect_override-") && name.ends_with(".toml"),
            "{name}"
        );
        let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
        assert_eq!(doc["endpoint"]["password"].as_str(), Some("from-the-store"));
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            text,
            "the real file must be byte-identical"
        );
    }

    #[test]
    fn a_plain_text_password_with_no_stored_secret_still_connects() {
        let _g = lock();
        let real = write_profile("t38-07-plain", &profile("auto"));
        drop(StoredPassword::new(&real));
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect("E-05: migration has not run, the file value wins");
        let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
        assert_eq!(doc["endpoint"]["password"].as_str(), Some(PASSWORD));
    }

    #[test]
    fn no_password_anywhere_refuses_the_connect_and_writes_no_copy() {
        let _g = lock();
        let real = write_profile("t38-07-none", &without_password(&profile("auto")));
        let _stored = StoredPassword::new(&real);
        let before = copies_in_runtime_dir();
        let err = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect_err("D-06: nothing to start the core with");
        assert_eq!(err, PROFILE_PASSWORD_MISSING);
        assert_eq!(err, "profile-password-missing");
        assert_eq!(copies_in_runtime_dir(), before, "no file may appear");
    }

    #[test]
    fn a_password_saved_for_another_server_refuses_the_connect_and_the_walk_passes_it() {
        let _g = lock();
        let text = without_password(&profile("auto"));
        let real = write_profile("t43-1-changed", &text);
        let stored = StoredPassword::new(&real);
        stored.put("from-the-store");
        // The first read binds the password to the server the file names.
        assert_eq!(precheck_profile(&real.to_string_lossy()), Ok(()));
        let mut doc: DocumentMut = text.parse().unwrap();
        doc["endpoint"]["hostname"] = toml_edit::value("other.example.test");
        std::fs::write(&real, doc.to_string()).unwrap();

        let before = copies_in_runtime_dir();
        let err = prepare_with_decision(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
        )
        .expect_err("SEC-BIND-01: the password belongs to another server");
        assert_eq!(err, PROFILE_ENDPOINT_CHANGED);
        assert_eq!(err, "profile-endpoint-changed");
        assert_eq!(copies_in_runtime_dir(), before, "no file may appear");
        assert_eq!(
            precheck_profile(&real.to_string_lossy()),
            Err(PROFILE_ENDPOINT_CHANGED)
        );
    }

    #[test]
    fn a_failed_copy_write_falls_back_to_the_real_file_only_when_it_holds_the_password() {
        let _g = lock();
        // The Kill Switch and the local ranges are already as the settings want them, so no edit
        // is required and only the password decides whether the real file may be spawned.
        let with = write_profile(
            "t38-07-fallback",
            &fixture(
                Some(true),
                "auto",
                None,
                &modern_included(),
                &five_lan_and_locals(),
            ),
        );
        let prepared = prepare_with_writer(
            &with.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
            false,
            failing_writer,
        )
        .expect("the file carries a plain-text password: the old fallback");
        assert_eq!(prepared.spawn_path, with.to_string_lossy());
        assert!(prepared.copy.is_none());

        let stored_only = write_profile(
            "t38-07-no-fallback",
            &without_password(&fixture(
                Some(true),
                "auto",
                None,
                &modern_included(),
                &five_lan_and_locals(),
            )),
        );
        let stored = StoredPassword::new(&stored_only);
        stored.put("from-the-store");
        let err = prepare_with_writer(
            &stored_only.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &none(),
            false,
            failing_writer,
        )
        .expect_err("the real file would only fail with a missing-password error");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);
    }

    #[test]
    fn every_session_waits_through_a_break() {
        let _g = lock();
        let own = format!("postponement_window_ms = 1\n{}", profile("http2"));
        let off =
            profile("http2").replace("killswitch_enabled = true", "killswitch_enabled = false");
        for (name, text) in [
            ("t46-break-on", &profile("http2")),
            ("t46-break-off", &off),
            ("t46-break-own", &own),
        ] {
            let real = write_profile(name, text);
            let prepared = prepare_with_decision(
                &real.to_string_lossy(),
                &SessionOverrides::default(),
                StepProtocol::Profile,
                &none(),
            )
            .expect("the profile starts");
            let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
            assert_eq!(
                doc["postponement_window_ms"].as_integer(),
                Some(i64::from(BREAK_WINDOW_MS)),
                "{name}"
            );
            assert_eq!(&std::fs::read_to_string(&real).unwrap(), text, "{name}");
        }
    }

    #[test]
    fn a_file_of_tls_sessions_never_reaches_the_core() {
        let _g = lock();
        let cached = format!("{SESSION_CACHE_KEY} = 'C:\\Users\\Public\\sessions'\n");
        let text = cached.clone()
            + &fixture(
                Some(true),
                "auto",
                None,
                &modern_included(),
                &five_lan_and_locals(),
            );
        let real = write_profile("t431-session-cache", &text);
        let start = |writer: fn(&DocumentMut) -> Result<PathBuf, String>| {
            prepare_with_writer(
                &real.to_string_lossy(),
                &SessionOverrides::default(),
                StepProtocol::Profile,
                &none(),
                false,
                writer,
            )
        };
        let prepared = start(crate::net_egress::write_override_copy).expect("the profile starts");
        let asked = format!("postponement_window_ms = {BREAK_WINDOW_MS}\n");
        let copy = copy_text(&prepared);
        assert!(copy.contains(&asked));
        assert_eq!(copy.replace(&asked, ""), text.replace(&cached, ""));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
        // Without a copy the core would read the key from the real file.
        assert_eq!(
            start(failing_writer).err(),
            Some(SESSION_OVERRIDE_FAILED),
            "the real file must not stand in"
        );
    }

    /// With a proxy for a listener the core says that it is ready like with the adapter, and every
    /// program goes past the VPN under «Подключено».
    #[test]
    fn a_profile_that_asks_for_a_local_proxy_is_started_with_the_adapter() {
        let _g = lock();
        let table = "[listener.socks]\naddress = \"127.0.0.1:1080\"\n";
        let inline = "listener = { socks = { address = \"127.0.0.1:1080\" } }\n";
        let endpoint = format!(
            "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"203.0.113.7:443\"]\n\
             username = \"user\"\npassword = \"{PASSWORD}\"\n"
        );
        for (name, text) in [
            ("proxy-table", format!("{endpoint}\n{table}")),
            ("proxy-inline", format!("{inline}\n{endpoint}")),
        ] {
            let real = write_profile(name, &text);
            let start = |writer: fn(&DocumentMut) -> Result<PathBuf, String>| {
                prepare_with_writer(
                    &real.to_string_lossy(),
                    &SessionOverrides::default(),
                    StepProtocol::Profile,
                    &none(),
                    true,
                    writer,
                )
            };
            let prepared = start(crate::net_egress::write_override_copy).expect("prepared");
            let copy: DocumentMut = copy_text(&prepared).parse().unwrap();
            assert!(copy["listener"].get("socks").is_none(), "{name}");
            let tun = &copy["listener"]["tun"];
            assert!(tun["included_routes"].to_string().contains("0.0.0.0/0"));
            assert_eq!(tun["block_outside_dns"].as_bool(), Some(true), "{name}");
            assert_eq!(copy["endpoint"]["password"].as_str(), Some(PASSWORD));
            assert_eq!(
                start(failing_writer).err(),
                Some(SESSION_OVERRIDE_FAILED),
                "{name}: the real file must not stand in"
            );
        }
    }

    /// A tunnel without routes takes nothing, under a green «Подключено». The copy gets all of
    /// them, and the real file may not stand in for it.
    #[test]
    fn a_tunnel_without_routes_is_never_started() {
        let _g = lock();
        let endpoint = format!(
            "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"203.0.113.7:443\"]\n\
             username = \"user\"\npassword = \"{PASSWORD}\"\n"
        );
        for (name, killswitch, tun) in [
            ("routes-missing", false, "mtu_size = 1350"),
            ("routes-empty", false, "included_routes = []"),
            ("routes-blank", false, "included_routes = [\" \"]"),
            ("routes-no-list", false, "included_routes = \"0.0.0.0/0\""),
            ("routes-missing-ks", true, "mtu_size = 1350"),
        ] {
            let real = write_profile(
                name,
                &format!("killswitch_enabled = {killswitch}\n{endpoint}\n[listener.tun]\n{tun}\n"),
            );
            let start = |writer: fn(&DocumentMut) -> Result<PathBuf, String>| {
                prepare_with_writer(
                    &real.to_string_lossy(),
                    &SessionOverrides::default(),
                    StepProtocol::Profile,
                    &none(),
                    false,
                    writer,
                )
            };
            let prepared = start(crate::net_egress::write_override_copy).expect("prepared");
            let copy: DocumentMut = copy_text(&prepared).parse().unwrap();
            assert_eq!(
                routes(&copy, "included_routes"),
                [
                    IPV4_DEFAULT,
                    IPV6_TUNNEL_INCLUDED[0],
                    IPV6_TUNNEL_INCLUDED[1]
                ],
                "{name}"
            );
            assert_eq!(
                start(failing_writer).err(),
                Some(SESSION_OVERRIDE_FAILED),
                "{name}: the real file must not stand in"
            );
        }
        // Routes somebody chose stay what they are.
        let mut doc = doc_of("[listener.tun]\nincluded_routes = [\"10.1.0.0/16\"]\n");
        assert!(!give_routes(&mut doc));
    }

    /// The default route may be written as two halves; IPv6 must not stay outside then, and the
    /// core does not see to it itself.
    #[test]
    fn ipv4_written_in_halves_brings_ipv6_into_the_tunnel_too() {
        let halves = IPV4_HALVES;
        let with_ipv6 = [halves[0], halves[1], "::/1", IPV6_TUNNEL_INCLUDED[1]];
        let apply = |killswitch: bool, excluded: &[&str]| {
            let mut doc = doc_of(&fixture(Some(killswitch), "auto", None, &halves, excluded));
            apply_session_overrides(
                &mut doc,
                &SessionOverrides::default(),
                StepProtocol::Profile,
                KEY,
            );
            doc
        };
        // Kill Switch off, on with the local network open, and on with it closed.
        for (killswitch, excluded) in [(false, &[][..]), (true, &LAN_RANGES[..]), (true, &[][..])] {
            let doc = apply(killswitch, excluded);
            assert_eq!(routes(&doc, "included_routes"), with_ipv6, "{killswitch}");
            let outside = routes(&doc, "excluded_routes");
            for kept in IPV6_LOCAL_KEPT {
                assert!(outside.iter().any(|r| r == kept), "{kept} stays outside");
            }
            let lan_open = !excluded.is_empty() || !killswitch;
            assert_eq!(outside.iter().any(|r| r == IPV6_ULA), lan_open);
        }
        // One half is not all of IPv4.
        let mut doc = doc_of(&fixture(Some(false), "auto", None, &halves[..1], &[]));
        assert!(!complete_ipv6(&mut doc));
    }

    /// The edits of a session reach a profile whose tables are written inline.
    #[test]
    fn a_profile_with_inline_tables_gets_the_edits_of_the_session() {
        let _g = lock();
        let real = write_profile(
            "inline-tables",
            &format!(
                "endpoint = {{ hostname = \"vpn.example.com\", addresses = [\"203.0.113.7:443\"], \
                 username = \"user\", password = \"{PASSWORD}\", upstream_protocol = \"http3\" }}\n\
                 listener = {{ tun = {{ mtu_size = 1350, included_routes = [\"0.0.0.0/0\"] }} }}\n"
            ),
        );
        let prepared = prepare_with_writer(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
            true,
            crate::net_egress::write_override_copy,
        )
        .expect("prepared");
        let copy: DocumentMut = copy_text(&prepared).parse().unwrap();
        assert_eq!(
            copy["endpoint"]["upstream_protocol"].as_str(),
            Some("http2")
        );
        let tun = &copy["listener"]["tun"];
        assert_eq!(tun["mtu_size"].as_integer(), Some(1350));
        assert_eq!(tun["block_outside_dns"].as_bool(), Some(true));
    }

    // ── The switch against DNS leaks, one for every connection ───────────────────────────────

    #[test]
    fn the_switch_against_dns_leaks_reaches_the_core_and_leaves_the_profile_alone() {
        let _g = lock();
        let plain = profile("http2");
        let mtu = "mtu_size = 1350\n";
        let by_hand = plain.replace(mtu, &format!("{mtu}block_outside_dns = true\n"));
        let refused = plain.replace(mtu, &format!("{mtu}block_outside_dns = false\n"));
        for (name, text, pressed, expected) in [
            ("dns-inside-off", &plain, false, None),
            ("dns-inside-on", &plain, true, Some(true)),
            ("dns-inside-by-hand", &by_hand, false, Some(true)),
            ("dns-inside-over-false", &refused, true, Some(true)),
        ] {
            let real = write_profile(name, text);
            let prepared = prepare_with_writer(
                &real.to_string_lossy(),
                &SessionOverrides::default(),
                StepProtocol::Profile,
                &none(),
                pressed,
                crate::net_egress::write_override_copy,
            )
            .expect("prepared");
            let copy: DocumentMut = copy_text(&prepared).parse().unwrap();
            assert_eq!(
                copy["listener"]["tun"]
                    .get("block_outside_dns")
                    .and_then(|item| item.as_bool()),
                expected,
                "{name}"
            );
            assert_eq!(&std::fs::read_to_string(&real).unwrap(), text, "{name}");
        }
    }

    /// The core arms its rule only beside the DNS servers it sets for the tunnel itself.
    #[test]
    fn a_profile_that_sets_no_dns_for_a_tunnel_is_left_as_it_is_by_the_dns_switch() {
        for text in [
            "[listener.socks]\naddress = \"127.0.0.1:1080\"\n",
            "[listener.tun]\nchange_system_dns = false\n",
        ] {
            let mut doc = doc_of(text);
            assert!(!keep_dns_inside(&mut doc), "{text}");
            assert_eq!(doc.to_string(), text);
        }
    }

    /// The real file does not carry the switch, so it may not stand in for a copy that cannot be
    /// written: the user would see the switch on and the provider would see the names.
    #[test]
    fn no_core_starts_without_the_pressed_switch_against_dns_leaks() {
        let _g = lock();
        let real = write_profile(
            "dns-inside-write-fails",
            &fixture(
                Some(true),
                "auto",
                None,
                &modern_included(),
                &five_lan_and_locals(),
            ),
        );
        let start = |pressed: bool| {
            prepare_with_writer(
                &real.to_string_lossy(),
                &SessionOverrides::default(),
                StepProtocol::Profile,
                &none(),
                pressed,
                failing_writer,
            )
        };
        assert!(start(false).is_ok(), "nothing else needs the copy");
        assert_eq!(start(true).err(), Some(SESSION_OVERRIDE_FAILED));
    }

    #[test]
    fn every_start_of_a_core_reads_the_stored_dns_switch() {
        let source = include_str!("session_override.rs").replace("\r\n", "\n");
        let body = source
            .split("pub fn prepare_spawn_config(")
            .nth(1)
            .and_then(|tail| tail.split("\n}\n").next())
            .expect("the door of every start");
        assert!(body.contains("crate::app_settings::load_app_settings().dns_inside"));
    }

    #[test]
    fn a_missing_password_is_a_stable_ascii_code() {
        assert!(PROFILE_PASSWORD_MISSING
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-'));
    }

    // ── Task 2: the transform only ever adds protection ──────────────────────────────────────

    const KEY: &str = "c:/profiles/this.toml";

    /// A profile with the pieces the transform touches. `ks` None leaves `killswitch_enabled` out.
    fn fixture(
        ks: Option<bool>,
        protocol: &str,
        ports: Option<&[i64]>,
        included: &[&str],
        excluded: &[&str],
    ) -> String {
        let mut text = String::from("# kept comment\nloglevel = \"info\"\ncustom_key = 1\n");
        if let Some(v) = ks {
            text.push_str(&format!("killswitch_enabled = {v}\n"));
        }
        if let Some(p) = ports {
            let items: Vec<String> = p.iter().map(|n| n.to_string()).collect();
            text.push_str(&format!(
                "killswitch_allow_ports = [{}]\n",
                items.join(", ")
            ));
        }
        text.push_str(&format!(
            "\n[endpoint]\nhostname = \"vpn.example.com\"\npassword = \"{PASSWORD}\"\n\
             upstream_protocol = \"{protocol}\"\n\
             \n[listener.tun]\nincluded_routes = {}\nexcluded_routes = {}\n",
            array(included),
            array(excluded),
        ));
        text
    }

    /// Add an `[endpoint] addresses` line after the hostname (or leave the text alone for None).
    fn with_addresses(text: &str, addresses: Option<&[&str]>) -> String {
        match addresses {
            None => text.to_string(),
            Some(list) => text.replace(
                "hostname = \"vpn.example.com\"\n",
                &format!(
                    "hostname = \"vpn.example.com\"\naddresses = {}\n",
                    array(list)
                ),
            ),
        }
    }

    fn modern_included() -> Vec<&'static str> {
        vec![
            "0.0.0.0/0",
            IPV6_TUNNEL_INCLUDED[0],
            IPV6_TUNNEL_INCLUDED[1],
        ]
    }

    fn doc_of(text: &str) -> DocumentMut {
        text.parse().expect("fixture parses")
    }

    fn routes(doc: &DocumentMut, key: &str) -> Vec<String> {
        strings_of(tun_table(doc).and_then(|t| t.get(key)))
    }

    fn ports_of(doc: &DocumentMut) -> Vec<i64> {
        doc.get("killswitch_allow_ports")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_integer()).collect())
            .unwrap_or_default()
    }

    fn ks_of(doc: &DocumentMut) -> Option<bool> {
        doc.get("killswitch_enabled").and_then(|v| v.as_bool())
    }

    #[test]
    fn no_combination_of_overrides_weakens_protection() {
        let own_excluded = ["192.168.1.5/32", LAN_RANGES[0], IPV6_LOCAL_EXCLUDED[0]];
        let mut all_locals: Vec<&str> = vec!["192.168.1.5/32", LAN_RANGES[0]];
        all_locals.extend(IPV6_LOCAL_EXCLUDED);
        let fixtures = [
            fixture(
                Some(true),
                "http3",
                Some(&[8080]),
                &modern_included(),
                &own_excluded,
            ),
            fixture(Some(false), "http3", None, &["0.0.0.0/0"], &own_excluded),
            fixture(None, "auto", Some(&[53, 67]), &["0.0.0.0/0"], &own_excluded),
            fixture(
                Some(true),
                "http3",
                Some(&[8080]),
                &modern_included(),
                &all_locals,
            ),
            fixture(Some(false), "auto", None, &modern_included(), &all_locals),
            fixture(Some(true), "auto", None, &["0.0.0.0/0"], &all_locals),
            with_addresses(
                &fixture(
                    Some(true),
                    "http3",
                    Some(&[8080]),
                    &modern_included(),
                    &all_locals,
                ),
                Some(&["203.0.113.7:443"]),
            ),
            with_addresses(
                &fixture(Some(false), "auto", None, &["0.0.0.0/0"], &all_locals),
                Some(&["203.0.113.7:443"]),
            ),
            with_addresses(
                &fixture(
                    Some(true),
                    "auto",
                    None,
                    &["0.0.0.0/0", GLOBAL_UNICAST],
                    &all_locals,
                ),
                Some(&["203.0.113.7:443"]),
            ),
            fixture(
                Some(false),
                "auto",
                None,
                &["0.0.0.0/0", GLOBAL_UNICAST],
                &own_excluded,
            ),
        ];
        let steps = [StepProtocol::Profile, StepProtocol::Http2];
        let lans = [None, Some(true), Some(false)];
        let http2 = [
            None,
            Some(KEY.to_string()),
            Some("c:/other.toml".to_string()),
        ];
        for text in &fixtures {
            let before = doc_of(text);
            let before_ports = ports_of(&before);
            let before_excluded = routes(&before, "excluded_routes");
            let before_included = routes(&before, "included_routes");
            for (force, hold) in [(false, false), (true, false), (false, true), (true, true)] {
                for lan in lans {
                    for h2 in &http2 {
                        for step in steps {
                            let overrides = SessionOverrides {
                                force_killswitch: force,
                                lan_allowed: lan,
                                http2_for: h2.clone(),
                                carry_for_reconnect: false,
                                session_key: None,
                                carried_profile: None,
                                hold_core: hold,
                                lost_names: Vec::new(),
                            };
                            let mut doc = doc_of(text);
                            apply_session_overrides(&mut doc, &overrides, step, KEY);
                            let case = format!(
                                "force={force} hold={hold} lan={lan:?} h2={h2:?} step={step:?}"
                            );
                            // The hold core's key changes how the core waits, never what it blocks.
                            assert_eq!(
                                doc.get("connect_retry").and_then(|i| i.as_str()),
                                hold.then_some("recovery"),
                                "{case}"
                            );
                            if force {
                                assert_eq!(ks_of(&doc), Some(true), "{case}");
                            } else {
                                assert_eq!(ks_of(&doc), ks_of(&before), "{case}");
                            }
                            let ports = ports_of(&doc);
                            assert!(!ports.contains(&53) || before_ports.contains(&53), "{case}");
                            for port in &ports {
                                assert!(
                                    before_ports.contains(port) || DHCP_PORTS.contains(port),
                                    "port {port} added: {case}"
                                );
                            }
                            let after_excluded = routes(&doc, "excluded_routes");
                            // G-36-4: the unique-local range may go, but only under the edited
                            // doc's own Kill Switch and only while the LAN is not fully allowed.
                            let ula_may_go = ks_of(&doc) == Some(true)
                                && !LAN_RANGES
                                    .iter()
                                    .all(|r| after_excluded.iter().any(|e| e == r));
                            // Link-local follows the owner's rule: only a server set by IPv4
                            // address(es) alone (2026-10-26).
                            let link_local_may_go = ula_may_go && endpoint_addresses_all_ipv4(&doc);
                            for route in &before_excluded {
                                let lan = LAN_RANGES.contains(&route.as_str());
                                let ula = route == IPV6_ULA && ula_may_go;
                                let link = route == IPV6_LINK_LOCAL && link_local_may_go;
                                if !lan && !ula && !link {
                                    assert!(
                                        after_excluded.contains(route),
                                        "{route} removed: {case}"
                                    );
                                }
                            }
                            for kept in IPV6_LOCAL_KEPT {
                                if before_excluded.iter().any(|r| r == kept) {
                                    assert!(
                                        after_excluded.iter().any(|r| r == kept),
                                        "{kept} removed: {case}"
                                    );
                                }
                            }
                            let after_included = routes(&doc, "included_routes");
                            for route in &before_included {
                                assert!(
                                    after_included.contains(route),
                                    "{route} removed from included: {case}"
                                );
                            }
                            // CR-02: the only routes ever added are the two halves and the two
                            // closed ranges, and the closed ranges only under the effective Kill
                            // Switch with the LAN not fully allowed.
                            for route in after_included
                                .iter()
                                .filter(|r| !before_included.contains(r))
                            {
                                let closed_range =
                                    (route == IPV6_ULA || route == IPV6_LINK_LOCAL) && ula_may_go;
                                assert!(
                                    IPV6_TUNNEL_INCLUDED.contains(&route.as_str()) || closed_range,
                                    "{route} added to included: {case}"
                                );
                                assert!(!IPV6_LOCAL_KEPT.contains(&route.as_str()), "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_forced_kill_switch_keeps_the_users_ports_and_adds_only_dhcp() {
        let force = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        for (before, after) in [
            (Some(&[8080i64][..]), vec![8080, 67, 68]),
            (None, vec![67, 68]),
            (Some(&[67][..]), vec![67, 68]),
            (Some(&[68, 67][..]), vec![68, 67]),
        ] {
            let mut doc = doc_of(&fixture(
                Some(false),
                "auto",
                before,
                &modern_included(),
                &[],
            ));
            apply_session_overrides(&mut doc, &force, StepProtocol::Profile, KEY);
            assert_eq!(ports_of(&doc), after);
            assert!(!ports_of(&doc).contains(&53));
        }
    }

    #[test]
    fn a_profile_that_already_has_kill_switch_on_keeps_its_allow_ports_untouched() {
        // IN-03: a deliberate empty list (or any list) is not edited when nothing is forced.
        let force = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        for before in [&[][..], &[8080i64][..], &[67][..]] {
            let mut doc = doc_of(&fixture(
                Some(true),
                "auto",
                Some(before),
                &modern_included(),
                &[],
            ));
            let applied = apply_session_overrides(&mut doc, &force, StepProtocol::Profile, KEY);
            assert_eq!(
                ports_of(&doc),
                before,
                "ports of a profile with Kill Switch on"
            );
            assert!(!applied.killswitch_forced);
        }
        // An absent key is not written either.
        let mut doc = doc_of(&fixture(Some(true), "auto", None, &modern_included(), &[]));
        apply_session_overrides(&mut doc, &force, StepProtocol::Profile, KEY);
        assert!(doc.get("killswitch_allow_ports").is_none());
    }

    #[test]
    fn the_lan_value_adds_the_five_ranges_once_or_removes_exactly_them() {
        let own = "192.168.1.5/32";
        let base = fixture(
            Some(true),
            "auto",
            None,
            &modern_included(),
            &[own, IPV6_LOCAL_EXCLUDED[0]],
        );

        let on = SessionOverrides {
            lan_allowed: Some(true),
            ..SessionOverrides::default()
        };
        let mut doc = doc_of(&base);
        apply_session_overrides(&mut doc, &on, StepProtocol::Profile, KEY);
        apply_session_overrides(&mut doc, &on, StepProtocol::Profile, KEY);
        let excluded = routes(&doc, "excluded_routes");
        for range in LAN_RANGES {
            assert_eq!(
                excluded.iter().filter(|r| r.as_str() == range).count(),
                1,
                "{range}"
            );
        }
        assert!(excluded.contains(&own.to_string()));
        assert!(read_session_facts(&doc).lan_allowed);

        let off = SessionOverrides {
            lan_allowed: Some(false),
            ..SessionOverrides::default()
        };
        apply_session_overrides(&mut doc, &off, StepProtocol::Profile, KEY);
        assert_eq!(
            routes(&doc, "excluded_routes"),
            vec![own.to_string(), IPV6_LOCAL_EXCLUDED[0].to_string()]
        );

        let untouched = SessionOverrides {
            lan_allowed: None,
            ..SessionOverrides::default()
        };
        let mut doc = doc_of(&base);
        let applied = apply_session_overrides(&mut doc, &untouched, StepProtocol::Profile, KEY);
        assert!(!applied.changed);
        assert_eq!(doc.to_string(), base);
    }

    #[test]
    fn a_profile_without_the_key_reads_kill_switch_off_and_a_forced_one_says_so() {
        let _g = lock();
        let text = fixture(None, "auto", None, &modern_included(), &[]);
        assert!(
            !read_session_facts(&doc_of(&text)).killswitch,
            "the core's default is off"
        );

        let real = write_profile("t2-keyless", &text);
        let force = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &force,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let facts = prepared.facts.as_ref().expect("facts");
        assert!(facts.killswitch && facts.killswitch_forced);
        assert_eq!(ks_of(&doc_of(&copy_text(&prepared))), Some(true));

        let on = write_profile(
            "t2-ks-on",
            &fixture(Some(true), "auto", Some(&[67, 68]), &modern_included(), &[]),
        );
        let kept = prepare_with_decision(
            &on.to_string_lossy(),
            &force,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        // E-13: a copy is written even when nothing is edited; the Kill Switch stays as it was.
        assert!(kept.copy.is_some(), "the core always starts from a copy");
        assert_eq!(ks_of(&doc_of(&copy_text(&kept))), Some(true));
        assert!(kept.facts.as_ref().unwrap().killswitch);
        assert!(!kept.facts.as_ref().unwrap().killswitch_forced);
    }

    #[test]
    fn a_legacy_profile_without_kill_switch_gets_ipv6_into_the_tunnel() {
        let none_set = SessionOverrides::default();
        let legacy = |ks| fixture(ks, "auto", None, &["0.0.0.0/0"], &[]);

        for ks in [Some(false), None] {
            let mut doc = doc_of(&legacy(ks));
            let applied = apply_session_overrides(&mut doc, &none_set, StepProtocol::Profile, KEY);
            assert!(applied.ipv6_added && applied.changed);
            assert_eq!(
                routes(&doc, "included_routes"),
                [
                    "0.0.0.0/0",
                    IPV6_TUNNEL_INCLUDED[0],
                    IPV6_TUNNEL_INCLUDED[1]
                ]
            );
            assert_eq!(routes(&doc, "excluded_routes"), IPV6_LOCAL_EXCLUDED);
            assert!(read_session_facts(&doc).ipv6_routed);
        }

        // Kill Switch on, LAN allowed: the fork adds the IPv6 entries itself, the copy must not.
        let mut doc = doc_of(&fixture(
            Some(true),
            "auto",
            None,
            &["0.0.0.0/0"],
            &LAN_RANGES,
        ));
        let applied = apply_session_overrides(&mut doc, &none_set, StepProtocol::Profile, KEY);
        assert!(!applied.ipv6_added && !applied.changed);
        // A forced Kill Switch makes the effective value ON, so the fork covers IPv6 as well.
        let force = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let mut doc = doc_of(&legacy(Some(false)));
        let applied = apply_session_overrides(&mut doc, &force, StepProtocol::Profile, KEY);
        assert!(!applied.ipv6_added);
        // A profile that already routes IPv6 gets no IPv6 edit.
        let routed = fixture(
            Some(false),
            "auto",
            None,
            &["0.0.0.0/0", IPV6_TUNNEL_INCLUDED[0]],
            &[],
        );
        let mut doc = doc_of(&routed);
        assert!(
            !apply_session_overrides(&mut doc, &none_set, StepProtocol::Profile, KEY).ipv6_added
        );
        // No default route, nothing to complete.
        let mut doc = doc_of(&fixture(Some(false), "auto", None, &["10.1.0.0/16"], &[]));
        assert!(!apply_session_overrides(&mut doc, &none_set, StepProtocol::Profile, KEY).changed);
    }

    // ── Plan 36-22 (G-36-4): IPv6 local ranges under Kill Switch with LAN off ────────────────

    const OWN_ROUTE: &str = "192.168.1.5/32";

    fn locals_with_own() -> Vec<&'static str> {
        let mut all = vec![OWN_ROUTE];
        all.extend(IPV6_LOCAL_EXCLUDED);
        all
    }

    fn five_lan_and_locals() -> Vec<&'static str> {
        let mut all: Vec<&str> = LAN_RANGES.to_vec();
        all.extend(IPV6_LOCAL_EXCLUDED);
        all
    }

    #[test]
    fn kill_switch_on_with_lan_off_moves_only_the_ula_into_the_blocked_set() {
        let text = fixture(
            Some(true),
            "auto",
            None,
            &modern_included(),
            &locals_with_own(),
        );
        let mut doc = doc_of(&text);
        let applied = apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert!(applied.ipv6_local_closed && applied.changed);
        assert_eq!(
            routes(&doc, "excluded_routes"),
            [OWN_ROUTE, "::1/128", IPV6_LINK_LOCAL, "ff00::/8"]
        );
        assert_eq!(routes(&doc, "included_routes"), modern_included());
    }

    #[test]
    fn the_ula_stays_open_when_the_lan_is_allowed() {
        let allowed_in_file = fixture(
            Some(true),
            "auto",
            None,
            &modern_included(),
            &five_lan_and_locals(),
        );
        let mut doc = doc_of(&allowed_in_file);
        let applied = apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert!(!applied.ipv6_local_closed && !applied.changed);
        assert_eq!(doc.to_string(), allowed_in_file);

        // The session value wins over the file: the five ranges go in, the ULA stays.
        let off_in_file = fixture(
            Some(true),
            "auto",
            None,
            &modern_included(),
            &IPV6_LOCAL_EXCLUDED,
        );
        let mut doc = doc_of(&off_in_file);
        let on = SessionOverrides {
            lan_allowed: Some(true),
            ..SessionOverrides::default()
        };
        let applied = apply_session_overrides(&mut doc, &on, StepProtocol::Profile, KEY);
        assert!(!applied.ipv6_local_closed);
        assert!(routes(&doc, "excluded_routes")
            .iter()
            .any(|r| r == IPV6_ULA));

        // And the other way round: a session that turns the LAN off closes it.
        let mut doc = doc_of(&allowed_in_file);
        let off = SessionOverrides {
            lan_allowed: Some(false),
            ..SessionOverrides::default()
        };
        let applied = apply_session_overrides(&mut doc, &off, StepProtocol::Profile, KEY);
        assert!(applied.ipv6_local_closed);
        assert!(!routes(&doc, "excluded_routes")
            .iter()
            .any(|r| r == IPV6_ULA));
    }

    #[test]
    fn a_profile_with_kill_switch_off_keeps_its_ipv6_ranges() {
        for ks in [Some(false), None] {
            let text = fixture(ks, "auto", None, &modern_included(), &locals_with_own());
            let mut doc = doc_of(&text);
            let applied = apply_session_overrides(
                &mut doc,
                &SessionOverrides::default(),
                StepProtocol::Profile,
                KEY,
            );
            assert!(!applied.ipv6_local_closed && !applied.changed);
            assert_eq!(doc.to_string(), text);
        }
    }

    #[test]
    fn a_forced_kill_switch_counts_as_on_for_the_ula() {
        let text = fixture(
            Some(false),
            "auto",
            None,
            &modern_included(),
            &locals_with_own(),
        );
        let mut doc = doc_of(&text);
        let force = SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(false),
            ..SessionOverrides::default()
        };
        let applied = apply_session_overrides(&mut doc, &force, StepProtocol::Profile, KEY);
        assert!(applied.killswitch_forced && applied.ipv6_local_closed);
        let excluded = routes(&doc, "excluded_routes");
        assert!(!excluded.iter().any(|r| r == IPV6_ULA));
        for kept in IPV6_LOCAL_KEPT {
            assert!(excluded.iter().any(|r| r == kept), "{kept}");
        }
        assert_eq!(ports_of(&doc), [67, 68]);
    }

    #[test]
    fn a_legacy_profile_with_kill_switch_on_and_lan_off_gets_the_halves_and_the_kept_ranges() {
        let text = fixture(Some(true), "auto", None, &["0.0.0.0/0"], &[OWN_ROUTE]);
        let mut doc = doc_of(&text);
        let applied = apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert!(applied.ipv6_local_closed && applied.changed);
        assert!(
            !applied.ipv6_added,
            "the Kill Switch-off completion is not the one acting"
        );
        assert_eq!(
            routes(&doc, "included_routes"),
            [
                "0.0.0.0/0",
                IPV6_TUNNEL_INCLUDED[0],
                IPV6_TUNNEL_INCLUDED[1]
            ]
        );
        let excluded = routes(&doc, "excluded_routes");
        assert_eq!(
            excluded,
            [OWN_ROUTE, "::1/128", "ff00::/8", IPV6_LINK_LOCAL]
        );
        assert!(!excluded.iter().any(|r| r == IPV6_ULA));
        assert!(read_session_facts(&doc).ipv6_routed);

        // A second pass is a no-op.
        let again = apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert!(!again.changed);
    }

    #[test]
    fn a_selective_profile_is_left_alone_by_the_ipv6_close() {
        let text = fixture(
            Some(true),
            "auto",
            None,
            &["10.1.0.0/16"],
            &locals_with_own(),
        );
        let mut doc = doc_of(&text);
        let applied = apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert!(!applied.ipv6_local_closed && !applied.changed);
        assert_eq!(doc.to_string(), text);
    }

    // ── Review round 2, CR-02: the close must reach profiles whose IPv6 route does not cover it ──

    /// The official default IPv6 route: global unicast only, so neither local range is inside it.
    const GLOBAL_UNICAST: &str = "2000::/3"; // pii-gate-allow: the official default IPv6 route, not an address.

    fn off_lan_overrides() -> SessionOverrides {
        SessionOverrides {
            lan_allowed: Some(false),
            ..SessionOverrides::default()
        }
    }

    #[test]
    fn the_official_default_routes_get_the_local_ranges_added_and_not_excluded() {
        let text = with_addresses(
            &fixture(
                Some(true),
                "auto",
                None,
                &["0.0.0.0/0", GLOBAL_UNICAST],
                &[OWN_ROUTE, "::1/128", "ff00::/8"],
            ),
            Some(&["203.0.113.7:443"]),
        );
        let mut doc = doc_of(&text);
        let applied =
            apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(applied.ipv6_local_closed && applied.changed);
        let included = routes(&doc, "included_routes");
        assert_eq!(
            included,
            ["0.0.0.0/0", GLOBAL_UNICAST, IPV6_ULA, IPV6_LINK_LOCAL]
        );
        let excluded = routes(&doc, "excluded_routes");
        assert!(!excluded
            .iter()
            .any(|r| r == IPV6_ULA || r == IPV6_LINK_LOCAL));
        assert_eq!(excluded, [OWN_ROUTE, "::1/128", "ff00::/8"]);
        for kept in IPV6_LOCAL_KEPT {
            assert!(!included.iter().any(|r| r == kept), "{kept} must stay out");
        }

        // A second pass changes nothing (the ranges are routed now).
        let again =
            apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(!again.ipv6_local_closed && !again.changed);
    }

    #[test]
    fn a_server_by_name_keeps_link_local_out_of_the_added_routes() {
        let text = fixture(
            Some(true),
            "auto",
            None,
            &["0.0.0.0/0", GLOBAL_UNICAST],
            &[OWN_ROUTE],
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert_eq!(
            routes(&doc, "included_routes"),
            ["0.0.0.0/0", GLOBAL_UNICAST, IPV6_ULA]
        );
    }

    #[test]
    fn the_local_ranges_are_taken_out_of_the_excluded_list_and_routed_instead() {
        // The ranges were excluded (the fork's own default) and no included route contains them.
        let text = with_addresses(
            &fixture(
                Some(true),
                "auto",
                None,
                &["0.0.0.0/0", GLOBAL_UNICAST],
                &locals_with_own(),
            ),
            Some(&["203.0.113.7:443"]),
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert_eq!(
            routes(&doc, "excluded_routes"),
            [OWN_ROUTE, "::1/128", "ff00::/8"]
        );
        assert_eq!(
            routes(&doc, "included_routes"),
            ["0.0.0.0/0", GLOBAL_UNICAST, IPV6_ULA, IPV6_LINK_LOCAL]
        );
    }

    #[test]
    fn a_global_default_spelled_as_the_whole_space_does_not_reach_the_local_ranges() {
        // The core narrows `::/0` to the global unicast range.
        let text = fixture(
            Some(true),
            "auto",
            None,
            &["0.0.0.0/0", "::/0"],
            &[OWN_ROUTE],
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(routes(&doc, "included_routes")
            .iter()
            .any(|r| r == IPV6_ULA));
    }

    #[test]
    fn a_profile_with_no_ipv6_route_gets_the_local_ranges_into_the_routed_set() {
        let text = fixture(Some(true), "auto", None, &["0.0.0.0/0"], &[OWN_ROUTE]);
        let mut doc = doc_of(&text);
        let applied =
            apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(applied.ipv6_local_closed);
        let included = routes(&doc, "included_routes");
        let excluded = routes(&doc, "excluded_routes");
        assert!(included_covers(&included, IPV6_ULA), "{included:?}");
        assert!(!excluded.iter().any(|r| r == IPV6_ULA));
        for kept in IPV6_LOCAL_KEPT {
            assert!(excluded.iter().any(|r| r == kept), "{kept}");
        }
    }

    #[test]
    fn a_covering_route_is_not_duplicated_and_only_loses_the_exclusion() {
        let covering = [
            "0.0.0.0/0",
            IPV6_TUNNEL_INCLUDED[0],
            IPV6_TUNNEL_INCLUDED[1],
        ];
        let text = fixture(Some(true), "auto", None, &covering, &locals_with_own());
        let mut doc = doc_of(&text);
        let applied =
            apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(applied.ipv6_local_closed);
        assert_eq!(routes(&doc, "included_routes"), covering);
        assert!(!routes(&doc, "excluded_routes")
            .iter()
            .any(|r| r == IPV6_ULA));

        // Already routed and already not excluded: nothing to do, nothing reported.
        let clean = fixture(Some(true), "auto", None, &covering, &[OWN_ROUTE]);
        let mut doc = doc_of(&clean);
        let applied =
            apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert!(!applied.ipv6_local_closed && !applied.changed);
        assert_eq!(doc.to_string(), clean);
    }

    #[test]
    fn a_selective_ipv6_profile_only_loses_the_exclusion_and_gets_no_default_route() {
        let own_prefix = "2001:db9::/32"; // pii-gate-allow: unallocated prefix in a fixture.
        let text = fixture(
            Some(true),
            "auto",
            None,
            &["10.1.0.0/16", own_prefix],
            &locals_with_own(),
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(&mut doc, &off_lan_overrides(), StepProtocol::Profile, KEY);
        assert_eq!(routes(&doc, "included_routes"), ["10.1.0.0/16", own_prefix]);
    }

    #[test]
    fn route_coverage_follows_prefix_containment() {
        let list =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| s.to_string()).collect() };
        let upper_half = list(&[IPV6_TUNNEL_INCLUDED[1]]);
        assert!(included_covers(&upper_half, IPV6_ULA));
        assert!(included_covers(&upper_half, IPV6_LINK_LOCAL));
        assert!(included_covers(&list(&[IPV6_ULA]), IPV6_ULA));
        assert!(!included_covers(&list(&[GLOBAL_UNICAST]), IPV6_ULA));
        assert!(!included_covers(&list(&["::/0"]), IPV6_ULA));
        assert!(!included_covers(&list(&["0.0.0.0/0"]), IPV6_ULA));
        assert!(!included_covers(&list(&["fd00::/8"]), IPV6_ULA));
        assert!(!included_covers(&list(&["not a route"]), IPV6_ULA));
    }

    // ── Review round 2, WR-02: a protection that cannot be written is never silently dropped ──

    fn failing_writer(_: &DocumentMut) -> Result<PathBuf, String> {
        Err("override copy could not be written".to_string())
    }

    #[test]
    fn a_failed_copy_write_fails_closed_when_the_ipv6_close_is_needed() {
        let _g = lock();
        let text = with_addresses(
            &fixture(
                Some(true),
                "auto",
                None,
                &["0.0.0.0/0", GLOBAL_UNICAST],
                &[OWN_ROUTE],
            ),
            Some(&["203.0.113.7:443"]),
        );
        let real = write_profile("t5-ipv6-close-write-fails", &text);
        let off = off_lan_overrides();
        let err = prepare_with_writer(
            &real.to_string_lossy(),
            &off,
            StepProtocol::Profile,
            &none(),
            false,
            failing_writer,
        )
        .expect_err("the real profile would leave the local ranges open");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            text,
            "the real profile must not change"
        );

        // The same profile with a working writer spawns a copy and keeps the real file.
        let ok = prepare_with_decision(
            &real.to_string_lossy(),
            &off,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        assert!(ok.copy.is_some());
    }

    #[test]
    fn a_failed_copy_write_still_falls_back_when_nothing_needs_the_copy() {
        let _g = lock();
        // The Kill Switch is on and the LAN is allowed in the file: only an egress-style edit could
        // want a copy here, and the IPv6 close is not needed, so the real profile is spawned.
        let text = fixture(
            Some(true),
            "auto",
            None,
            &["0.0.0.0/0", GLOBAL_UNICAST],
            &five_lan_and_locals(),
        );
        let real = write_profile("t5-no-close-needed", &text);
        let decision = EgressDecision {
            inject: Some(5),
            ..EgressDecision::default()
        };
        let prepared = prepare_with_writer(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Profile,
            &decision,
            false,
            failing_writer,
        )
        .expect("an egress edit alone keeps the old fallback");
        assert_eq!(prepared.spawn_path, real.to_string_lossy());
        assert!(prepared.copy.is_none());
    }

    // ── FAIL-08: an edit that cannot be skipped fails closed when the copy cannot be written ──

    #[test]
    fn the_http2_step_still_fails_closed_when_the_copy_cannot_be_written() {
        let _g = lock();
        let real = write_profile("t371-step-write-fails", &profile("http3"));
        let err = prepare_with_writer(
            &real.to_string_lossy(),
            &SessionOverrides::default(),
            StepProtocol::Http2,
            &none(),
            false,
            failing_writer,
        )
        .expect_err("FAIL-08: the D-07 step must not fall back");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);
    }

    #[test]
    fn a_forced_kill_switch_still_fails_closed_when_the_copy_cannot_be_written() {
        let _g = lock();
        let real = write_profile(
            "t371-ks-write-fails",
            &fixture(Some(false), "http3", None, &modern_included(), &[]),
        );
        let forced = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let err = prepare_with_writer(
            &real.to_string_lossy(),
            &forced,
            StepProtocol::Profile,
            &none(),
            false,
            failing_writer,
        )
        .expect_err("the forced Kill Switch is never skipped");
        assert_eq!(err, SESSION_OVERRIDE_FAILED);
    }

    #[test]
    fn closing_the_ula_adds_no_port_and_keeps_the_users_ports() {
        let text = fixture(
            Some(true),
            "auto",
            Some(&[8080]),
            &modern_included(),
            &locals_with_own(),
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert_eq!(ports_of(&doc), [8080]);
    }

    // ── Plan 36-22, link-local: the owner's ipv4-server rule (2026-10-26) ──────────────────────

    #[test]
    fn link_local_is_closed_only_when_every_server_address_is_ipv4() {
        let cases: Vec<(Option<Vec<&str>>, bool)> = vec![
            (Some(vec!["203.0.113.7:443"]), true),
            (Some(vec!["203.0.113.7:443", "198.51.100.2:8443"]), true),
            (Some(vec!["vpn.example.com:443"]), false),
            (Some(vec!["[2001:db8::1]:443"]), false),
            (Some(vec!["203.0.113.7:443", "vpn.example.com:443"]), false),
            (Some(vec!["203.0.113.7:443", "[2001:db8::1]:443"]), false),
            (Some(vec![]), false),
            (None, false),
        ];
        for (addresses, closed) in cases {
            let text = with_addresses(
                &fixture(
                    Some(true),
                    "auto",
                    None,
                    &modern_included(),
                    &locals_with_own(),
                ),
                addresses.as_deref(),
            );
            let mut doc = doc_of(&text);
            let applied = apply_session_overrides(
                &mut doc,
                &SessionOverrides::default(),
                StepProtocol::Profile,
                KEY,
            );
            let excluded = routes(&doc, "excluded_routes");
            let case = format!("{addresses:?}");
            assert!(applied.ipv6_local_closed, "{case}");
            assert_eq!(
                excluded.iter().any(|r| r == IPV6_LINK_LOCAL),
                !closed,
                "{case}: {excluded:?}"
            );
            assert!(!excluded.iter().any(|r| r == IPV6_ULA), "{case}");
            for kept in IPV6_LOCAL_KEPT {
                assert!(excluded.iter().any(|r| r == kept), "{kept}: {case}");
            }
        }
    }

    /// 40-25 (E-12): the verdict reads the address list as a set, not by position. Link-local
    /// stays open for a profile with an IPv6 address or a name in either order; it closes only for
    /// an all-IPv4 list. ULA closing and the kept locals are unchanged in every case.
    #[test]
    fn link_local_rule_is_order_independent_for_two_addresses() {
        let cases: [(&[&str], bool); 6] = [
            (&["203.0.113.10:443", "[2001:db8::10]:443"], false),
            (&["[2001:db8::10]:443", "203.0.113.10:443"], false),
            (&["[2001:db8::10]:443"], false),
            (&["vpn.example.com:443"], false),
            (&["203.0.113.10:443"], true),
            (&["vpn.example.com:443", "203.0.113.10:443"], false),
        ];
        for (addresses, closed) in cases {
            let text = with_addresses(
                &fixture(
                    Some(true),
                    "auto",
                    None,
                    &modern_included(),
                    &locals_with_own(),
                ),
                Some(addresses),
            );
            let mut doc = doc_of(&text);
            let applied = apply_session_overrides(
                &mut doc,
                &SessionOverrides::default(),
                StepProtocol::Profile,
                KEY,
            );
            let excluded = routes(&doc, "excluded_routes");
            let case = format!("{addresses:?}");
            assert!(applied.ipv6_local_closed, "{case}");
            assert_eq!(
                excluded.iter().any(|r| r == IPV6_LINK_LOCAL),
                !closed,
                "{case}: {excluded:?}"
            );
            assert!(!excluded.iter().any(|r| r == IPV6_ULA), "{case}");
            for kept in IPV6_LOCAL_KEPT {
                assert!(excluded.iter().any(|r| r == kept), "{kept}: {case}");
            }
        }
    }

    #[test]
    fn a_legacy_profile_with_an_ipv4_server_does_not_get_link_local_excluded() {
        let by_ip = with_addresses(
            &fixture(Some(true), "auto", None, &["0.0.0.0/0"], &[OWN_ROUTE]),
            Some(&["203.0.113.7:443"]),
        );
        let mut doc = doc_of(&by_ip);
        apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert_eq!(
            routes(&doc, "excluded_routes"),
            [OWN_ROUTE, "::1/128", "ff00::/8"]
        );

        let by_name = with_addresses(
            &fixture(Some(true), "auto", None, &["0.0.0.0/0"], &[OWN_ROUTE]),
            Some(&["vpn.example.com:443"]),
        );
        let mut doc = doc_of(&by_name);
        apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert_eq!(
            routes(&doc, "excluded_routes"),
            [OWN_ROUTE, "::1/128", "ff00::/8", IPV6_LINK_LOCAL]
        );
    }

    #[test]
    fn the_link_local_rule_changes_nothing_with_the_lan_allowed_or_kill_switch_off() {
        let v4 = Some(&["203.0.113.7:443"][..]);
        let lan_on = with_addresses(
            &fixture(
                Some(true),
                "auto",
                None,
                &modern_included(),
                &five_lan_and_locals(),
            ),
            v4,
        );
        let ks_off = with_addresses(
            &fixture(
                Some(false),
                "auto",
                None,
                &modern_included(),
                &locals_with_own(),
            ),
            v4,
        );
        for text in [lan_on, ks_off] {
            let mut doc = doc_of(&text);
            let applied = apply_session_overrides(
                &mut doc,
                &SessionOverrides::default(),
                StepProtocol::Profile,
                KEY,
            );
            assert!(!applied.changed);
            assert_eq!(doc.to_string(), text);
        }
    }

    #[test]
    fn closing_link_local_adds_no_port_and_never_touches_loopback_or_multicast() {
        let text = with_addresses(
            &fixture(
                Some(true),
                "auto",
                Some(&[8080]),
                &modern_included(),
                &locals_with_own(),
            ),
            Some(&["203.0.113.7:443"]),
        );
        let mut doc = doc_of(&text);
        apply_session_overrides(
            &mut doc,
            &SessionOverrides::default(),
            StepProtocol::Profile,
            KEY,
        );
        assert_eq!(ports_of(&doc), [8080]);
        assert_eq!(
            routes(&doc, "excluded_routes"),
            [OWN_ROUTE, "::1/128", "ff00::/8"]
        );
    }

    #[test]
    fn http2_is_applied_only_to_an_http3_profile() {
        let by_step = SessionOverrides::default();
        let by_key = SessionOverrides {
            http2_for: Some(KEY.to_string()),
            ..SessionOverrides::default()
        };
        let other = SessionOverrides {
            http2_for: Some("c:/other.toml".into()),
            ..SessionOverrides::default()
        };
        for protocol in ["auto", "http2"] {
            let text = fixture(Some(true), protocol, None, &modern_included(), &[]);
            let mut doc = doc_of(&text);
            let applied = apply_session_overrides(&mut doc, &by_step, StepProtocol::Http2, KEY);
            assert!(!applied.http2_applied && !applied.changed, "{protocol}");
            assert_eq!(doc.to_string(), text);
        }
        let text = fixture(Some(true), "http3", None, &modern_included(), &[]);
        let mut doc = doc_of(&text);
        assert!(
            apply_session_overrides(&mut doc, &by_key, StepProtocol::Profile, KEY).http2_applied
        );
        assert_eq!(doc["endpoint"]["upstream_protocol"].as_str(), Some("http2"));
        let mut doc = doc_of(&text);
        assert!(!apply_session_overrides(&mut doc, &other, StepProtocol::Profile, KEY).changed);
        assert_eq!(doc["endpoint"]["upstream_protocol"].as_str(), Some("http3"));
    }

    #[test]
    fn the_edited_copy_keeps_comments_unknown_keys_and_routing_files() {
        let _g = lock();
        let text =
            "# kept comment\ncustom_key = 1\nexclusions_file = \"C:/data/exclusions.json\"\n\
                    process_direct_file = \"C:/data/process_direct.json\"\n\
                    killswitch_enabled = false # why\n\n\
                    [endpoint]\nhostname = \"vpn.example.com\"\npassword = \"pw\"\n\
                    upstream_protocol = \"http3\" # fast\n\n\
                    [listener.tun]\nincluded_routes = [\"0.0.0.0/0\"]\nexcluded_routes = []\n";
        let real = write_profile("t2-comments", text);
        let all = SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(true),
            http2_for: Some(crate::lifecycle::canonical_path_key(
                &real.to_string_lossy(),
            )),
            carry_for_reconnect: false,
            session_key: None,
            carried_profile: None,
            hold_core: false,
            lost_names: Vec::new(),
        };
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &all,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let copy = copy_text(&prepared);
        for kept in [
            "# kept comment",
            "custom_key = 1",
            "exclusions_file = \"C:/data/exclusions.json\"",
            "process_direct_file = \"C:/data/process_direct.json\"",
            "killswitch_enabled = true # why",
            "upstream_protocol = \"http2\" # fast",
        ] {
            assert!(copy.contains(kept), "missing {kept:?} in the copy");
        }
        assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
    }

    /// The network is down and the profile names its server: the hold core gets the address the
    /// server had, in the copy alone, and everything it blocks stays as it was.
    #[test]
    fn a_hold_core_dials_a_server_that_cannot_be_looked_up_by_its_known_address() {
        let _g = lock();
        let text = "[endpoint]\nhostname = \"vpn.example.com\"\n\
                    addresses = [\"VPN.example.com:8443\", \"other.example.com:443\", \"203.0.113.9:443\", \"vpn.example.com\"]\n\
                    password = \"pw\"\n\n[listener.tun]\n\
                    included_routes = [\"0.0.0.0/0\"]\nexcluded_routes = []\n";
        let real = write_profile("hold-known-server", text);
        let copy_with = |hold_core: bool, lost: &[(&str, Option<&str>)]| {
            let overrides = SessionOverrides {
                hold_core,
                lost_names: lost
                    .iter()
                    .map(|(name, ip)| (name.to_string(), ip.map(|ip| ip.parse().unwrap())))
                    .collect(),
                ..Default::default()
            };
            let path = real.to_string_lossy();
            let prepared = prepare_with_decision(&path, &overrides, StepProtocol::Profile, &none());
            doc_of(&copy_text(&prepared.expect("prepared")))
        };
        let addresses =
            |doc: &DocumentMut| strings_of(endpoint_table(doc).unwrap().get("addresses"));
        let own = [
            "VPN.example.com:8443",
            "other.example.com:443",
            "203.0.113.9:443",
            "vpn.example.com",
        ];
        let held = copy_with(true, &[]);
        assert_eq!(addresses(&held), own);
        let vpn = |ip: &'static str| ("vpn.example.com", Some(ip));
        let known = copy_with(true, &[vpn("203.0.113.7")]);
        assert_eq!(
            addresses(&known),
            [
                "203.0.113.7:8443",
                "other.example.com:443",
                "203.0.113.9:443",
                "203.0.113.7"
            ]
        );
        let v6 = copy_with(true, &[vpn("2001:db8::7")]);
        assert_eq!(addresses(&v6)[0], "[2001:db8::7]:8443");
        // A name nobody knows the address of would end the core, whatever stands beside it.
        let other = ("other.example.com", None);
        assert_eq!(
            addresses(&copy_with(true, &[vpn("203.0.113.7"), other])),
            ["203.0.113.7:8443", "203.0.113.9:443", "203.0.113.7"]
        );
        assert_eq!(
            addresses(&copy_with(true, &[("vpn.example.com", None), other])),
            ["203.0.113.9:443"]
        );
        // Only the addresses differ, and only a hold core takes them.
        let mut same = known.clone();
        same["endpoint"]["addresses"] = held["endpoint"]["addresses"].clone();
        assert_eq!(same.to_string(), held.to_string());
        assert_eq!(
            addresses(&copy_with(false, &[vpn("203.0.113.7"), other])),
            own
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), text);

        // With nothing else to dial the list stays: the core can still ask for the name itself.
        let alone = write_profile(
            "hold-unknown-server",
            "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"vpn.example.com:443\"]\npassword = \"pw\"\n",
        );
        let mut doc = doc_of(&std::fs::read_to_string(&alone).unwrap());
        let unknown = |name: &str| (name.to_string(), None);
        assert!(!dial_without_names(&mut doc, &[unknown("vpn.example.com")]));
        assert_eq!(addresses(&doc), ["vpn.example.com:443"]);

        // A relay of the core is named with a mark in front, which stays.
        let mut doc = doc_of(
            "[endpoint]\naddresses = [\"203.0.113.9:443\", \"|vpn.example.com:443\", \"|other.example.com:443\"]\n",
        );
        let known = ("vpn.example.com".to_string(), "203.0.113.7".parse().ok());
        assert!(dial_without_names(
            &mut doc,
            &[known, unknown("other.example.com")]
        ));
        assert_eq!(addresses(&doc), ["203.0.113.9:443", "|203.0.113.7:443"]);
    }

    #[test]
    fn the_log_never_sees_the_password_the_name_or_a_path() {
        let _g = lock();
        let name = "Мой сервер";
        let text = format!(
            "# {name}\nkillswitch_enabled = false\n\n[endpoint]\nhostname = \"{name}\"\n\
             password = \"{PASSWORD}\"\nupstream_protocol = \"http3\"\n\n[listener.tun]\n\
             included_routes = [\"0.0.0.0/0\"]\nexcluded_routes = []\n"
        );
        let good = write_profile("t2-spy-good", &text);
        let broken = write_profile(
            "t2-spy-broken",
            &format!("password = \"{PASSWORD}\nname = \"{name}\" ["),
        );
        let all = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let inject = EgressDecision {
            inject: Some(7),
            ..EgressDecision::default()
        };

        let mut capture = crate::logging::AppLogCapture::install();
        let prepared =
            prepare_with_decision(&good.to_string_lossy(), &all, StepProtocol::Http2, &inject)
                .expect("prepared");
        let copy_path = prepared
            .copy
            .as_ref()
            .unwrap()
            .path()
            .to_string_lossy()
            .into_owned();
        let _ = prepare_with_decision(
            &broken.to_string_lossy(),
            &all,
            StepProtocol::Http2,
            &inject,
        );
        let missing = std::env::temp_dir().join("tt-so-missing.toml");
        let _ = prepare_with_decision(
            &missing.to_string_lossy(),
            &all,
            StepProtocol::Http2,
            &inject,
        );
        let lines = capture.lines();
        drop(capture);

        assert!(
            !lines.is_empty(),
            "the failure paths log something, so the spy is live"
        );
        for line in &lines {
            for secret in [
                PASSWORD,
                name,
                "connect_override-",
                "so-tests",
                "tt-so-missing",
                good.to_string_lossy().as_ref(),
                copy_path.as_str(),
            ] {
                assert!(!line.contains(secret), "{secret:?} reached the log: {line}");
            }
        }
    }

    // ── Session context and the clear/carry rules (plan 36-08) ──

    fn forced(key: Option<&str>, carry: bool) -> SessionOverrides {
        SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(true),
            http2_for: Some("c:/cfg/a.toml".to_string()),
            carry_for_reconnect: carry,
            session_key: key.map(str::to_string),
            carried_profile: None,
            hold_core: false,
            lost_names: Vec::new(),
        }
    }

    fn pv(killswitch: bool, lan_allowed: bool, protocol: ProfileProtocol) -> ProfileValues {
        ProfileValues {
            killswitch,
            lan_allowed,
            protocol,
        }
    }

    fn some_facts(killswitch: bool) -> SessionFacts {
        SessionFacts {
            profile: pv(killswitch, true, ProfileProtocol::Http2),
            killswitch,
            protocol: ProfileProtocol::Http2,
            lan_allowed: true,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: false,
        }
    }

    #[test]
    fn a_new_session_context_has_default_overrides_and_no_facts() {
        let ctx = SessionContext::default();
        assert_eq!(ctx.overrides, SessionOverrides::default());
        assert!(ctx.facts.is_none());
    }

    #[test]
    fn recording_a_spawn_stores_the_facts_and_a_second_record_replaces_them() {
        let mut ctx = SessionContext::default();
        record_spawn(&mut ctx, Some(some_facts(true)));
        assert_eq!(ctx.facts, Some(some_facts(true)));
        record_spawn(&mut ctx, Some(some_facts(false)));
        assert_eq!(ctx.facts, Some(some_facts(false)));
        record_spawn(&mut ctx, None);
        assert_eq!(
            ctx.facts, None,
            "an unreadable profile must not leave the old facts behind"
        );
    }

    #[test]
    fn a_plain_disconnect_drops_every_override() {
        let prev = forced(Some("c:/cfg/a.toml"), true);
        assert_eq!(
            overrides_after_disconnect(&prev, false, Some("c:/cfg/a.toml"), None),
            SessionOverrides::default()
        );
    }

    #[test]
    fn a_save_and_reconnect_keeps_the_overrides_and_remembers_the_session() {
        let prev = forced(None, false);
        let kept = overrides_after_disconnect(&prev, true, Some("c:/cfg/a.toml"), None);
        assert!(kept.carry_for_reconnect);
        assert_eq!(kept.session_key.as_deref(), Some("c:/cfg/a.toml"));
        assert!(kept.force_killswitch);
        assert_eq!(kept.lan_allowed, Some(true));
        assert_eq!(kept.http2_for, prev.http2_for);
    }

    #[test]
    fn a_save_and_reconnect_without_a_known_session_carries_nothing() {
        // Nothing to compare the next connect against, so nothing may leak into it.
        let prev = forced(None, false);
        assert_eq!(
            overrides_after_disconnect(&prev, true, None, None),
            SessionOverrides::default()
        );
    }

    #[test]
    fn a_connect_to_the_same_server_takes_the_carried_overrides_once() {
        let carried = forced(Some("c:/cfg/a.toml"), true);
        let taken = overrides_for_connect(&carried, "c:/cfg/a.toml", None);
        assert!(
            !taken.carry_for_reconnect,
            "a carry is spent by the connect that takes it"
        );
        assert!(taken.force_killswitch);
        assert_eq!(taken.lan_allowed, Some(true));
        assert_eq!(taken.http2_for, carried.http2_for);
    }

    #[test]
    fn a_switch_to_another_server_drops_everything() {
        let carried = forced(Some("c:/cfg/a.toml"), true);
        assert_eq!(
            overrides_for_connect(&carried, "c:/cfg/b.toml", None),
            SessionOverrides::default()
        );
    }

    #[test]
    fn an_http2_recovery_pins_http2_to_the_server_it_landed_on() {
        let pinned = overrides_after_recovery(
            &SessionOverrides::default(),
            StepProtocol::Http2,
            "c:/a.toml",
            0,
        );
        assert_eq!(pinned.http2_for.as_deref(), Some("c:/a.toml"));
    }

    #[test]
    fn landing_on_another_server_on_the_profile_protocol_clears_the_pin() {
        let prev = SessionOverrides {
            http2_for: Some("c:/a.toml".to_string()),
            ..SessionOverrides::default()
        };
        let moved = overrides_after_recovery(&prev, StepProtocol::Profile, "c:/b.toml", 3);
        assert_eq!(moved.http2_for, None);
    }

    #[test]
    fn a_profile_recovery_of_the_lost_server_keeps_its_pin() {
        // Index 0 is the same server: its pin still belongs to it.
        let prev = SessionOverrides {
            http2_for: Some("c:/a.toml".to_string()),
            ..SessionOverrides::default()
        };
        let same = overrides_after_recovery(&prev, StepProtocol::Profile, "c:/a.toml", 0);
        assert_eq!(same.http2_for.as_deref(), Some("c:/a.toml"));
    }

    #[test]
    fn a_recovery_never_touches_the_kill_switch_or_the_local_network_value() {
        let prev = SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(true),
            ..SessionOverrides::default()
        };
        for (protocol, index) in [(StepProtocol::Http2, 0), (StepProtocol::Profile, 2)] {
            let after = overrides_after_recovery(&prev, protocol, "c:/a.toml", index);
            assert!(after.force_killswitch, "{protocol:?} {index}");
            assert_eq!(after.lan_allowed, Some(true), "{protocol:?} {index}");
        }
    }

    #[test]
    fn the_http2_note_names_the_protocol_in_words_and_carries_no_code() {
        let ru = session_note_text(SessionNote::Http2Fallback, true);
        let en = session_note_text(SessionNote::Http2Fallback, false);
        assert!(ru.contains("HTTP/2") && ru.contains("HTTP/3"), "{ru}");
        assert!(
            ru.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "{ru}"
        );
        assert!(en.contains("HTTP/2") && en.contains("HTTP/3"), "{en}");
        assert!(en.is_ascii(), "{en}");
        for text in [ru, en] {
            assert!(!text.contains("http2"), "no raw protocol code: {text}");
            assert!(!text.contains('_'), "no code token: {text}");
            assert!(
                !text.contains("-failed") && !text.contains("session-"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_manual_connect_after_a_real_disconnect_starts_from_the_profile() {
        // Overrides that were not marked for carry belong to a session that is over, whatever
        // server the next connect names (D-09, D-11).
        let stale = forced(Some("c:/cfg/a.toml"), false);
        assert_eq!(
            overrides_for_connect(&stale, "c:/cfg/a.toml", None),
            SessionOverrides::default()
        );
    }

    // ── G-36-4: the saved profile's own values win over the lost server's carried ones ──

    #[test]
    fn session_facts_carry_the_profiles_own_values_read_with_the_cores_defaults() {
        let on = read_session_facts(&doc_of(&fixture(
            Some(true),
            "http3",
            None,
            &["0.0.0.0/0"],
            &[],
        )));
        assert_eq!(on.profile, pv(true, false, ProfileProtocol::Http3));

        // An absent killswitch_enabled is OFF, as in the core (Pitfall 5).
        let off = read_session_facts(&doc_of(&fixture(
            None,
            "auto",
            None,
            &["0.0.0.0/0"],
            &LAN_RANGES,
        )));
        assert_eq!(off.profile, pv(false, true, ProfileProtocol::Auto));
    }

    #[test]
    fn a_forced_spawn_records_the_real_files_values_not_the_copys() {
        let _g = lock();
        let real = write_profile(
            "g364-forced",
            &fixture(Some(false), "http3", None, &modern_included(), &[]),
        );
        let forced = SessionOverrides {
            force_killswitch: true,
            ..SessionOverrides::default()
        };
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &forced,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let facts = prepared.facts.expect("facts");
        assert!(
            prepared.copy.is_some(),
            "the forced Kill Switch needs a copy"
        );
        assert!(facts.killswitch, "the spawned copy runs Kill Switch");
        assert_eq!(
            facts.profile,
            pv(false, false, ProfileProtocol::Http3),
            "the profile values are the real file's"
        );
    }

    #[test]
    fn saving_the_landed_server_runs_its_own_lan_switch_and_leaves_the_file_alone() {
        let _g = lock();
        let text = fixture(Some(true), "http3", None, &["0.0.0.0/0"], &[]);
        let real = write_profile("g364-landed", &text);
        let key = crate::lifecycle::canonical_path_key(&real.to_string_lossy());
        // The walk left the lost server's values on the landed server's session.
        let carried = SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(true),
            carry_for_reconnect: true,
            session_key: Some(key.clone()),
            carried_profile: Some(pv(true, false, ProfileProtocol::Http3)),
            ..SessionOverrides::default()
        };
        let saved = pv(true, false, ProfileProtocol::Http3);
        let taken = overrides_for_connect(&carried, &key, Some(&saved));
        assert_eq!(taken.lan_allowed, None);
        assert!(taken.force_killswitch);

        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &taken,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let facts = prepared.facts.expect("facts");
        assert!(
            !facts.lan_allowed,
            "no LAN range may reach the spawned profile"
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
    }

    /// A save-and-reconnect carry of `KEY`: forced Kill Switch, the lost server's LAN value and an
    /// HTTP/2 pin, with `baseline` as the profile values the ended session was spawned from.
    fn carry_of(baseline: Option<ProfileValues>) -> SessionOverrides {
        SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(true),
            http2_for: Some(KEY.to_string()),
            carry_for_reconnect: true,
            session_key: Some(KEY.to_string()),
            carried_profile: baseline,
            hold_core: false,
            lost_names: Vec::new(),
        }
    }

    #[test]
    fn a_kill_switch_the_user_turned_off_and_saved_ends_the_forced_kill_switch() {
        let carried = SessionOverrides {
            lan_allowed: None,
            ..carry_of(Some(pv(true, false, ProfileProtocol::Http3)))
        };
        let saved = pv(false, false, ProfileProtocol::Http3);
        let taken = overrides_for_connect(&carried, KEY, Some(&saved));
        assert!(!taken.force_killswitch);
        assert_eq!(taken.lan_allowed, None);
    }

    #[test]
    fn an_untouched_save_of_a_forced_session_keeps_the_forced_values() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        let saved = pv(false, false, ProfileProtocol::Http3);
        let taken = overrides_for_connect(&carried, KEY, Some(&saved));
        assert!(taken.force_killswitch);
        assert_eq!(taken.lan_allowed, Some(true));
        assert_eq!(taken.http2_for.as_deref(), Some(KEY));
    }

    #[test]
    fn a_kill_switch_the_user_turned_on_drops_the_forced_kill_switch_and_the_lan_carry() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        let saved = pv(true, false, ProfileProtocol::Http3);
        let taken = overrides_for_connect(&carried, KEY, Some(&saved));
        assert!(!taken.force_killswitch, "the user's change wins");
        assert_eq!(
            taken.lan_allowed, None,
            "the profile runs Kill Switch itself"
        );
    }

    #[test]
    fn a_changed_lan_value_wins_over_the_carried_one() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        let saved = pv(false, true, ProfileProtocol::Http3);
        let taken = overrides_for_connect(&carried, KEY, Some(&saved));
        assert!(taken.force_killswitch, "the Kill Switch was not touched");
        assert_eq!(taken.lan_allowed, None);
    }

    #[test]
    fn a_changed_protocol_drops_the_http2_pin_and_an_unchanged_one_keeps_it() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        let kept = overrides_for_connect(
            &carried,
            KEY,
            Some(&pv(false, false, ProfileProtocol::Http3)),
        );
        assert_eq!(kept.http2_for.as_deref(), Some(KEY));
        for protocol in [ProfileProtocol::Http2, ProfileProtocol::Auto] {
            let taken = overrides_for_connect(&carried, KEY, Some(&pv(false, false, protocol)));
            assert_eq!(taken.http2_for, None, "{protocol:?}");
            assert!(taken.force_killswitch, "{protocol:?}");
        }
    }

    #[test]
    fn an_unreadable_saved_profile_keeps_the_carry_so_protection_comes_first() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        let taken = overrides_for_connect(&carried, KEY, None);
        assert_eq!(
            taken,
            SessionOverrides {
                carry_for_reconnect: false,
                carried_profile: None,
                ..carried
            }
        );
    }

    #[test]
    fn a_carry_without_a_baseline_keeps_the_forced_values_and_still_obeys_the_lan_rule() {
        let carried = carry_of(None);
        let taken = overrides_for_connect(
            &carried,
            KEY,
            Some(&pv(true, false, ProfileProtocol::Http3)),
        );
        assert!(taken.force_killswitch);
        assert_eq!(taken.http2_for.as_deref(), Some(KEY));
        assert_eq!(taken.lan_allowed, None);
    }

    #[test]
    fn another_server_or_no_carry_flag_starts_clean_whatever_was_saved() {
        let saved = pv(true, true, ProfileProtocol::Http2);
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        assert_eq!(
            overrides_for_connect(&carried, "c:/profiles/other.toml", Some(&saved)),
            SessionOverrides::default()
        );
        let spent = SessionOverrides {
            carry_for_reconnect: false,
            ..carried
        };
        assert_eq!(
            overrides_for_connect(&spent, KEY, Some(&saved)),
            SessionOverrides::default()
        );
    }

    #[test]
    fn a_taken_carry_is_spent_whatever_was_saved() {
        let carried = carry_of(Some(pv(false, false, ProfileProtocol::Http3)));
        for saved in [None, Some(pv(true, true, ProfileProtocol::Auto))] {
            let taken = overrides_for_connect(&carried, KEY, saved.as_ref());
            assert!(!taken.carry_for_reconnect);
            assert!(taken.carried_profile.is_none());
        }
    }

    // ── Core contact record (plan 36-09) ──

    #[test]
    fn a_start_line_opens_the_clock_of_its_pid_and_a_repeat_keeps_the_first_instant() {
        let t0 = Instant::now();
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        assert_eq!(contact.pid, Some(7));
        assert_eq!(contact.started_at, Some(t0));
        assert!(!contact.answered);
        observe_contact(
            &mut contact,
            7,
            ContactLine::Start,
            t0 + Duration::from_secs(3),
        );
        assert_eq!(
            contact.started_at,
            Some(t0),
            "the clock never restarts inside one core"
        );
    }

    #[test]
    fn a_new_core_replaces_the_record_and_starts_a_new_clock() {
        let t0 = Instant::now();
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        observe_contact(&mut contact, 7, ContactLine::Answered, t0);
        let t1 = t0 + Duration::from_secs(9);
        observe_contact(&mut contact, 8, ContactLine::Start, t1);
        assert_eq!(contact.pid, Some(8));
        assert_eq!(contact.started_at, Some(t1));
        assert!(
            !contact.answered,
            "an answer of the old core is not an answer of the new one"
        );
    }

    #[test]
    fn an_answer_counts_only_for_the_core_that_owns_the_record() {
        let t0 = Instant::now();
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 7, ContactLine::Answered, t0);
        assert!(
            !contact.answered,
            "no record yet: a stray answer opens nothing"
        );
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        observe_contact(&mut contact, 8, ContactLine::Answered, t0);
        assert!(!contact.answered, "pid 8 does not own the record of pid 7");
        observe_contact(&mut contact, 7, ContactLine::Answered, t0);
        assert!(contact.answered);
    }

    #[test]
    fn a_stale_record_never_starts_a_clock_for_another_core() {
        let t0 = Instant::now();
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 8, ContactLine::Start, t0);
        let later = t0 + Duration::from_secs(6);
        assert_eq!(contact_elapsed(&contact, 7, later), (None, false));
        assert_eq!(
            contact_elapsed(&contact, 8, later),
            (Some(Duration::from_secs(6)), false)
        );
        observe_contact(&mut contact, 8, ContactLine::Answered, later);
        assert_eq!(
            contact_elapsed(&contact, 8, later),
            (Some(Duration::from_secs(6)), true)
        );
        assert_eq!(
            contact_elapsed(&CoreContact::default(), 8, later),
            (None, false)
        );
    }

    #[test]
    fn the_first_endpoint_choice_of_the_owner_arms_the_stall_watch_once() {
        // CORE-H3-02: one watch per core. A choice with no record or of another core is noise, and
        // a second choice inside the core's own recovery arms nothing.
        let t0 = Instant::now();
        let chosen = ContactLine::EndpointChosen { ping_ms: None };
        let mut contact = CoreContact::default();
        assert!(!observe_contact(&mut contact, 7, chosen, t0));
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        assert!(!observe_contact(&mut contact, 8, chosen, t0));
        assert!(observe_contact(&mut contact, 7, chosen, t0));
        assert!(!observe_contact(&mut contact, 7, chosen, t0));
        // A new core starts clean, including the stall mark of the core it replaced.
        contact.stall_restart = true;
        observe_contact(&mut contact, 8, ContactLine::Start, t0);
        assert!(!contact.endpoint_chosen && !contact.stall_restart && !contact.answered);
        assert!(observe_contact(&mut contact, 8, chosen, t0));
    }

    #[test]
    fn the_ping_is_the_newest_one_of_the_core_that_owns_the_record() {
        let t0 = Instant::now();
        let chosen = |ping_ms| ContactLine::EndpointChosen { ping_ms };
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 7, chosen(Some(86)), t0);
        assert_eq!(contact.ping_ms, None, "a core without a record");
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        observe_contact(&mut contact, 7, chosen(Some(86)), t0);
        observe_contact(&mut contact, 6, chosen(Some(12)), t0);
        assert_eq!(contact.ping_ms, Some(86), "a line of the core before it");
        // The recovery of the same core pings again; a line without a number takes nothing away.
        observe_contact(&mut contact, 7, chosen(Some(94)), t0);
        observe_contact(&mut contact, 7, chosen(None), t0);
        assert_eq!(contact.ping_ms, Some(94));
        // The next core, and with it perhaps another server.
        observe_contact(&mut contact, 8, ContactLine::Start, t0);
        assert_eq!(contact.ping_ms, None);
    }

    #[test]
    fn only_the_core_stopped_for_the_stall_restart_hands_its_exit_to_the_restart() {
        let t0 = Instant::now();
        let mut contact = CoreContact::default();
        observe_contact(&mut contact, 7, ContactLine::Start, t0);
        assert!(!stopped_for_stall_restart(&contact, 7));
        contact.stall_restart = true;
        assert!(stopped_for_stall_restart(&contact, 7));
        assert!(!stopped_for_stall_restart(&contact, 8));
        assert!(!stopped_for_stall_restart(&CoreContact::default(), 7));
    }

    #[test]
    fn a_new_session_context_has_an_empty_contact_record() {
        let ctx = SessionContext::default();
        assert_eq!(ctx.contact.pid, None);
        assert_eq!(ctx.contact.started_at, None);
        assert!(!ctx.contact.answered);
    }

    // -- Candidate profile precheck (plan 36-09, E-07) --

    #[test]
    fn a_vanished_profile_is_skipped_as_missing() {
        let _g = lock();
        let dir = crate::ssh::user_data_dir().join("so-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let gone = dir.join("precheck-gone.toml");
        let _ = std::fs::remove_file(&gone);
        assert_eq!(
            precheck_profile(&gone.to_string_lossy()),
            Err(PROFILE_MISSING)
        );
    }

    #[test]
    fn a_profile_that_does_not_parse_is_skipped_as_invalid() {
        let _g = lock();
        let path = write_profile("precheck-invalid", "this = is = not toml [");
        assert_eq!(
            precheck_profile(&path.to_string_lossy()),
            Err(PROFILE_INVALID)
        );
    }

    #[test]
    fn a_valid_profile_passes_the_precheck() {
        let _g = lock();
        let path = write_profile("precheck-valid", &profile("http3"));
        assert_eq!(precheck_profile(&path.to_string_lossy()), Ok(()));
    }

    #[test]
    fn a_profile_with_no_resolvable_password_is_skipped_as_password_missing() {
        // E-06: the walk passes the candidate at once; no spawn, no prompt in the middle of a walk.
        let _g = lock();
        let path = write_profile("precheck-no-password", &without_password(&profile("http3")));
        let _stored = StoredPassword::new(&path);
        assert_eq!(
            precheck_profile(&path.to_string_lossy()),
            Err(PROFILE_PASSWORD_MISSING)
        );
    }

    #[test]
    fn a_stored_or_file_password_passes_the_precheck_and_other_codes_are_unchanged() {
        let _g = lock();
        let stored_only = write_profile("precheck-stored", &without_password(&profile("http3")));
        let stored = StoredPassword::new(&stored_only);
        stored.put("from-the-store");
        assert_eq!(precheck_profile(&stored_only.to_string_lossy()), Ok(()));

        let plain = write_profile("precheck-plain", &profile("http3"));
        drop(StoredPassword::new(&plain));
        assert_eq!(precheck_profile(&plain.to_string_lossy()), Ok(()));

        let invalid = write_profile("precheck-invalid-2", "this = is = not toml [");
        assert_eq!(
            precheck_profile(&invalid.to_string_lossy()),
            Err(PROFILE_INVALID)
        );
        let gone = invalid.with_file_name("precheck-gone-2.toml");
        let _ = std::fs::remove_file(&gone);
        assert_eq!(
            precheck_profile(&gone.to_string_lossy()),
            Err(PROFILE_MISSING)
        );
    }

    #[test]
    fn the_walk_records_a_missing_password_under_its_own_reason() {
        assert_eq!(
            walk_step_reason(Some(PROFILE_PASSWORD_MISSING), None, None),
            "profile-password-missing"
        );
        // The respawn door records the same code when a reconnect cannot get a password.
        assert_eq!(
            walk_step_reason(
                None,
                Some(ATTEMPT_SPAWN_FAILED),
                Some(PROFILE_PASSWORD_MISSING)
            ),
            "profile-password-missing"
        );
        assert_eq!(
            walk_step_reason(
                None,
                Some(ATTEMPT_TERMINAL_STATUS),
                Some(PROFILE_PASSWORD_MISSING)
            ),
            "profile-password-missing"
        );
    }

    #[test]
    fn the_walk_names_a_broken_profile_and_never_as_a_failed_protection() {
        // The spawn door refuses a profile it cannot read with these codes; the respawn records
        // them, and the step must name the profile whatever the attempt ended with.
        for code in [PROFILE_INVALID, PROFILE_MISSING, PROFILE_ENDPOINT_CHANGED] {
            for attempt in [
                Some(ATTEMPT_SPAWN_FAILED),
                Some(ATTEMPT_TERMINAL_STATUS),
                Some(ATTEMPT_CORE_EXITED),
                None,
            ] {
                assert_eq!(
                    walk_step_reason(None, attempt, Some(code)),
                    code,
                    "attempt failure {attempt:?}"
                );
            }
        }
    }

    #[test]
    fn the_skip_codes_are_stable_ascii_tokens() {
        for code in [
            PROFILE_MISSING,
            PROFILE_INVALID,
            PROFILE_PASSWORD_MISSING,
            PROFILE_ENDPOINT_CHANGED,
        ] {
            assert!(
                code.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{code}"
            );
        }
    }

    // -- Kill Switch kept for the whole walk (plan 36-11, D-10, D-11, E-14) --

    fn lost_facts(killswitch: bool, lan_allowed: bool) -> SessionFacts {
        SessionFacts {
            profile: pv(killswitch, lan_allowed, ProfileProtocol::Auto),
            killswitch,
            protocol: ProfileProtocol::Auto,
            lan_allowed,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: false,
        }
    }

    #[test]
    fn a_walk_that_starts_with_kill_switch_on_forces_it_with_the_lost_local_network_value() {
        let started =
            walk_start_overrides(&SessionOverrides::default(), Some(&lost_facts(true, false)));
        assert!(started.force_killswitch);
        assert_eq!(started.lan_allowed, Some(false));
        let open =
            walk_start_overrides(&SessionOverrides::default(), Some(&lost_facts(true, true)));
        assert_eq!(
            open.lan_allowed,
            Some(true),
            "the value of the lost connection is copied as it was"
        );
    }

    #[test]
    fn a_walk_that_starts_with_kill_switch_off_forces_nothing() {
        let started =
            walk_start_overrides(&SessionOverrides::default(), Some(&lost_facts(false, true)));
        assert!(!started.force_killswitch);
        assert_eq!(started.lan_allowed, None);
    }

    #[test]
    fn the_walk_start_keeps_the_rest_of_the_overrides_and_unknown_facts_change_nothing() {
        let prev = SessionOverrides {
            http2_for: Some("c:/a.toml".to_string()),
            carry_for_reconnect: true,
            session_key: Some("c:/a.toml".to_string()),
            ..SessionOverrides::default()
        };
        let on = walk_start_overrides(&prev, Some(&lost_facts(true, false)));
        assert_eq!(on.http2_for, prev.http2_for);
        assert_eq!(on.carry_for_reconnect, prev.carry_for_reconnect);
        assert_eq!(on.session_key, prev.session_key);
        assert_eq!(walk_start_overrides(&prev, None), prev);
    }

    #[test]
    fn the_facts_the_session_recorded_win_over_the_origin_profile() {
        let recorded = lost_facts(false, true);
        let text = profile("http3");
        assert_eq!(
            lost_session_facts(Some(recorded.clone()), Some(text.as_str())),
            Some(recorded)
        );
    }

    #[test]
    fn without_recorded_facts_the_origin_profile_text_is_read_with_the_core_defaults() {
        let text = profile("http3");
        let facts = lost_session_facts(None, Some(text.as_str())).expect("facts from the text");
        assert!(facts.killswitch, "the app profile has Kill Switch on");
        // The key absent reads OFF, as the core reads it (pitfall 5).
        let bare = lost_session_facts(None, Some("[endpoint]\nhostname = \"h\"\n")).expect("facts");
        assert!(!bare.killswitch);
        assert_eq!(lost_session_facts(None, Some("not = = toml [")), None);
        assert_eq!(lost_session_facts(None, None), None);
    }

    fn profile_with_kill_switch_off() -> String {
        profile("http2")
            .replace("killswitch_enabled = true", "killswitch_enabled = false")
            .replace(
                "killswitch_allow_ports = [67, 68]
",
                "",
            )
    }

    #[test]
    fn a_kill_switch_on_walk_spawns_a_candidate_that_has_it_off_with_it_on() {
        let _g = lock();
        let text = profile_with_kill_switch_off();
        let real = write_profile("walk-ks-off-forced", &text);
        let started =
            walk_start_overrides(&SessionOverrides::default(), Some(&lost_facts(true, false)));
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &started,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let facts = prepared.facts.clone().expect("facts of the spawn");
        assert!(facts.killswitch && facts.killswitch_forced);
        assert_eq!(
            note_for_spawn(&facts),
            Some(crate::notify::PlateNote::KillswitchKept)
        );
        let doc: DocumentMut = copy_text(&prepared).parse().unwrap();
        assert_eq!(doc["killswitch_enabled"].as_bool(), Some(true));
        let ports: Vec<i64> = doc["killswitch_allow_ports"]
            .as_array()
            .expect("ports")
            .iter()
            .filter_map(|v| v.as_integer())
            .collect();
        assert_eq!(ports, vec![67, 68], "DHCP only (E-14, E-18)");
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            text,
            "the profile file is unchanged"
        );
    }

    #[test]
    fn a_kill_switch_off_walk_leaves_a_candidate_that_has_it_off_alone() {
        let _g = lock();
        let text = profile_with_kill_switch_off();
        let real = write_profile("walk-ks-off-plain", &text);
        let started = walk_start_overrides(
            &SessionOverrides::default(),
            Some(&lost_facts(false, false)),
        );
        let prepared = prepare_with_decision(
            &real.to_string_lossy(),
            &started,
            StepProtocol::Profile,
            &none(),
        )
        .expect("prepared");
        let facts = prepared.facts.clone().expect("facts of the spawn");
        assert!(!facts.killswitch && !facts.killswitch_forced);
        assert_eq!(note_for_spawn(&facts), None);
    }

    #[test]
    fn a_kill_switch_on_walk_never_spawns_the_real_profile_when_the_copy_cannot_be_made() {
        let _g = lock();
        let started =
            walk_start_overrides(&SessionOverrides::default(), Some(&lost_facts(true, false)));
        let gone = crate::ssh::user_data_dir()
            .join("so-tests")
            .join("walk-ks-gone.toml");
        let _ = std::fs::remove_file(&gone);
        let result = prepare_with_decision(
            &gone.to_string_lossy(),
            &started,
            StepProtocol::Profile,
            &none(),
        );
        assert_eq!(
            result.err(),
            Some(SESSION_OVERRIDE_FAILED),
            "fail closed (FAIL-08)"
        );
    }

    #[test]
    fn a_spawn_that_forced_kill_switch_earns_the_note_and_any_other_spawn_does_not() {
        let mut forced = lost_facts(true, false);
        forced.killswitch_forced = true;
        assert_eq!(
            note_for_spawn(&forced),
            Some(crate::notify::PlateNote::KillswitchKept)
        );
        assert_eq!(note_for_spawn(&lost_facts(true, false)), None);
    }

    #[test]
    fn the_kill_switch_note_exists_in_both_languages_and_carries_no_code() {
        let ru = session_note_text(SessionNote::KillswitchKept, true);
        let en = session_note_text(SessionNote::KillswitchKept, false);
        assert_eq!(
            ru,
            "Kill Switch оставлен включённым на время этого подключения"
        );
        assert_eq!(en, "Kill Switch kept on for this connection");
        for text in [ru, en] {
            assert!(!text.contains('_'), "no code token: {text}");
            assert!(!text.contains("killswitch"), "no raw key: {text}");
        }
    }

    #[test]
    fn a_new_spawn_note_replaces_the_one_of_the_previous_candidate() {
        let mut ctx = SessionContext::default();
        let mut forced = lost_facts(true, false);
        forced.killswitch_forced = true;
        record_spawn_note(&mut ctx, Some(&forced), StepProtocol::Profile);
        assert_eq!(
            ctx.pending_notes,
            vec![crate::notify::PlateNote::KillswitchKept]
        );
        // The next candidate has Kill Switch on in its own profile: the stale note goes.
        record_spawn_note(
            &mut ctx,
            Some(&lost_facts(true, false)),
            StepProtocol::Profile,
        );
        assert!(ctx.pending_notes.is_empty());
        // Unknown facts cannot earn a note either.
        record_spawn_note(&mut ctx, Some(&forced), StepProtocol::Profile);
        record_spawn_note(&mut ctx, None, StepProtocol::Profile);
        assert!(ctx.pending_notes.is_empty());
    }

    #[test]
    fn a_spawn_note_never_touches_the_other_pending_notes() {
        let mut ctx = SessionContext::default();
        ctx.pending_notes
            .push(crate::notify::PlateNote::FailoverExhausted);
        record_spawn_note(
            &mut ctx,
            Some(&lost_facts(true, false)),
            StepProtocol::Profile,
        );
        assert_eq!(
            ctx.pending_notes,
            vec![crate::notify::PlateNote::FailoverExhausted]
        );
    }

    // -- The HTTP/2 note of the landing plate (plan 36-20, G-36-2, E-15) --

    /// A spawn copy running `protocol` over a real profile that says `profile_protocol`.
    fn pinned_facts(protocol: ProfileProtocol, profile_protocol: ProfileProtocol) -> SessionFacts {
        SessionFacts {
            profile: pv(false, true, profile_protocol),
            protocol,
            ..lost_facts(false, true)
        }
    }

    #[test]
    fn the_http2_step_over_an_http3_profile_leaves_the_http2_note() {
        let mut ctx = SessionContext::default();
        let facts = pinned_facts(ProfileProtocol::Http2, ProfileProtocol::Http3);
        record_spawn_note(&mut ctx, Some(&facts), StepProtocol::Http2);
        assert_eq!(
            ctx.pending_notes,
            vec![crate::notify::PlateNote::Http2Fallback]
        );
    }

    #[test]
    fn a_reconnect_on_the_http2_pin_does_not_repeat_the_note() {
        // The session is pinned to HTTP/2 (facts.protocol Http2 over an HTTP/3 profile), but the
        // spawn is an ordinary profile step: nothing new happened, so nothing is stated.
        let mut ctx = SessionContext::default();
        let facts = pinned_facts(ProfileProtocol::Http2, ProfileProtocol::Http3);
        record_spawn_note(&mut ctx, Some(&facts), StepProtocol::Profile);
        assert!(ctx.pending_notes.is_empty());
    }

    #[test]
    fn an_http2_step_over_a_profile_that_is_not_http3_states_nothing() {
        for profile in [
            ProfileProtocol::Http2,
            ProfileProtocol::Auto,
            ProfileProtocol::Other,
        ] {
            let mut ctx = SessionContext::default();
            let facts = pinned_facts(ProfileProtocol::Http2, profile);
            record_spawn_note(&mut ctx, Some(&facts), StepProtocol::Http2);
            assert!(ctx.pending_notes.is_empty(), "{profile:?}");
        }
    }

    #[test]
    fn a_failed_http2_step_followed_by_a_profile_candidate_drops_the_stale_note() {
        let mut ctx = SessionContext::default();
        let http2 = pinned_facts(ProfileProtocol::Http2, ProfileProtocol::Http3);
        record_spawn_note(&mut ctx, Some(&http2), StepProtocol::Http2);
        assert_eq!(
            ctx.pending_notes,
            vec![crate::notify::PlateNote::Http2Fallback]
        );
        // The next candidate runs on its own protocol.
        let own = pinned_facts(ProfileProtocol::Http3, ProfileProtocol::Http3);
        record_spawn_note(&mut ctx, Some(&own), StepProtocol::Profile);
        assert!(
            ctx.pending_notes.is_empty(),
            "the note describes the spawn that is live"
        );
    }

    #[test]
    fn a_forced_kill_switch_on_the_http2_step_states_both_facts() {
        let mut ctx = SessionContext::default();
        let mut facts = pinned_facts(ProfileProtocol::Http2, ProfileProtocol::Http3);
        facts.killswitch_forced = true;
        record_spawn_note(&mut ctx, Some(&facts), StepProtocol::Http2);
        assert_eq!(
            ctx.pending_notes,
            vec![
                crate::notify::PlateNote::KillswitchKept,
                crate::notify::PlateNote::Http2Fallback
            ]
        );
    }

    // -- Walk report (plan 36-12, Task 1) --

    fn step(id: &str, reason: &'static str) -> WalkReportStep {
        WalkReportStep {
            config_id: Some(id.to_string()),
            http2: false,
            reason,
        }
    }

    #[test]
    fn a_skipped_profile_names_its_precheck_code_whatever_else_was_recorded() {
        assert_eq!(
            walk_step_reason(Some("profile-missing"), None, None),
            "profile-missing"
        );
        assert_eq!(
            walk_step_reason(Some("profile-invalid"), None, None),
            "profile-invalid"
        );
        assert_eq!(
            walk_step_reason(
                Some("profile-missing"),
                Some(ATTEMPT_TERMINAL_STATUS),
                Some(crate::lifecycle::CORE_AUTH_FAILED_REASON)
            ),
            "profile-missing"
        );
    }

    #[test]
    fn a_terminal_status_takes_its_reason_from_the_recorded_core_cause() {
        let reason =
            |recorded: &str| walk_step_reason(None, Some(ATTEMPT_TERMINAL_STATUS), Some(recorded));
        assert_eq!(
            reason(crate::lifecycle::CORE_AUTH_FAILED_REASON),
            "auth-failed"
        );
        assert_eq!(
            reason(crate::lifecycle::AUTHORIZATION_FAILED_PHRASE),
            "auth-failed",
            "the phrase the reader of the core's log really writes"
        );
        assert_eq!(
            reason(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON),
            "certificate-failed"
        );
        assert_eq!(
            reason(crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON),
            "certificate-failed"
        );
        assert_eq!(
            reason(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON),
            "adapter-failed"
        );
        assert_eq!(reason(SESSION_OVERRIDE_FAILED), "protection-failed");
        for unreachable in [
            crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON,
            crate::lifecycle::CORE_SERVER_UNREACHABLE_HTTP2_REASON,
            crate::lifecycle::CORE_SERVER_SILENT_HTTP2_REASON,
        ] {
            assert_eq!(reason(unreachable), "server-unreachable");
        }
        assert_eq!(reason("some text of the core nobody mapped"), "other");
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_TERMINAL_STATUS), None),
            "other",
            "a terminal status with no recorded cause is not guessed"
        );
    }

    #[test]
    fn an_unreachable_server_is_named_with_the_only_protocol_that_was_tried() {
        use crate::lifecycle::{
            CORE_AUTH_FAILED_REASON, CORE_SERVER_SILENT_HTTP2_REASON,
            CORE_SERVER_UNREACHABLE_HTTP2_REASON, CORE_SERVER_UNREACHABLE_REASON,
        };
        let facts = |profile: &str| {
            let text = format!("[endpoint]\nupstream_protocol = \"{profile}\"\n");
            read_session_facts(&text.parse().unwrap())
        };
        let asked = |reason, facts: Option<&SessionFacts>, is_silent, is_relay| {
            name_the_protocol(reason, facts, is_silent, || is_relay)
        };
        let named =
            |facts: &SessionFacts| asked(CORE_SERVER_UNREACHABLE_REASON, Some(facts), false, false);
        assert_eq!(named(&facts("http2")), CORE_SERVER_UNREACHABLE_HTTP2_REASON);
        assert_eq!(named(&facts("http3")), CORE_SERVER_UNREACHABLE_REASON);
        assert_eq!(named(&facts("auto")), CORE_SERVER_UNREACHABLE_REASON);

        // The session has already left HTTP/3 for HTTP/2: there is no other protocol to propose.
        let stepped = SessionFacts {
            protocol: ProfileProtocol::Http2,
            ..facts("http3")
        };
        assert_eq!(named(&stepped), CORE_SERVER_UNREACHABLE_REASON);

        let unreachable = CORE_SERVER_UNREACHABLE_REASON;
        assert_eq!(asked(unreachable, None, true, false), unreachable);
        assert_eq!(
            asked(CORE_AUTH_FAILED_REASON, Some(&facts("http2")), true, false),
            CORE_AUTH_FAILED_REASON
        );

        // The server takes the connection and says nothing.
        assert_eq!(
            asked(unreachable, Some(&facts("http2")), true, false),
            CORE_SERVER_SILENT_HTTP2_REASON
        );
        assert_eq!(
            asked(unreachable, Some(&facts("http3")), true, false),
            unreachable
        );

        // HTTP/3 does not go through a relay, so it is no way out there.
        for is_silent in [false, true] {
            assert_eq!(
                asked(unreachable, Some(&facts("http2")), is_silent, true),
                unreachable
            );
        }
    }

    #[test]
    fn a_failed_protection_edit_is_named_whatever_code_the_attempt_ended_with() {
        // WR-03: the bail stores no child, so `respawn_and_wait` records `spawn-failed`.
        for attempt in [
            Some(ATTEMPT_SPAWN_FAILED),
            Some(ATTEMPT_TERMINAL_STATUS),
            Some(ATTEMPT_CORE_EXITED),
            None,
        ] {
            assert_eq!(
                walk_step_reason(None, attempt, Some(SESSION_OVERRIDE_FAILED)),
                "protection-failed",
                "attempt failure {attempt:?}"
            );
        }
    }

    #[test]
    fn an_old_recorded_cause_never_colours_an_attempt_that_did_not_end_on_a_terminal_status() {
        // The slot also holds the cause of an earlier candidate; this one simply got no answer.
        let stale = Some(crate::lifecycle::CORE_AUTH_FAILED_REASON);
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_NO_ANSWER), stale),
            "no-answer"
        );
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_NO_TRAFFIC), stale),
            "no-traffic"
        );
        assert_eq!(walk_step_reason(None, None, stale), "other");
    }

    #[test]
    fn a_core_that_ended_over_the_certificate_does_not_make_the_server_unreachable() {
        let exited = |recorded| walk_step_reason(None, Some(ATTEMPT_CORE_EXITED), recorded);
        assert_eq!(
            exited(Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON)),
            "certificate-failed"
        );
        assert_eq!(exited(None), "server-unreachable");
        assert_eq!(
            exited(Some(crate::lifecycle::ADAPTER_CREATION_FAILED_REASON)),
            "server-unreachable"
        );
    }

    #[test]
    fn an_attempt_failure_without_a_cause_maps_to_a_stable_code() {
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_NO_ANSWER), None),
            "no-answer"
        );
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_CORE_EXITED), None),
            "server-unreachable"
        );
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_NO_TRAFFIC), None),
            "no-traffic"
        );
        assert_eq!(
            walk_step_reason(None, Some(ATTEMPT_SPAWN_FAILED), None),
            "other"
        );
        assert_eq!(walk_step_reason(None, None, None), "other");
    }

    #[test]
    fn the_report_payload_carries_ids_and_codes_and_no_path() {
        let report = WalkReport {
            origin_path: "C:/Users/someone/data/configs/secret-server.toml".into(),
            origin_id: Some("id-origin".into()),
            started_with_killswitch: true,
            lan_allowed: Some(false),
            steps: vec![
                step("id-a", "no-answer"),
                WalkReportStep {
                    config_id: None,
                    http2: true,
                    reason: "auth-failed",
                },
            ],
            exhausted: true,
        };
        let json = serde_json::to_value(WalkReportPayload::from(&report)).unwrap();
        let text = json.to_string();
        assert_eq!(json["exhausted"], true);
        assert_eq!(json["origin_id"], "id-origin");
        assert_eq!(json["steps"][0]["config_id"], "id-a");
        assert_eq!(json["steps"][0]["http2"], false);
        assert_eq!(json["steps"][0]["reason"], "no-answer");
        assert!(json["steps"][1]["config_id"].is_null());
        assert_eq!(json["steps"][1]["http2"], true);
        assert_eq!(json["steps"][1]["reason"], "auth-failed");
        let mut keys = vec![];
        collect_keys(&json, &mut keys);
        assert!(
            keys.iter().all(|k| !k.contains("path")),
            "no key may name a path: {keys:?}"
        );
        assert!(
            !text.contains("secret-server") && !text.contains("someone"),
            "{text}"
        );
        assert!(
            !text.contains("killswitch") && !text.contains("lan"),
            "{text}"
        );
    }

    fn collect_keys(value: &serde_json::Value, keys: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, inner) in map {
                    keys.push(key.clone());
                    collect_keys(inner, keys);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|i| collect_keys(i, keys)),
            _ => {}
        }
    }

    #[test]
    fn a_walk_report_starts_from_the_walk_start_overrides() {
        let mut ctx = SessionContext::default();
        ctx.overrides.force_killswitch = true;
        ctx.overrides.lan_allowed = Some(true);
        begin_walk_report(&mut ctx, "c:/cfg/a.toml", Some("id-a".into()));
        let report = ctx
            .walk_report
            .as_ref()
            .expect("the walk start opens a report");
        assert_eq!(report.origin_path, "c:/cfg/a.toml");
        assert_eq!(report.origin_id.as_deref(), Some("id-a"));
        assert!(report.started_with_killswitch);
        assert_eq!(report.lan_allowed, Some(true));
        assert!(report.steps.is_empty() && !report.exhausted);

        let mut plain = SessionContext::default();
        begin_walk_report(&mut plain, "c:/cfg/a.toml", None);
        let report = plain.walk_report.as_ref().unwrap();
        assert!(!report.started_with_killswitch && report.lan_allowed.is_none());
    }

    #[test]
    fn report_steps_appear_in_the_order_they_were_tried() {
        let mut ctx = SessionContext::default();
        begin_walk_report(&mut ctx, "c:/cfg/a.toml", None);
        push_walk_step(&mut ctx, step("id-b", "no-answer"));
        push_walk_step(&mut ctx, step("id-c", "auth-failed"));
        push_walk_step(&mut ctx, step("id-a", "no-traffic"));
        let ids: Vec<_> = ctx
            .walk_report
            .as_ref()
            .unwrap()
            .steps
            .iter()
            .map(|s| s.config_id.clone().unwrap())
            .collect();
        assert_eq!(ids, ["id-b", "id-c", "id-a"]);
    }

    #[test]
    fn a_walk_that_tried_nobody_still_reports_each_skip_with_its_reason() {
        let mut ctx = SessionContext::default();
        begin_walk_report(&mut ctx, "c:/cfg/a.toml", None);
        push_walk_step(
            &mut ctx,
            step(
                "id-b",
                walk_step_reason(Some("profile-missing"), None, None),
            ),
        );
        push_walk_step(
            &mut ctx,
            step(
                "id-c",
                walk_step_reason(Some("profile-invalid"), None, None),
            ),
        );
        assert_eq!(finish_walk_report(&mut ctx, true), Some((2, true)));
        let reasons: Vec<_> = ctx
            .walk_report
            .as_ref()
            .unwrap()
            .steps
            .iter()
            .map(|s| s.reason)
            .collect();
        assert_eq!(reasons, ["profile-missing", "profile-invalid"]);
    }

    // -- Retry (plan 36-12, Task 2) --

    #[test]
    fn a_retry_starts_with_the_kill_switch_the_lost_session_had() {
        let report = |killswitch: bool, lan: Option<bool>| WalkReport {
            started_with_killswitch: killswitch,
            lan_allowed: lan,
            ..WalkReport::default()
        };
        for lan in [true, false] {
            assert_eq!(
                retry_overrides(&report(true, Some(lan))),
                SessionOverrides {
                    force_killswitch: true,
                    lan_allowed: Some(lan),
                    ..SessionOverrides::default()
                }
            );
        }
        assert_eq!(
            retry_overrides(&report(false, None)),
            SessionOverrides::default()
        );
        assert_eq!(
            retry_overrides(&report(false, Some(true))),
            SessionOverrides::default(),
            "without a forced Kill Switch nothing is forced"
        );
    }

    #[test]
    fn finishing_marks_exhaustion_only_as_told_and_a_cleared_report_stays_cleared() {
        let mut ctx = SessionContext::default();
        begin_walk_report(&mut ctx, "c:/cfg/a.toml", None);
        push_walk_step(&mut ctx, step("id-b", "no-answer"));
        assert_eq!(finish_walk_report(&mut ctx, false), Some((1, false)));
        assert!(!ctx.walk_report.as_ref().unwrap().exhausted);

        // A user connect cleared the report: late steps and the late finish change nothing.
        ctx.walk_report = None;
        push_walk_step(&mut ctx, step("id-c", "no-answer"));
        assert_eq!(finish_walk_report(&mut ctx, true), None);
        assert!(ctx.walk_report.is_none());
    }

    // -- Protection gap between cores (plan 36-17, Task 1) --

    #[test]
    fn the_gap_is_the_time_between_the_old_core_exit_and_the_listener_line() {
        let t0 = Instant::now();
        assert_eq!(
            gap_ms(Some(t0), t0 + Duration::from_millis(1234)),
            Some(1234)
        );
    }

    #[test]
    fn a_first_connect_has_no_gap() {
        assert_eq!(gap_ms(None, Instant::now()), None);
    }

    #[test]
    fn the_gap_is_reported_once_and_the_stamp_is_cleared() {
        let t0 = Instant::now();
        let mut ctx = SessionContext {
            last_core_exit_at: Some(t0),
            ..SessionContext::default()
        };
        assert_eq!(
            take_gap(&mut ctx, t0 + Duration::from_millis(800)),
            Some(800)
        );
        assert!(ctx.last_core_exit_at.is_none());
        assert_eq!(take_gap(&mut ctx, t0 + Duration::from_millis(900)), None);
    }

    // -- DNS warning (plan 36-14, Task 1) --

    const KILLSWITCH_NO_DNS: &str = "killswitch_enabled = true\n[endpoint]\nhostname = \"h\"\n";

    #[test]
    fn kill_switch_on_without_dns_earns_the_router_filter_warning() {
        assert_eq!(
            dns_warning_kind(KILLSWITCH_NO_DNS),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
    }

    #[test]
    fn switching_the_system_dns_change_off_earns_the_no_dns_warning() {
        let text = format!("{KILLSWITCH_NO_DNS}[listener.tun]\nchange_system_dns = false\n");
        assert_eq!(dns_warning_kind(&text), Some(DnsWarningKind::NoDns));
    }

    #[test]
    fn an_empty_or_blank_dns_list_counts_as_none_and_a_real_one_earns_nothing() {
        for list in ["[]", "[\"  \"]", "[\"\", \" \"]"] {
            let text = format!("{KILLSWITCH_NO_DNS}dns_upstreams = {list}\n");
            assert_eq!(
                dns_warning_kind(&text),
                Some(DnsWarningKind::RouterFilterBypassed),
                "dns_upstreams = {list} is no DNS"
            );
        }
        let real = format!("{KILLSWITCH_NO_DNS}dns_upstreams = [\"tls://1.1.1.1\"]\n");
        assert_eq!(dns_warning_kind(&real), None);
        let mixed = format!("{KILLSWITCH_NO_DNS}dns_upstreams = [\" \", \"8.8.8.8\"]\n");
        assert_eq!(
            dns_warning_kind(&mixed),
            None,
            "one usable server is enough"
        );
    }

    #[test]
    fn a_root_level_dns_list_counts_like_the_endpoint_one() {
        // WR-02: the core falls back to the legacy root-level list when `[endpoint]` has no key.
        let root = "killswitch_enabled = true\ndns_upstreams = [\"1.1.1.1\"]\n[endpoint]\nhostname = \"h\"\n";
        assert_eq!(dns_warning_kind(root), None, "a root-level list is DNS");
        // The `[endpoint]` key wins when it exists, even empty.
        let overridden = "killswitch_enabled = true\ndns_upstreams = [\"1.1.1.1\"]\n[endpoint]\nhostname = \"h\"\ndns_upstreams = []\n";
        assert_eq!(
            dns_warning_kind(overridden),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
        // A blank root-level list is still no DNS.
        let blank =
            "killswitch_enabled = true\ndns_upstreams = [\" \"]\n[endpoint]\nhostname = \"h\"\n";
        assert_eq!(
            dns_warning_kind(blank),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
        // The shape the session facts carry.
        let doc: DocumentMut = root.parse().unwrap();
        assert!(read_session_facts(&doc).has_dns_upstreams);
    }

    #[test]
    fn a_profile_without_kill_switch_earns_no_warning() {
        // The core reads an absent key as OFF (Pitfall 5), whatever the GUI default says.
        assert_eq!(dns_warning_kind("[endpoint]\nhostname = \"h\"\n"), None);
        assert_eq!(
            dns_warning_kind("killswitch_enabled = false\n[endpoint]\nhostname = \"h\"\n"),
            None
        );
    }

    #[test]
    fn a_profile_without_an_endpoint_table_counts_as_no_dns() {
        assert_eq!(
            dns_warning_kind("killswitch_enabled = true\n"),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
    }

    #[test]
    fn a_profile_that_does_not_parse_earns_no_warning() {
        assert_eq!(dns_warning_kind("killswitch_enabled = [[[ not toml"), None);
    }

    #[test]
    fn the_dns_warning_codes_are_the_wire_words_the_window_matches() {
        assert_eq!(
            DnsWarningKind::RouterFilterBypassed.code(),
            "router-filter-bypassed"
        );
        assert_eq!(DnsWarningKind::NoDns.code(), "no-dns");
    }

    #[test]
    fn a_live_session_earns_the_warning_from_its_recorded_facts() {
        let facts = |killswitch: bool, dns: bool, change: bool| SessionFacts {
            profile: pv(killswitch, false, ProfileProtocol::Auto),
            killswitch,
            protocol: ProfileProtocol::Auto,
            lan_allowed: false,
            ipv6_routed: false,
            has_dns_upstreams: dns,
            change_system_dns: change,
            killswitch_forced: false,
        };
        assert_eq!(
            dns_kind_from_facts(&facts(true, false, true)),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
        assert_eq!(
            dns_kind_from_facts(&facts(true, false, false)),
            Some(DnsWarningKind::NoDns)
        );
        assert_eq!(dns_kind_from_facts(&facts(true, true, true)), None);
        assert_eq!(dns_kind_from_facts(&facts(false, false, true)), None);
        assert_eq!(dns_kind_from_facts(&facts(false, false, false)), None);
    }

    #[test]
    fn dns_kind_does_not_depend_on_lan_access() {
        // One warning text is true for all four Kill Switch x LAN access combinations (EC-53), so the
        // kind must not split on `lan_allowed`.
        let facts = |killswitch: bool, lan_allowed: bool| SessionFacts {
            profile: pv(killswitch, lan_allowed, ProfileProtocol::Auto),
            killswitch,
            protocol: ProfileProtocol::Auto,
            lan_allowed,
            ipv6_routed: false,
            has_dns_upstreams: false,
            change_system_dns: true,
            killswitch_forced: false,
        };
        for killswitch in [true, false] {
            assert_eq!(
                dns_kind_from_facts(&facts(killswitch, true)),
                dns_kind_from_facts(&facts(killswitch, false)),
                "killswitch={killswitch}"
            );
        }
        assert_eq!(
            dns_kind_from_facts(&facts(true, true)),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
    }

    #[test]
    fn dismissing_for_one_server_hides_only_that_servers_warning() {
        let dismissed = vec!["a".to_string()];
        let kind = Some(DnsWarningKind::RouterFilterBypassed);
        assert_eq!(dns_warning_for_id(&dismissed, "a", kind), None);
        assert_eq!(dns_warning_for_id(&dismissed, "b", kind), kind);
        assert_eq!(dns_warning_for_id(&[], "a", kind), kind);
        assert_eq!(dns_warning_for_id(&dismissed, "b", None), None);
    }

    /// A folder with a manifest listing `entries` (id, profile text), each profile written next to
    /// it. It lives under the data root because the profile store only reads inside it. Returns the
    /// folder and the profile paths.
    fn dns_data_dir(tag: &str, entries: &[(&str, &str)]) -> (PathBuf, Vec<PathBuf>) {
        let dir = crate::ssh::user_data_dir()
            .join("so-tests")
            .join(format!("dns-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut manifest = crate::commands::manifest::Manifest::default();
        let mut paths = Vec::new();
        for (index, (id, text)) in entries.iter().enumerate() {
            let path = dir.join(format!("{id}.toml"));
            std::fs::write(&path, text).unwrap();
            manifest
                .configs
                .push(crate::commands::manifest::ConfigEntry {
                    id: id.to_string(),
                    name: id.to_string(),
                    path: path.to_string_lossy().to_string(),
                    order: index as u32,
                    last_used: false,
                    copy: false,
                });
            paths.push(path);
        }
        crate::commands::manifest::write_manifest_atomic(&dir, &manifest).unwrap();
        (dir, paths)
    }

    #[test]
    fn the_warning_of_a_server_is_read_by_id_and_leaves_the_profile_bytes_alone() {
        let (dir, paths) = dns_data_dir(
            "read",
            &[
                ("a", KILLSWITCH_NO_DNS),
                ("b", "[endpoint]\nhostname = \"h\"\n"),
            ],
        );
        let before = std::fs::read(&paths[0]).unwrap();

        assert_eq!(
            dns_warning_in(&dir, &[], "a"),
            Some(DnsWarningKind::RouterFilterBypassed)
        );
        assert_eq!(dns_warning_in(&dir, &[], "b"), None);
        assert_eq!(
            dns_warning_in(&dir, &["a".to_string()], "a"),
            None,
            "dismissed for this id"
        );
        assert_eq!(
            dns_warning_in(&dir, &["a".to_string()], "b"),
            None,
            "b has no warning of its own, and a's dismissal is not b's"
        );
        assert_eq!(
            std::fs::read(&paths[0]).unwrap(),
            before,
            "the profile is never written"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_id_or_a_missing_profile_has_no_warning() {
        let (dir, paths) = dns_data_dir("unknown", &[("a", KILLSWITCH_NO_DNS)]);
        assert_eq!(dns_warning_in(&dir, &[], "nope"), None);
        assert_eq!(manifest_path_of_id(&dir, "nope"), None);
        assert!(manifest_path_of_id(&dir, "a").is_some());
        std::fs::remove_file(&paths[0]).unwrap();
        assert_eq!(
            dns_warning_in(&dir, &[], "a"),
            None,
            "an unreadable profile earns no warning"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_ids_the_manifest_lists_can_be_dismissed() {
        let (dir, _paths) = dns_data_dir("dismiss", &[("a", KILLSWITCH_NO_DNS)]);
        let stored = std::cell::RefCell::new(Vec::<String>::new());
        let store = |id: &str| {
            stored.borrow_mut().push(id.to_string());
            Ok(())
        };

        assert!(dismiss_with(&dir, "a", store).is_ok());
        assert_eq!(*stored.borrow(), ["a"]);

        let refused = dismiss_with(&dir, "..\\evil", |_| {
            panic!("an unknown id must never be stored")
        });
        assert_eq!(refused, Err("DNS_WARNING_UNKNOWN_SERVER".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_dns_commands_are_registered_with_the_window() {
        let lib = include_str!("./lib.rs");
        assert!(lib.contains("session_override::get_dns_warning"));
        assert!(lib.contains("session_override::dismiss_dns_warning"));
    }

    // -- Fast HTTP/3 check (plan 36-20, G-36-2) --

    #[test]
    fn a_traffic_confirmation_is_recorded_and_every_spawn_record_clears_it() {
        let mut ctx = SessionContext::default();
        assert!(
            ctx.traffic_confirmed_at.is_none(),
            "nothing is confirmed before the gate says so"
        );
        let t0 = Instant::now();
        confirm_traffic(&mut ctx, t0);
        assert_eq!(ctx.traffic_confirmed_at, Some(t0));
        // A newer core starts from nothing: the old core's confirmation proves nothing about it.
        record_spawn(&mut ctx, Some(some_facts(false)));
        assert!(ctx.traffic_confirmed_at.is_none());
        confirm_traffic(&mut ctx, t0);
        record_spawn(&mut ctx, None);
        assert!(ctx.traffic_confirmed_at.is_none());
    }

    // -- Core recovery stamp (plan 36-20, G-36-2) --

    #[test]
    fn the_first_recovery_line_stamps_and_a_repeat_keeps_the_first_instant() {
        let mut ctx = SessionContext::default();
        assert!(ctx.core_recovering_since.is_none());
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        assert!(
            note_core_recovering(&mut ctx, t0),
            "the first line opens the episode"
        );
        assert!(
            !note_core_recovering(&mut ctx, t1),
            "a repeat is not a new episode"
        );
        assert_eq!(
            ctx.core_recovering_since,
            Some(t0),
            "the grace is measured from the first line, a repeat cannot postpone it"
        );
    }

    #[test]
    fn the_core_connected_line_and_every_spawn_record_clear_the_recovery_stamp() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        note_core_recovering(&mut ctx, t0);
        note_core_connected(&mut ctx);
        assert!(ctx.core_recovering_since.is_none());
        assert!(
            note_core_recovering(&mut ctx, t0),
            "after the core recovered, the next loss is a new episode"
        );
        record_spawn(&mut ctx, Some(some_facts(false)));
        assert!(
            ctx.core_recovering_since.is_none(),
            "a newer core starts clean"
        );
        note_core_recovering(&mut ctx, t0);
        record_spawn(&mut ctx, None);
        assert!(ctx.core_recovering_since.is_none());
    }

    // -- CORE-H3-01: the protocol the core runs after a recovery without a new ping --

    fn ctx_spawned_with(protocol: ProfileProtocol) -> SessionContext {
        let mut ctx = SessionContext::default();
        let mut facts = some_facts(false);
        facts.profile = pv(false, true, protocol);
        facts.protocol = protocol;
        record_spawn(&mut ctx, Some(facts));
        ctx
    }

    #[test]
    fn a_recovery_without_a_new_ping_marks_an_http3_core_as_running_http2() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        assert!(!note_core_protocol_event(
            &mut ctx,
            CoreProtocolEvent::RecoveryStarted
        ));
        assert!(
            !ctx.core_runs_http2_after_recovery,
            "nothing is decided before CONNECTED"
        );
        assert!(
            note_core_protocol_event(&mut ctx, CoreProtocolEvent::Connected),
            "the event that turns the mark on says so"
        );
        assert!(ctx.core_runs_http2_after_recovery);
        assert!(!ctx.core_in_recovery, "CONNECTED ends the episode");
    }

    #[test]
    fn a_recovery_that_pings_again_keeps_the_assumed_http3() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        assert!(!note_core_protocol_event(
            &mut ctx,
            CoreProtocolEvent::Connected
        ));
        assert!(!ctx.core_runs_http2_after_recovery);
        assert!(!ctx.core_in_recovery);
    }

    #[test]
    fn the_first_connect_of_a_core_never_sets_the_mark() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        assert!(!note_core_protocol_event(
            &mut ctx,
            CoreProtocolEvent::Connected
        ));
        assert!(!ctx.core_runs_http2_after_recovery);
        // a repeat CONNECTED line with no recovery before it changes nothing either
        assert!(!note_core_protocol_event(
            &mut ctx,
            CoreProtocolEvent::Connected
        ));
        assert!(!ctx.core_runs_http2_after_recovery);
    }

    #[test]
    fn a_later_recovery_with_a_new_ping_clears_the_mark_again() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::Connected);
        assert!(ctx.core_runs_http2_after_recovery);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        assert!(
            ctx.core_runs_http2_after_recovery,
            "the core still runs HTTP/2 until it connects again"
        );
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::Connected);
        assert!(!ctx.core_runs_http2_after_recovery);
    }

    #[test]
    fn the_endpoint_choice_of_a_first_connect_does_not_count_for_a_later_recovery() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::Connected);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        // the second recovery line of the same episode must not reset what the episode saw
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        assert!(!note_core_protocol_event(
            &mut ctx,
            CoreProtocolEvent::Connected
        ));
        assert!(
            !ctx.core_runs_http2_after_recovery,
            "the ping of this episode was seen"
        );

        let mut quiet = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut quiet, CoreProtocolEvent::EndpointChosen);
        note_core_protocol_event(&mut quiet, CoreProtocolEvent::Connected);
        note_core_protocol_event(&mut quiet, CoreProtocolEvent::RecoveryStarted);
        assert!(
            note_core_protocol_event(&mut quiet, CoreProtocolEvent::Connected),
            "a ping of the first connect says nothing about this recovery"
        );
    }

    #[test]
    fn an_http2_or_auto_spawn_never_gets_the_mark() {
        for protocol in [
            ProfileProtocol::Http2,
            ProfileProtocol::Auto,
            ProfileProtocol::Other,
        ] {
            let mut ctx = ctx_spawned_with(protocol);
            note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
            assert!(!note_core_protocol_event(
                &mut ctx,
                CoreProtocolEvent::Connected
            ));
            assert!(!ctx.core_runs_http2_after_recovery, "{protocol:?}");
        }
        let mut no_facts = SessionContext::default();
        note_core_protocol_event(&mut no_facts, CoreProtocolEvent::RecoveryStarted);
        assert!(!note_core_protocol_event(
            &mut no_facts,
            CoreProtocolEvent::Connected
        ));
        assert!(!no_facts.core_runs_http2_after_recovery);
    }

    #[test]
    fn every_spawn_record_clears_the_mark_and_the_recovery_state() {
        let mut ctx = ctx_spawned_with(ProfileProtocol::Http3);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::Connected);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::RecoveryStarted);
        note_core_protocol_event(&mut ctx, CoreProtocolEvent::EndpointChosen);
        assert!(ctx.core_runs_http2_after_recovery && ctx.core_in_recovery);
        assert!(ctx.endpoint_chosen_since_recovery);
        record_spawn(&mut ctx, Some(some_facts(false)));
        assert!(!ctx.core_runs_http2_after_recovery);
        assert!(!ctx.core_in_recovery);
        assert!(!ctx.endpoint_chosen_since_recovery);
        record_spawn(&mut ctx, None);
        assert!(!ctx.core_runs_http2_after_recovery && !ctx.core_in_recovery);
    }

    #[test]
    fn the_view_says_http2_by_core_recovery_when_the_mark_is_set() {
        let facts = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http3);
        let view = session_overrides_view(Some(&facts), true, true, true);
        assert_eq!(
            view.protocol_in_use,
            Some(crate::drop_journal::ProtocolInUse::Http2)
        );
        assert_eq!(view.http2_reason, Http2Reason::CoreRecovery);
        assert!(
            !view.http2_session,
            "http2Session keeps its old meaning: the spawn itself ran HTTP/3"
        );
    }

    // -- Session notes in the server settings (plan 36-21, G-36-3 / G-36-4) --

    fn facts_with(profile_lan: bool, session_lan: bool, forced: bool) -> SessionFacts {
        let mut facts = some_facts(forced);
        facts.profile = pv(false, profile_lan, ProfileProtocol::Http2);
        facts.lan_allowed = session_lan;
        facts.killswitch_forced = forced;
        facts
    }

    #[test]
    fn a_forced_kill_switch_is_published_for_the_live_server() {
        let facts = facts_with(false, false, true);
        assert_eq!(
            session_overrides_view(Some(&facts), true, true, false),
            SessionOverridesView {
                killswitch_forced: true,
                lan_session: None,
                http2_session: false,
                http2_reason: Http2Reason::None,
                protocol_in_use: Some(crate::drop_journal::ProtocolInUse::Http2),
            }
        );
    }

    #[test]
    fn a_local_network_value_that_differs_from_the_profile_is_published() {
        let allowed = facts_with(false, true, false);
        assert_eq!(
            session_overrides_view(Some(&allowed), true, true, false).lan_session,
            Some(true)
        );
        let blocked = facts_with(true, false, false);
        assert_eq!(
            session_overrides_view(Some(&blocked), true, true, false).lan_session,
            Some(false)
        );
        let same = facts_with(true, true, false);
        assert_eq!(
            session_overrides_view(Some(&same), true, true, false).lan_session,
            None
        );
    }

    #[test]
    fn no_session_another_server_or_no_facts_publish_nothing() {
        let facts = facts_with(false, true, true);
        let empty = SessionOverridesView::default();
        assert_eq!(
            session_overrides_view(Some(&facts), false, true, false),
            empty
        );
        assert_eq!(
            session_overrides_view(Some(&facts), true, false, false),
            empty
        );
        assert_eq!(session_overrides_view(None, true, true, false), empty);
        assert!(!empty.killswitch_forced && empty.lan_session.is_none());
    }

    #[test]
    fn the_session_overrides_view_serializes_as_five_camel_case_fields() {
        let json = serde_json::to_string(&SessionOverridesView {
            killswitch_forced: true,
            lan_session: None,
            http2_session: true,
            http2_reason: Http2Reason::CoreRecovery,
            protocol_in_use: Some(crate::drop_journal::ProtocolInUse::Http2),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"killswitchForced":true,"lanSession":null,"http2Session":true,"http2Reason":"core-recovery","protocolInUse":"http2"}"#
        );
    }

    fn facts_with_protocols(profile: ProfileProtocol, session: ProfileProtocol) -> SessionFacts {
        let mut facts = some_facts(false);
        facts.profile = pv(false, true, profile);
        facts.protocol = session;
        facts
    }

    // -- D-04: the reason for HTTP/2 and the protocol in use --

    #[test]
    fn an_http2_spawn_over_an_http3_profile_is_a_fallback() {
        use crate::drop_journal::ProtocolInUse;
        let fallback = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http2);
        let view = session_overrides_view(Some(&fallback), true, true, false);
        assert_eq!(view.http2_reason, Http2Reason::Fallback);
        assert_eq!(view.protocol_in_use, Some(ProtocolInUse::Http2));
        assert!(view.http2_session);
    }

    #[test]
    fn a_session_that_runs_what_its_profile_says_has_no_http2_reason() {
        use crate::drop_journal::ProtocolInUse;
        for (profile, session, expected) in [
            (
                ProfileProtocol::Http3,
                ProfileProtocol::Http3,
                Some(ProtocolInUse::Http3),
            ),
            (
                ProfileProtocol::Http2,
                ProfileProtocol::Http2,
                Some(ProtocolInUse::Http2),
            ),
            (
                ProfileProtocol::Auto,
                ProfileProtocol::Auto,
                Some(ProtocolInUse::Auto),
            ),
            (ProfileProtocol::Other, ProfileProtocol::Other, None),
        ] {
            let facts = facts_with_protocols(profile, session);
            let view = session_overrides_view(Some(&facts), true, true, false);
            assert_eq!(view.http2_reason, Http2Reason::None, "{profile:?}");
            assert_eq!(view.protocol_in_use, expected, "{profile:?}");
            assert!(!view.http2_session, "{profile:?}");
        }
    }

    #[test]
    fn the_spawn_reason_wins_when_the_spawn_itself_ran_http2() {
        let facts = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http2);
        // The recovery mark is only ever set for an HTTP/3 spawn; if both ever held, the spawn
        // reason is the true one because the core never ran HTTP/3 in this session.
        assert_eq!(
            session_overrides_view(Some(&facts), true, true, true).http2_reason,
            Http2Reason::Fallback
        );
    }

    #[test]
    fn protocol_in_use_is_the_one_value_the_view_carries() {
        use crate::drop_journal::ProtocolInUse;
        let h3 = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http3);
        assert_eq!(protocol_in_use(&h3, false), Some(ProtocolInUse::Http3));
        assert_eq!(protocol_in_use(&h3, true), Some(ProtocolInUse::Http2));
        for core_http2 in [false, true] {
            assert_eq!(
                session_overrides_view(Some(&h3), true, true, core_http2).protocol_in_use,
                protocol_in_use(&h3, core_http2)
            );
        }
        let other = facts_with_protocols(ProfileProtocol::Other, ProfileProtocol::Other);
        assert_eq!(protocol_in_use(&other, false), None);
    }

    // -- D-07: the line of a session the user ends --

    #[test]
    fn a_connected_session_without_a_draft_is_due_a_session_end_line() {
        use crate::drop_journal::ProtocolInUse;
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        ctx.facts = Some(facts_with_protocols(
            ProfileProtocol::Http3,
            ProfileProtocol::Http3,
        ));
        let later = t0 + Duration::from_secs(90);
        assert_eq!(
            session_end_due(&ctx, later),
            Some((Some(ProtocolInUse::Http3), 90))
        );
        ctx.core_runs_http2_after_recovery = true;
        assert_eq!(
            session_end_due(&ctx, later),
            Some((Some(ProtocolInUse::Http2), 90)),
            "the core mark moves the protocol the line names"
        );
        ctx.facts = None;
        assert_eq!(session_end_due(&ctx, later), Some((None, 90)));
    }

    #[test]
    fn no_session_end_line_is_due_with_a_draft_open_without_a_connect_or_in_a_planned_window() {
        let t0 = Instant::now();
        let draft = || {
            crate::drop_journal::DropDraft::open(
                None,
                None,
                None,
                crate::drop_journal::DropCause::TunnelLost,
            )
        };

        let mut with_draft = SessionContext::default();
        note_session_connected(&mut with_draft, t0);
        assert!(open_drop(&mut with_draft, draft()));
        assert_eq!(session_end_due(&with_draft, t0), None);

        let never = SessionContext::default();
        assert_eq!(session_end_due(&never, t0), None);

        let mut planned = SessionContext::default();
        note_session_connected(&mut planned, t0);
        begin_planned_restart(&mut planned, test_planned(t0));
        assert_eq!(session_end_due(&planned, t0), None);
    }

    #[test]
    fn a_session_that_ended_is_not_due_a_line_again() {
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        assert!(session_end_due(&ctx, t0).is_some());
        note_session_ended(&mut ctx);
        assert_eq!(session_end_due(&ctx, t0), None);
        assert!(ctx.session_connected_at.is_none());
    }

    // -- the count of useless runs --

    #[test]
    fn only_a_tunnel_that_broke_soon_and_carried_next_to_nothing_was_a_useless_run() {
        const SOON: Duration = Duration::from_secs(179);
        const LITTLE: Option<u64> = Some(USELESS_RUN_MAX_BYTES - 1);
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        assert_eq!(
            note_run_lost(&mut ctx, "a", true, LITTLE, t0).all,
            0,
            "it has never connected"
        );
        note_session_connected(&mut ctx, t0);
        let mut lost = |path, tunnel_lost, received, after| {
            let runs = note_run_lost(&mut ctx, path, tunnel_lost, received, t0 + after);
            (runs.same, runs.all)
        };
        for num in 1..=3 {
            assert_eq!(lost("a", true, LITTLE, SOON), (num, num));
        }
        assert_eq!(lost("b", true, LITTLE, SOON), (1, 4), "another server");
        assert_eq!(lost("a", true, LITTLE, SOON), (1, 5), "and back");
        assert_eq!(lost("a", false, LITTLE, SOON), (0, 0));
        for (what, tunnel_lost, received, after) in [
            (
                "the PC lost its network, or the core died",
                false,
                LITTLE,
                SOON,
            ),
            ("it lasted", true, LITTLE, USELESS_RUN_MAX_AGE),
            ("it carried data", true, Some(USELESS_RUN_MAX_BYTES), SOON),
            ("nobody knows how much it carried", true, None, SOON),
        ] {
            assert_eq!(lost("a", true, LITTLE, SOON), (1, 1));
            assert_eq!(lost("a", tunnel_lost, received, after), (0, 0), "{what}");
            assert_eq!(lost("a", true, LITTLE, SOON), (1, 1), "{what}: anew");
            assert_eq!(lost("b", false, LITTLE, SOON), (0, 0));
        }
    }

    #[test]
    fn a_core_that_stayed_is_judged_by_what_came_since() {
        const HALF: u64 = USELESS_RUN_MAX_BYTES / 2;
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        let lost = |ctx: &mut SessionContext, received| {
            note_run_lost(ctx, "a", true, Some(received), t0).same
        };
        assert_eq!(lost(&mut ctx, HALF), 1);
        ctx.kept_core_octets = HALF;
        assert_eq!(lost(&mut ctx, HALF * 2), 2, "half a megabyte again");
        ctx.kept_core_octets = HALF * 2;
        assert_eq!(lost(&mut ctx, HALF * 4), 0, "this run was of use");
        // A new core has an adapter of its own.
        record_spawn(&mut ctx, None);
        assert_eq!(ctx.kept_core_octets, 0);
    }

    // -- D-21: lengths run from connect or from the last protocol change --

    #[test]
    fn a_connect_starts_both_the_session_and_the_protocol_phase() {
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        assert_eq!(ctx.session_connected_at, Some(t0));
        assert_eq!(ctx.phase_started_at, Some(t0));
        assert_eq!(
            session_secs_at(&ctx, t0 + Duration::from_secs(45)),
            Some(45)
        );
    }

    #[test]
    fn a_protocol_change_restarts_the_clock_and_keeps_the_session_start() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(43_200);
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        note_protocol_phase(&mut ctx, t1);
        assert_eq!(ctx.session_connected_at, Some(t0));
        assert_eq!(ctx.phase_started_at, Some(t1));
        assert_eq!(
            session_secs_at(&ctx, t1 + Duration::from_secs(30)),
            Some(30),
            "an end after the move reports the HTTP/2 phase"
        );
    }

    #[test]
    fn a_session_that_ended_has_no_phase_clock_either() {
        let t0 = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, t0);
        note_protocol_phase(&mut ctx, t0 + Duration::from_secs(5));
        note_session_ended(&mut ctx);
        assert!(ctx.phase_started_at.is_none());
        assert_eq!(session_secs_at(&ctx, t0 + Duration::from_secs(9)), None);
    }

    #[test]
    fn the_default_view_names_no_reason_and_no_protocol() {
        let empty = SessionOverridesView::default();
        assert_eq!(empty.http2_reason, Http2Reason::None);
        assert_eq!(empty.protocol_in_use, None);
        assert!(!empty.http2_session);
        let facts = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http2);
        assert_eq!(
            session_overrides_view(Some(&facts), false, true, true),
            empty
        );
        assert_eq!(
            session_overrides_view(Some(&facts), true, false, true),
            empty
        );
        assert_eq!(session_overrides_view(None, true, true, true), empty);
    }

    #[test]
    fn the_view_wire_shape_is_pinned_for_the_reason_cases() {
        let json = |view: &SessionOverridesView| serde_json::to_string(view).unwrap();
        assert_eq!(
            json(&SessionOverridesView {
                killswitch_forced: true,
                lan_session: None,
                http2_session: true,
                http2_reason: Http2Reason::Fallback,
                protocol_in_use: Some(crate::drop_journal::ProtocolInUse::Http2),
            }),
            r#"{"killswitchForced":true,"lanSession":null,"http2Session":true,"http2Reason":"fallback","protocolInUse":"http2"}"#
        );
        assert_eq!(
            json(&SessionOverridesView::default()),
            r#"{"killswitchForced":false,"lanSession":null,"http2Session":false,"http2Reason":"none","protocolInUse":null}"#
        );
        let recovered = SessionOverridesView {
            http2_reason: Http2Reason::CoreRecovery,
            protocol_in_use: Some(crate::drop_journal::ProtocolInUse::Auto),
            ..SessionOverridesView::default()
        };
        assert!(
            json(&recovered).ends_with(r#""http2Reason":"core-recovery","protocolInUse":"auto"}"#)
        );
    }

    #[test]
    fn http2_session_is_published_when_the_core_runs_http2_over_an_http3_profile() {
        let stepped = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http2);
        assert!(session_overrides_view(Some(&stepped), true, true, false).http2_session);
    }

    #[test]
    fn http2_session_is_false_when_the_protocols_match_or_the_profile_is_not_http3() {
        for (profile, session) in [
            (ProfileProtocol::Http3, ProfileProtocol::Http3),
            (ProfileProtocol::Http2, ProfileProtocol::Http2),
            (ProfileProtocol::Auto, ProfileProtocol::Auto),
            (ProfileProtocol::Auto, ProfileProtocol::Http2),
            (ProfileProtocol::Other, ProfileProtocol::Http2),
        ] {
            let facts = facts_with_protocols(profile, session);
            assert!(
                !session_overrides_view(Some(&facts), true, true, false).http2_session,
                "{profile:?} -> {session:?}"
            );
        }
    }

    #[test]
    fn http2_session_is_false_without_facts_a_live_session_or_the_same_server() {
        let stepped = facts_with_protocols(ProfileProtocol::Http3, ProfileProtocol::Http2);
        assert!(!session_overrides_view(None, true, true, false).http2_session);
        assert!(!session_overrides_view(Some(&stepped), false, true, false).http2_session);
        assert!(!session_overrides_view(Some(&stepped), true, false, false).http2_session);
    }

    #[test]
    fn connecting_connected_reconnecting_and_recovering_count_as_a_live_session() {
        use crate::commands::vpn::VpnStatus;
        for live in [
            VpnStatus::Connecting,
            VpnStatus::Connected,
            VpnStatus::Reconnecting,
            VpnStatus::Recovering,
        ] {
            assert!(is_live_session_status(live), "{live:?} is live");
        }
        for idle in [
            VpnStatus::Disconnected,
            VpnStatus::Disconnecting,
            VpnStatus::Error,
        ] {
            assert!(!is_live_session_status(idle), "{idle:?} is not live");
        }
    }

    #[test]
    fn the_session_overrides_command_takes_an_id_and_is_registered_with_the_window() {
        let lib = include_str!("./lib.rs");
        assert!(lib.contains("session_override::get_session_overrides"));
        let src = include_str!("./session_override.rs");
        let start = src
            .find("fn get_session_overrides(")
            .expect("command exists");
        let signature = &src[start..start + 160];
        assert!(signature.contains("id: String"), "ids only, never a path");
    }
}

#[cfg(test)]
mod drop_summary_tests {
    use super::*;
    use crate::drop_journal::{DropAction, DropCause, DropDraft, ProtocolInUse};

    fn draft(cause: DropCause) -> DropDraft {
        DropDraft::open(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(300),
            cause,
        )
    }

    #[test]
    fn the_first_declaration_opens_a_draft_and_a_second_keeps_the_first() {
        let mut ctx = SessionContext::default();
        assert!(open_drop(&mut ctx, draft(DropCause::TunnelLost)));
        assert!(!open_drop(&mut ctx, draft(DropCause::InternetLost)));
        let kept = take_drop(&mut ctx).expect("the first draft is still there");
        assert_eq!(kept.cause, DropCause::TunnelLost);
    }

    #[test]
    fn a_draft_is_taken_once() {
        let mut ctx = SessionContext::default();
        assert!(take_drop(&mut ctx).is_none());
        assert!(open_drop(&mut ctx, draft(DropCause::TunnelLost)));
        assert!(take_drop(&mut ctx).is_some());
        assert!(
            take_drop(&mut ctx).is_none(),
            "a closed drop is never closed twice"
        );
        assert!(
            open_drop(&mut ctx, draft(DropCause::TunnelLost)),
            "after the close the next drop opens its own draft"
        );
    }

    #[test]
    fn the_session_length_is_counted_from_the_connected_edge() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        assert_eq!(
            session_secs_at(&ctx, t0),
            None,
            "no Connected edge, no length"
        );
        note_session_connected(&mut ctx, t0);
        assert_eq!(
            session_secs_at(&ctx, t0 + Duration::from_secs(300)),
            Some(300)
        );
        // A clock that reads earlier than the stamp never underflows.
        assert_eq!(session_secs_at(&ctx, t0), Some(0));
    }

    #[test]
    fn the_landing_decides_the_action() {
        assert_eq!(
            landing_action(0, StepProtocol::Profile),
            DropAction::Recovered
        );
        assert_eq!(
            landing_action(0, StepProtocol::Http2),
            DropAction::Http2Switch
        );
        assert_eq!(
            landing_action(2, StepProtocol::Profile),
            DropAction::Failover
        );
        assert_eq!(landing_action(2, StepProtocol::Http2), DropAction::Failover);
        assert_eq!(landing_action(1, StepProtocol::Http2), DropAction::Failover);
    }

    #[test]
    fn the_gone_time_is_the_time_from_the_declaration_to_the_landing() {
        let opened = draft(DropCause::TunnelLost);
        let at = opened.opened_instant + Duration::from_millis(3200);
        let entry = opened.close(DropAction::Recovered, None, at);
        assert_eq!(entry.gone_ms, Some(3200));
    }

    #[test]
    fn a_walk_respawn_keeps_the_draft_and_the_session_stamp() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        note_session_connected(&mut ctx, t0);
        assert!(open_drop(&mut ctx, draft(DropCause::TunnelLost)));
        record_spawn(&mut ctx, None);
        assert!(ctx.drop_draft.is_some(), "a respawn is inside the drop");
        assert_eq!(session_secs_at(&ctx, t0 + Duration::from_secs(5)), Some(5));
    }
}

#[cfg(test)]
mod planned_restart_window_tests {
    use super::*;
    use crate::drop_journal::{DropCause, DropDraft};

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    use crate::commands::vpn::VpnStatus;
    use crate::drop_journal::{DropAction, PlannedEnd};

    fn key() -> String {
        crate::lifecycle::canonical_path_key("c:/cfg/a.toml")
    }

    #[test]
    fn a_restart_whose_reconnect_never_begins_ends_after_the_backstop() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        assert!(
            !in_planned_restart(&ctx, t0),
            "no restart announced, no window"
        );
        begin_planned_restart(&mut ctx, test_planned(t0));
        assert!(in_planned_restart(&ctx, t0 + secs(119)));
        assert!(!in_planned_restart(&ctx, t0 + secs(121)));
        assert_eq!(PLANNED_RESTART_WINDOW, secs(120));
        note_planned_respawn(&mut ctx, t0 + secs(130));
        assert!(
            ctx.planned_restart.is_none(),
            "a spawn after the backstop never revives the window"
        );
    }

    #[test]
    fn a_withdrawn_restart_closes_its_window_and_writes_nothing() {
        // R2-02: the reconnect the announcement was made for did not start (the session moved to a
        // backend recovery while the step ran), so the window is taken back, even after the
        // recovery spawned a core, and the recovery's landing is no planned restart.
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        note_planned_respawn(&mut ctx, t0 + secs(2));
        assert!(withdraw_planned_restart(&mut ctx, DropCause::ClientVerbose));
        assert!(ctx.planned_restart.is_none());
        assert!(!in_planned_restart(&ctx, t0 + secs(3)));
        assert!(
            planned_end_on_status(
                &mut ctx,
                VpnStatus::Recovering,
                VpnStatus::Connected,
                Some(&key()),
                t0 + secs(4),
            )
            .is_none(),
            "the recovery's Connected edge records no planned restart"
        );
        assert!(
            !withdraw_planned_restart(&mut ctx, DropCause::ClientVerbose),
            "nothing left to withdraw"
        );
    }

    #[test]
    fn a_withdrawal_of_another_kind_keeps_the_window() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        assert!(!withdraw_planned_restart(
            &mut ctx,
            DropCause::ServerVerbose
        ));
        assert!(in_planned_restart(&ctx, t0));
    }

    #[test]
    fn a_begun_reconnect_keeps_the_window_however_long_the_server_takes() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        note_planned_respawn(&mut ctx, t0 + secs(5));
        assert!(in_planned_restart(&ctx, t0 + secs(600)));
    }

    #[test]
    fn the_reconnects_connected_edge_lands_the_restart_and_a_later_drop_is_a_drop() {
        // LC-01: «Переподключить сейчас» lands at second 5; the server really drops at second 40.
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        let k = key();
        for (prev, next) in [
            (VpnStatus::Connected, VpnStatus::Disconnected),
            (VpnStatus::Disconnected, VpnStatus::Connecting),
        ] {
            assert!(planned_end_on_status(&mut ctx, prev, next, Some(&k), t0).is_none());
        }
        note_planned_respawn(&mut ctx, t0 + secs(1));
        let (draft, end) = planned_end_on_status(
            &mut ctx,
            VpnStatus::Connecting,
            VpnStatus::Connected,
            Some(&k),
            t0 + secs(5),
        )
        .expect("the landing ends the restart");
        assert_eq!(end, PlannedEnd::Landed);
        assert_eq!(draft.cause, crate::drop_journal::DropCause::ClientVerbose);
        assert!(!in_planned_restart(&ctx, t0 + secs(40)));
        let real = DropDraft::open(None, None, None, DropCause::TunnelLost);
        assert!(open_drop(&mut ctx, real), "the real drop gets its summary");
    }

    #[test]
    fn an_error_edge_of_the_reconnect_fails_the_restart() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        let ended = planned_end_on_status(
            &mut ctx,
            VpnStatus::Connecting,
            VpnStatus::Error,
            Some(&key()),
            t0 + secs(30),
        );
        assert_eq!(ended.map(|(_, end)| end), Some(PlannedEnd::Failed));
        assert!(ctx.planned_restart.is_none());
    }

    #[test]
    fn a_connect_already_running_at_the_announcement_does_not_land_it() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        let mut planned = test_planned(t0);
        planned.connected_at_announce = false;
        begin_planned_restart(&mut ctx, planned);
        assert!(planned_end_on_status(
            &mut ctx,
            VpnStatus::Connecting,
            VpnStatus::Connected,
            Some(&key()),
            t0 + secs(2)
        )
        .is_none());
        assert!(
            in_planned_restart(&ctx, t0 + secs(2)),
            "still waiting for its reconnect"
        );
    }

    #[test]
    fn a_connected_edge_of_another_server_ends_the_window_unrecorded() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        let other = crate::lifecycle::canonical_path_key("c:/cfg/b.toml");
        assert!(planned_end_on_status(
            &mut ctx,
            VpnStatus::Reconnecting,
            VpnStatus::Connected,
            Some(&other),
            t0
        )
        .is_none());
        assert!(ctx.planned_restart.is_none());
    }

    #[test]
    fn the_carried_disconnect_keeps_the_restart_and_a_user_disconnect_ends_it() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        assert!(planned_end_on_user_disconnect(&mut ctx, true, t0).is_none());
        assert!(
            in_planned_restart(&ctx, t0),
            "the save-and-reconnect leg is the restart"
        );
        assert!(planned_end_on_user_disconnect(&mut ctx, false, t0 + secs(90)).is_some());
        assert!(!in_planned_restart(&ctx, t0 + secs(90)));
    }

    #[test]
    fn a_connect_of_another_server_ends_the_restart_and_the_same_server_keeps_it() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        assert!(planned_end_on_connect(&mut ctx, &key(), t0).is_none());
        assert!(in_planned_restart(&ctx, t0));
        let other = crate::lifecycle::canonical_path_key("c:/cfg/b.toml");
        assert!(planned_end_on_connect(&mut ctx, &other, t0).is_some());
        assert!(!in_planned_restart(&ctx, t0));
    }

    #[test]
    fn the_walk_lands_or_fails_the_restart() {
        let t0 = Instant::now();
        for (action, end) in [
            (DropAction::GaveUp, Some(PlannedEnd::Failed)),
            (DropAction::Recovered, Some(PlannedEnd::Landed)),
            (DropAction::Http2Switch, Some(PlannedEnd::Landed)),
            (DropAction::UserDisconnected, None),
        ] {
            let mut ctx = SessionContext::default();
            begin_planned_restart(&mut ctx, test_planned(t0));
            assert_eq!(
                planned_end_on_walk(&mut ctx, action, t0).map(|(_, e)| e),
                end,
                "{action:?}"
            );
        }
    }

    #[test]
    fn a_drop_declared_inside_the_window_opens_no_draft() {
        let mut ctx = SessionContext::default();
        let t0 = Instant::now();
        begin_planned_restart(&mut ctx, test_planned(t0));
        let mut inside = DropDraft::open(None, None, None, DropCause::TunnelLost);
        inside.opened_instant = t0 + secs(10);
        assert!(!open_drop(&mut ctx, inside));
        assert!(ctx.drop_draft.is_none(), "the planned entry is the summary");
        let mut after = DropDraft::open(None, None, None, DropCause::TunnelLost);
        after.opened_instant = t0 + secs(121);
        assert!(
            open_drop(&mut ctx, after),
            "a drop after a restart that never began is a drop again"
        );
    }
}

#[cfg(test)]
mod self_recovery_tests {
    use super::*;
    use crate::drop_journal::{DropAction, DropCause, DropDraft, ProtocolInUse};

    fn draft(cause: DropCause) -> DropDraft {
        DropDraft::open(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(300),
            cause,
        )
    }

    fn connected_ctx(now: Instant) -> SessionContext {
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, now);
        ctx
    }

    #[test]
    fn a_declaration_that_meets_a_draft_opened_meanwhile_adopts_it() {
        // LC-08: the declarer saw no draft, a recovery line opened one before the declarer stored
        // its own.
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(!open_or_adopt_drop(&mut ctx, draft(DropCause::TunnelLost)));
        assert_eq!(
            ctx.drop_draft.as_ref().map(|d| d.cause),
            Some(DropCause::TunnelLost),
            "the declarer's cause wins"
        );
        assert_eq!(ctx.self_recovery_pid, None);
        assert!(
            take_self_recovery(&mut ctx, 7).is_none(),
            "the core's CONNECTED line no longer closes the walk's drop"
        );
        let mut empty = connected_ctx(now);
        assert!(open_or_adopt_drop(&mut empty, draft(DropCause::TunnelLost)));
        assert!(empty.drop_draft.is_some());
    }

    #[test]
    fn every_stored_draft_counts_and_a_refused_one_does_not() {
        // DD-07: a failed-probe run during which a drop opened writes no near-drop.
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert_eq!(ctx.drop_opened_seq, 0);
        assert!(open_drop(&mut ctx, draft(DropCause::TunnelLost)));
        assert_eq!(ctx.drop_opened_seq, 1);
        assert!(
            !open_drop(&mut ctx, draft(DropCause::TunnelLost)),
            "a second declaration of the same drop is refused"
        );
        assert_eq!(ctx.drop_opened_seq, 1, "a refused draft is no new drop");
        assert!(take_drop(&mut ctx).is_some());
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert_eq!(
            ctx.drop_opened_seq, 2,
            "a core self-recovery draft counts like any other"
        );
    }

    #[test]
    fn adopting_moves_the_opening_back_to_the_declarations_first_symptom() {
        // DD-08: a recovery line opened the draft 10 s after the first failed probe; the
        // declaration that adopts it knows the earlier symptom.
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let opened = draft(DropCause::CoreRecovery);
        let opened_at = opened.opened_instant;
        let first_failed = opened_at - Duration::from_secs(10);
        let opened_text = opened.opened_at.clone();
        assert!(open_self_recovery(&mut ctx, opened, 7, now));
        assert!(adopt_drop(
            &mut ctx,
            DropCause::TunnelLost,
            Some(first_failed)
        ));
        let kept = ctx.drop_draft.as_ref().expect("one draft");
        assert_eq!(kept.opened_instant, first_failed);
        assert_ne!(kept.opened_at, opened_text, "the local time moved with it");
        assert_eq!(kept.cause, DropCause::TunnelLost);
    }

    #[test]
    fn a_restart_from_the_panel_stays_the_cause_when_the_core_does_not_come_back() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::ServerRestarted),
            7,
            now
        ));
        assert!(adopt_drop(&mut ctx, DropCause::TunnelLost, None));
        assert_eq!(
            ctx.drop_draft.as_ref().unwrap().cause,
            DropCause::ServerRestarted
        );
        assert!(
            take_self_recovery(&mut ctx, 7).is_none(),
            "it changed hands"
        );
    }

    #[test]
    fn adopting_keeps_an_earlier_opening_when_the_symptom_is_later() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let opened = draft(DropCause::CoreRecovery);
        let opened_at = opened.opened_instant;
        assert!(open_self_recovery(&mut ctx, opened, 7, now));
        assert!(adopt_drop(
            &mut ctx,
            DropCause::TunnelLost,
            Some(opened_at + Duration::from_secs(5))
        ));
        assert_eq!(ctx.drop_draft.as_ref().unwrap().opened_instant, opened_at);
        assert!(adopt_drop(&mut ctx, DropCause::TunnelLost, None));
        assert_eq!(ctx.drop_draft.as_ref().unwrap().opened_instant, opened_at);
    }

    #[test]
    fn a_declaration_that_meets_a_draft_opened_meanwhile_moves_it_to_its_own_opening() {
        // LC-08 + DD-08: the declarer's own draft carries its first symptom.
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let recovery = draft(DropCause::CoreRecovery);
        let recovery_at = recovery.opened_instant;
        assert!(open_self_recovery(&mut ctx, recovery, 7, now));
        let mut declared = draft(DropCause::TunnelLost);
        declared.start_no_later_than(recovery_at - Duration::from_secs(12));
        let declared_at = declared.opened_instant;
        assert!(!open_or_adopt_drop(&mut ctx, declared));
        assert_eq!(ctx.drop_draft.as_ref().unwrap().opened_instant, declared_at);
    }

    #[test]
    fn a_draft_opened_during_a_run_is_dated_from_the_run_start() {
        // DET-03: one event, one number. The run began 29 s before the core said it recovers.
        let now = Instant::now();
        let t0 = now - Duration::from_secs(29);
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, now - Duration::from_secs(3600));
        ctx.probe_run_since = Some(t0);
        assert_eq!(draft_symptom(&ctx, None), Some(t0));
        let opened = DropDraft::open_at(None, None, None, DropCause::CoreRecovery, t0, now);
        assert_eq!(opened.opened_instant, t0);
        let entry = opened.close(DropAction::Recovered, None, now + Duration::from_secs(2));
        assert_eq!(entry.gone_ms, Some(31_000), "from the first failed probe");
    }

    #[test]
    fn the_earlier_of_the_given_symptom_and_the_run_start_wins() {
        let now = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, now - Duration::from_secs(3600));
        ctx.probe_run_since = Some(now - Duration::from_secs(20));
        let earlier = now - Duration::from_secs(40);
        assert_eq!(draft_symptom(&ctx, Some(earlier)), Some(earlier));
        let later = now - Duration::from_secs(5);
        assert_eq!(
            draft_symptom(&ctx, Some(later)),
            Some(now - Duration::from_secs(20))
        );
        assert_eq!(draft_symptom(&SessionContext::default(), None), None);
    }

    #[test]
    fn a_run_anchor_from_before_the_session_is_not_used() {
        // A stale anchor of an older session must not date a draft of this one.
        let now = Instant::now();
        let mut ctx = SessionContext::default();
        note_session_connected(&mut ctx, now - Duration::from_secs(10));
        ctx.probe_run_since = Some(now - Duration::from_secs(300));
        assert_eq!(draft_symptom(&ctx, None), None);
        let given = now - Duration::from_secs(2);
        assert_eq!(draft_symptom(&ctx, Some(given)), Some(given));
    }

    #[test]
    fn a_recovery_line_of_a_connected_session_opens_the_draft_and_owns_it() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert_eq!(ctx.self_recovery_pid, Some(7));
        assert!(ctx.drop_draft.is_some());
    }

    #[test]
    fn a_recovery_line_opens_nothing_with_a_draft_open_before_the_first_connect_or_in_a_planned_restart(
    ) {
        let now = Instant::now();

        let mut open = connected_ctx(now);
        assert!(open_drop(&mut open, draft(DropCause::TunnelLost)));
        assert!(!open_self_recovery(
            &mut open,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert_eq!(open.self_recovery_pid, None);
        assert_eq!(
            open.drop_draft.as_ref().map(|d| d.cause),
            Some(DropCause::TunnelLost)
        );

        let mut never = SessionContext::default();
        assert!(!open_self_recovery(
            &mut never,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(never.drop_draft.is_none() && never.self_recovery_pid.is_none());

        let mut planned = connected_ctx(now);
        begin_planned_restart(&mut planned, test_planned(now));
        assert!(!open_self_recovery(
            &mut planned,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(planned.drop_draft.is_none() && planned.self_recovery_pid.is_none());
    }

    #[test]
    fn only_the_owning_core_takes_its_self_recovery_draft() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(
            take_self_recovery(&mut ctx, 8).is_none(),
            "another core owns nothing here"
        );
        assert!(ctx.drop_draft.is_some() && ctx.self_recovery_pid == Some(7));
        assert!(take_self_recovery(&mut ctx, 7).is_some());
        assert_eq!(ctx.self_recovery_pid, None);
        assert!(take_self_recovery(&mut ctx, 7).is_none(), "taken once");

        let mut monitor = connected_ctx(now);
        assert!(open_drop(&mut monitor, draft(DropCause::TunnelLost)));
        assert!(
            take_self_recovery(&mut monitor, 7).is_none(),
            "a draft the monitor opened is never closed by a CONNECTED line"
        );
        assert!(monitor.drop_draft.is_some());
    }

    #[test]
    fn adopting_an_open_self_recovery_draft_replaces_the_cause_and_keeps_the_opening_instant() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let opened = draft(DropCause::CoreRecovery);
        let instant = opened.opened_instant;
        assert!(open_self_recovery(&mut ctx, opened, 7, now));
        assert!(adopt_drop(&mut ctx, DropCause::TunnelLost, None));
        assert_eq!(
            ctx.self_recovery_pid, None,
            "the declaring path owns the drop now"
        );
        let kept = ctx.drop_draft.as_ref().expect("still one draft");
        assert_eq!(kept.cause, DropCause::TunnelLost);
        assert_eq!(kept.opened_instant, instant);
    }

    #[test]
    fn adopting_changes_nothing_on_a_draft_the_monitor_opened_and_fails_without_a_draft() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(
            !adopt_drop(&mut ctx, DropCause::CoreExited, None),
            "no draft, nothing to adopt"
        );
        assert!(open_drop(&mut ctx, draft(DropCause::InternetLost)));
        assert!(
            adopt_drop(&mut ctx, DropCause::CoreExited, None),
            "an open draft is already the drop"
        );
        assert_eq!(
            ctx.drop_draft.as_ref().map(|d| d.cause),
            Some(DropCause::InternetLost),
            "the first cause stays"
        );
    }

    #[test]
    fn a_respawn_ends_the_ownership_and_keeps_the_draft() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        record_spawn(&mut ctx, None);
        assert_eq!(ctx.self_recovery_pid, None);
        assert!(ctx.drop_draft.is_some(), "a respawn is inside the drop");
    }

    #[test]
    fn taking_the_draft_any_way_ends_the_ownership() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(take_drop(&mut ctx).is_some());
        assert_eq!(
            ctx.self_recovery_pid, None,
            "a closed drop leaves no owner behind"
        );
    }

    #[test]
    fn replay_a_core_that_recovers_by_itself_writes_one_recovered_entry() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let opened = draft(DropCause::CoreRecovery);
        let at = opened.opened_instant + Duration::from_secs(3);
        assert!(open_self_recovery(&mut ctx, opened, 7, now));
        assert!(
            !open_self_recovery(&mut ctx, draft(DropCause::CoreRecovery), 7, now),
            "a second recovery line of the same episode adds nothing"
        );
        let closed = take_self_recovery(&mut ctx, 7).expect("the core's own CONNECTED closes it");
        let entry = closed.close(DropAction::Recovered, None, at);
        assert_eq!(entry.cause, DropCause::CoreRecovery);
        assert_eq!(entry.action, DropAction::Recovered);
        assert_eq!(entry.gone_ms, Some(3000));
        assert!(ctx.drop_draft.is_none());
    }

    #[test]
    fn replay_a_monitor_takeover_survives_the_next_cores_connected_line() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        let opened = draft(DropCause::CoreRecovery);
        let instant = opened.opened_instant;
        assert!(open_self_recovery(&mut ctx, opened, 7, now));
        assert!(adopt_drop(&mut ctx, DropCause::TunnelLost, None));
        record_spawn(&mut ctx, None);
        assert!(
            take_self_recovery(&mut ctx, 8).is_none(),
            "the next core's CONNECTED line must not close the draft early"
        );
        let kept = take_drop(&mut ctx).expect("the walk's landing closes it");
        assert_eq!(kept.cause, DropCause::TunnelLost);
        assert_eq!(kept.opened_instant, instant);
    }

    #[test]
    fn replay_an_unexpected_exit_after_a_recovery_line_is_one_draft_with_the_exit_cause() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        assert!(adopt_drop(&mut ctx, DropCause::CoreExited, None));
        let only = take_drop(&mut ctx).expect("one draft");
        assert_eq!(only.cause, DropCause::CoreExited);
        assert!(take_drop(&mut ctx).is_none());
    }

    #[test]
    fn replay_a_user_disconnect_after_a_recovery_line_finds_the_draft_to_close() {
        let now = Instant::now();
        let mut ctx = connected_ctx(now);
        assert!(open_self_recovery(
            &mut ctx,
            draft(DropCause::CoreRecovery),
            7,
            now
        ));
        let found = take_drop(&mut ctx).expect("the user disconnect closes it as in 37.1-11");
        assert_eq!(found.cause, DropCause::CoreRecovery);
    }
}

/// A planned restart of the session `c:/cfg/a.toml`, announced at `now` while connected.
#[cfg(test)]
pub(crate) fn test_planned(now: Instant) -> PlannedRestart {
    PlannedRestart::new(
        crate::lifecycle::canonical_path_key("c:/cfg/a.toml"),
        crate::drop_journal::DropDraft::open_at(
            Some("a-1a2b3c4d".to_string()),
            None,
            None,
            crate::drop_journal::DropCause::ClientVerbose,
            now,
            now,
        ),
        true,
        now,
    )
}

#[cfg(test)]
mod hold_wiring_tests {
    use super::*;
    use std::time::Duration;

    const TEXT: &str = "loglevel = \"info\"\nkillswitch_enabled = true\n\n[endpoint]\n\
        hostname = \"vpn.example.com\"\naddresses = [\"203.0.113.7:443\"]\nusername = \"user\"\n\
        password = \"pw\"\nupstream_protocol = \"http3\"\n\n[listener.tun]\nmtu_size = 1350\n\
        included_routes = [\"0.0.0.0/0\"]\nexcluded_routes = []\n";

    fn doc(prefix: &str) -> DocumentMut {
        format!("{prefix}{TEXT}").parse().unwrap()
    }

    fn apply(doc: &mut DocumentMut, hold_core: bool) -> AppliedOverrides {
        let overrides = SessionOverrides {
            hold_core,
            ..SessionOverrides::default()
        };
        apply_session_overrides(doc, &overrides, StepProtocol::Profile, "c:/p.toml")
    }

    fn retry_of(doc: &DocumentMut) -> Option<String> {
        doc.get("connect_retry")
            .and_then(|i| i.as_str())
            .map(str::to_string)
    }

    #[test]
    fn hold_wiring_session_copy_carries_recovery_only_for_the_hold_core() {
        let mut held = doc("");
        let mut plain = doc("");
        apply(&mut held, true);
        apply(&mut plain, false);
        assert_eq!(retry_of(&held).as_deref(), Some("recovery"));
        assert_eq!(retry_of(&plain), None);
        // The edit changes nothing else: Kill Switch, ports and routes are those of the plain copy.
        for key in ["killswitch_enabled", "killswitch_allow_ports"] {
            assert_eq!(
                held.get(key).map(|i| i.to_string()),
                plain.get(key).map(|i| i.to_string()),
                "{key}"
            );
        }
        for key in ["included_routes", "excluded_routes"] {
            assert_eq!(
                held["listener"]["tun"][key].to_string(),
                plain["listener"]["tun"][key].to_string(),
                "{key}"
            );
        }
        // The saved profile's own value never reaches a normal spawn.
        for saved in ["recovery", "attempts"] {
            let mut from_saved = doc(&format!("connect_retry = \"{saved}\"\n"));
            let applied = apply(&mut from_saved, false);
            assert_eq!(retry_of(&from_saved), None, "saved {saved}");
            assert!(applied.changed, "removing the key is a change ({saved})");
        }
    }

    #[test]
    fn hold_wiring_no_override_constructor_carries_the_hold_core() {
        let prev = SessionOverrides {
            hold_core: true,
            carry_for_reconnect: true,
            session_key: Some("k".to_string()),
            ..SessionOverrides::default()
        };
        assert!(!overrides_after_disconnect(&prev, true, Some("k"), None).hold_core);
        assert!(!overrides_after_disconnect(&prev, false, Some("k"), None).hold_core);
        assert!(!overrides_for_connect(&prev, "k", None).hold_core);
        assert!(!overrides_for_connect(&prev, "other", None).hold_core);
        assert!(!overrides_after_recovery(&prev, StepProtocol::Profile, "k", 0).hold_core);
        assert!(!overrides_after_recovery(&prev, StepProtocol::Http2, "k", 1).hold_core);
        assert!(!walk_start_overrides(&prev, None).hold_core);
    }

    #[test]
    fn hold_wiring_hold_core_start_always_stamps_the_clock() {
        let mut ctx = SessionContext::default();
        let t = Instant::now();
        mark_hold_core_start(&mut ctx, t, Default::default());
        assert!(ctx.overrides.hold_core);
        assert_eq!(ctx.hold_core_started_at, Some(t));
        let later = t + Duration::from_secs(10);
        mark_hold_core_start(&mut ctx, later, Default::default());
        assert_eq!(ctx.hold_core_started_at, Some(later));
    }

    #[test]
    fn hold_wiring_core_connected_marks_the_session() {
        let mut ctx = SessionContext::default();
        assert!(!ctx.session_connected_once);
        note_core_connected(&mut ctx);
        assert!(ctx.session_connected_once);
        let mut other = SessionContext::default();
        note_session_connected(&mut other, Instant::now());
        assert!(other.session_connected_once);
    }

    /// Production text of a source file: everything before its first test module, comments dropped.
    fn production(source: &str) -> String {
        let normalised = source.replace("\r\n", "\n");
        let head = normalised
            .split("\n#[cfg(test)]\nmod ")
            .next()
            .unwrap_or("");
        head.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hold_wiring_only_mark_hold_core_start_writes_the_stamp() {
        // A2: one restart limiter. Every hold-core start stamps it, through one function, and no
        // other line of the app writes a `Some` into it.
        let sources = [
            ("commands/vpn.rs", include_str!("commands/vpn.rs")),
            ("connectivity.rs", include_str!("connectivity.rs")),
            ("sidecar.rs", include_str!("sidecar.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("session_override.rs", include_str!("session_override.rs")),
        ];
        let needle = "hold_core_started_at = Some(";
        let mut total = 0;
        for (name, source) in sources {
            let text = production(source);
            let hits = text.matches(needle).count();
            if name == "session_override.rs" {
                assert_eq!(hits, 1, "exactly one writer");
                let from = text
                    .find(&["fn mark_hold_core_", "start("].concat())
                    .expect("the stamp writer exists");
                let body = &text[from..];
                let end = body.find("\n}\n").expect("end of the writer");
                assert!(body[..end].contains(needle), "the writer is the one");
            } else {
                assert_eq!(hits, 0, "{name} must not write the stamp");
            }
            total += hits;
        }
        assert_eq!(total, 1);
    }
}

#[cfg(test)]
mod core_connected_line_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_a_connected_line_after_the_loss_counts() {
        let loss = Instant::now();
        let mut ctx = SessionContext::default();
        assert!(!core_connected_after(&ctx, loss), "no line yet");
        note_core_connected_line(&mut ctx, loss - Duration::from_secs(1));
        assert!(
            !core_connected_after(&ctx, loss),
            "the first connect is older"
        );
        note_core_connected_line(&mut ctx, loss + Duration::from_secs(1));
        assert!(core_connected_after(&ctx, loss));
    }

    #[test]
    fn a_core_is_back_until_its_next_recovery_line() {
        let pause = Instant::now();
        let at = |secs| pause + Duration::from_secs(secs);
        let mut ctx = SessionContext::default();
        note_core_connected_line(&mut ctx, pause - Duration::from_secs(9));
        assert_eq!(core_back_since(&ctx, pause), None, "from before the pause");
        note_core_up(&mut ctx);
        note_core_connected_line(&mut ctx, at(3));
        assert_eq!(core_back_since(&ctx, pause), Some(at(3)));
        note_core_down(&mut ctx, at(5));
        assert_eq!(core_back_since(&ctx, pause), None);
        note_core_up(&mut ctx);
        note_core_connected_line(&mut ctx, at(8));
        assert_eq!(core_back_since(&ctx, pause), Some(at(8)));
    }

    #[test]
    fn a_new_core_and_a_consumed_verdict_differ() {
        let loss = Instant::now();
        let mut ctx = SessionContext::default();
        note_core_connected_line(&mut ctx, loss + Duration::from_secs(1));
        // A consumed loss verdict ends the down episode but is not a CONNECTED line.
        note_core_up(&mut ctx);
        assert!(core_connected_after(&ctx, loss));
        record_spawn(&mut ctx, None);
        assert!(
            !core_connected_after(&ctx, loss),
            "a new core starts from nothing"
        );
    }
}
