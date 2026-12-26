// Rust-owned system-DNS lifecycle safety net (FIX-A, RC-2).
//
// The core sets DNS servers on connect (client config `change_system_dns = true`, see ssh/mod.rs
// build_client_config), and the app ends it by force, so its own cleanup never runs. A normal VPN
// client GUARANTEES the original DNS regardless of how the tunnel process dies, so we own that
// guarantee here.
//
// The core of today writes only into its own adapter, which goes with it. What stays behind is in
// the Windows DNS client: settings read while the tunnel was up and answers that came through it,
// the likely cause of programs that got 403 after a VPN off→on until they were restarted. So every
// teardown compares the adapters with the snapshot without PowerShell, which takes milliseconds,
// puts back only what has really changed, and always tells the DNS client to read its settings
// again and to forget its answers (`dns_client::settle`). Setting the same servers once more, as
// every teardown did before, cost seconds and made AdGuard begin anew.
//
// Design: snapshot the pre-VPN system DNS ONCE (before the first tunnel), persist it in the
// protected tree (see `snapshot_dir`), and restore it on EVERY teardown path —
// disconnect, session teardown, app exit (RunEvent::Exit, AUDIT-2026-06-11 #10), AND a
// startup sweep that catches the previous session hard-dying without restore. The
// snapshot is taken only when no snapshot already exists,
// so a reconnect / connect-while-connected never overwrites the baseline with the tunnel
// resolver. The restore-command builder is a pure function so it is unit-tested without
// touching the live system.
//
// 403-after-reconnect fix (RC-2 / FIX-A).

use crate::data_adoption::first_launch_offer_pending;
use crate::logging::log_app;
use crate::protected_dir;
use crate::ssh::user_data_dir;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SNAPSHOT_FILE: &str = "dns_snapshot.json";

/// The folder of the snapshot: `dns\<account SID>` in the protected tree (SEC-LINK-01). Whoever
/// can write the snapshot chooses the DNS servers the elevated app sets, and whoever can put a
/// link in the way of it chooses the file the app writes and deletes. In the data folder, where
/// builds up to 3.2.0 kept it, any program of the account could do both.
///
/// The first call for an account takes over what such a build left there. The folder itself says
/// that this was done, so a file planted in the data folder later is never read. Whoever only wants
/// to restore asks [`left_behind`].
///
/// `None`: the folder cannot be made safe, so nothing is noted and nothing is restored. Almost no
/// connect comes that far, because the runtime copy of the profile needs the same tree; the one that
/// does is started from a profile that still holds its password itself.
fn snapshot_dir() -> Option<PathBuf> {
    let first_call = protected_dir::dns_dir_path().is_ok_and(|dir| !dir.exists());
    let dir = protected_dir::dns_dir().ok()?;
    if first_call {
        take_over(&user_data_dir().join(SNAPSHOT_FILE), &dir);
    }
    Some(dir)
}

/// The snapshot that waits for a restore, if there is one.
///
/// While the first-launch offer waits for an answer, the data of the other install can still bring
/// a snapshot, and [`snapshot_dir`] looks at the old place only once. So that look waits too:
/// without the folder no connect of this build has left anything to restore.
fn left_behind(offer_pending: impl FnOnce() -> bool) -> Option<PathBuf> {
    let first_look = protected_dir::dns_dir_path().is_ok_and(|dir| !dir.exists());
    if first_look && offer_pending() {
        return None;
    }
    Some(snapshot_dir()?.join(SNAPSHOT_FILE)).filter(|path| path.exists())
}

/// Moves the snapshot of an earlier build, left behind when the app ended without a restore, into
/// the protected folder, where it is restored like any other. A file without one usable entry is
/// only removed: nothing could be restored from it. The old file goes either way, or a step back
/// to that build would restore it a second time.
fn take_over(old: &Path, dir: &Path) {
    let Ok(raw) = std::fs::read_to_string(old) else {
        return;
    };
    if entries_of(&raw).is_empty() || write_snapshot(dir, &raw) {
        let _ = std::fs::remove_file(old);
    }
}

/// False when there was nothing to write or the write failed.
fn write_snapshot(dir: &Path, json: &str) -> bool {
    let json = json.trim();
    !json.is_empty() && protected_dir::write_atomic_in(dir, SNAPSHOT_FILE, json.as_bytes()).is_ok()
}

/// `index` is the number Windows gave the adapter. It gives another one after a restart or when the
/// adapter is switched off and on, so an adapter is recognised by `guid`. Builds up to 3.2.0 did not
/// write that one.
#[derive(Serialize, Deserialize, Clone)]
struct DnsEntry {
    #[serde(default)]
    guid: String,
    index: u32,
    family: String,
    mode: String,
    servers: Vec<String>,
}

/// The entries of a snapshot. ConvertTo-Json emits a bare object (not an array) for a single
/// entry, so both are accepted. A corrupt snapshot yields none.
fn entries_of(raw: &str) -> Vec<DnsEntry> {
    serde_json::from_str(raw)
        .or_else(|_| serde_json::from_str::<DnsEntry>(raw).map(|e| vec![e]))
        .unwrap_or_default()
}

fn run_ps(script: &str) -> Result<String, String> {
    let mut cmd = Command::new(crate::commands::updater::powershell_exe_path());
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| e.to_string())?;
    // AUDIT-2026-06-11 #17: previously this returned Ok(stdout) even when PowerShell
    // exited non-zero, so a failed Set-DnsClientServerAddress (absent interface, AV /
    // AppLocker blocking) was indistinguishable from success and restore_system_dns
    // deleted the pre-VPN baseline anyway. Surface the failure so callers can react;
    // callers that genuinely don't care (flush_dns_cache) still discard it explicitly.
    if !out.status.success() {
        return Err(format!(
            "powershell exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// Reads pre-VPN DNS per adapter, skipping our own wintun/tunnel adapter. mode is
// "static" when the registry NameServer is set, else "dhcp". Per address family.
const SNAPSHOT_PS: &str = r#"$r=@()
foreach($f in 'IPv4','IPv6'){ Get-DnsClientServerAddress -AddressFamily $f -EA SilentlyContinue | %{
 $ad=Get-NetAdapter -InterfaceIndex $_.InterfaceIndex -EA SilentlyContinue; if(-not $ad){return}
 if($ad.InterfaceDescription -match 'wintun|trusttunnel'){return}
 $b= if($f -eq 'IPv4'){'Tcpip'}else{'Tcpip6'}
 $ns=(Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Services\$b\Parameters\Interfaces\$($ad.InterfaceGuid)" -Name NameServer -EA SilentlyContinue).NameServer
 $r+=[pscustomobject]@{guid=$ad.InterfaceGuid;index=$_.InterfaceIndex;family=$f;mode= if($ns){'static'}else{'dhcp'};servers=@($_.ServerAddresses)} } }
$r | ConvertTo-Json -Compress"#;

/// The same without PowerShell: the adapters from Windows itself and, per address family, the
/// servers in the registry. An automatic family is kept without its servers: they are the router's
/// and are never restored. `None` when it cannot be read: then PowerShell is asked.
#[cfg(windows)]
fn read_adapters() -> Option<Vec<DnsEntry>> {
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    let mut adapters = crate::net_egress::enumerate_adapters();
    adapters.retain(|a| {
        let what = a.description.to_lowercase();
        let tunnel = what.contains("wintun") || what.contains("trusttunnel");
        a.if_type != IF_TYPE_SOFTWARE_LOOPBACK && !tunnel
    });
    let mut entries = Vec::new();
    for (family, service) in [("IPv4", "Tcpip"), ("IPv6", "Tcpip6")] {
        for adapter in &adapters {
            let index = match family {
                "IPv4" => adapter.index,
                _ => adapter.ipv6_index,
            };
            if index == 0 {
                continue;
            }
            let servers = servers_in_registry(service, &adapter.guid)?;
            entries.push(DnsEntry {
                guid: adapter.guid.clone(),
                index,
                family: family.to_string(),
                mode: if servers.is_empty() { "dhcp" } else { "static" }.to_string(),
                servers,
            });
        }
    }
    (!entries.is_empty()).then_some(entries)
}

#[cfg(not(windows))]
fn read_adapters() -> Option<Vec<DnsEntry>> {
    None
}

/// The value `NameServer` of one adapter: the servers set by hand, none when they are automatic.
#[cfg(windows)]
fn servers_in_registry(service: &str, guid: &str) -> Option<Vec<String>> {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
    let key = format!(r"SYSTEM\CurrentControlSet\Services\{service}\Parameters\Interfaces\{guid}");
    let value = winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(key, KEY_READ)
        .and_then(|key| key.get_value::<String, _>("NameServer"));
    match value {
        Ok(list) => Some(server_list(&list)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    }
}

/// Windows separates the servers with commas, older settings with spaces.
fn server_list(value: &str) -> Vec<String> {
    let servers = value.split([',', ' ']).filter(|s| !s.is_empty());
    servers.map(str::to_string).collect()
}

/// The servers set by hand on one adapter, both families, as addresses: one IPv6 address can be
/// written in many ways.
fn set_by_hand(entries: &[DnsEntry], adapter: &DnsEntry) -> Vec<IpAddr> {
    entries
        .iter()
        .filter(|e| same_adapter(e, adapter) && e.mode == "static")
        .flat_map(|e| &e.servers)
        .filter_map(|server| server.parse().ok())
        .collect()
}

fn same_adapter(a: &DnsEntry, b: &DnsEntry) -> bool {
    !a.guid.is_empty() && a.guid.eq_ignore_ascii_case(&b.guid)
}

/// What has to be put back: every entry of an adapter whose servers are no longer the ones of the
/// snapshot, under the number the adapter has now. `now` is `None` when it could not be read: then
/// everything is put back.
///
/// An adapter that is not there now is none of our business: Windows keeps its servers with it, and
/// the core never wrote to it. A snapshot that waited for its return undid what the user had set
/// since, with the VPN off. The same holds for an entry of a build up to 3.2.0: its core did not
/// touch foreign adapters either.
fn changed_since(snapshot: Vec<DnsEntry>, now: Option<&[DnsEntry]>) -> Vec<DnsEntry> {
    let Some(now) = now else {
        return snapshot;
    };
    let changed = |e: &DnsEntry| set_by_hand(&snapshot, e) != set_by_hand(now, e);
    let back = |e: &DnsEntry| {
        let there = now.iter().find(|n| same_adapter(n, e))?;
        let index = there.index;
        changed(e).then(|| DnsEntry { index, ..e.clone() })
    };
    snapshot.iter().filter_map(back).collect()
}

/// `changed_since` for the text of the snapshot file. A line in the log says when something is put
/// back: the core sets up its own adapter only, so each such line needs a reason (BACKLOG
/// DNS-GUARD-01). It names how many adapters, never their servers.
fn to_put_back(raw: &str, now: Option<&[DnsEntry]>) -> Vec<DnsEntry> {
    let entries = changed_since(entries_of(raw), now);
    if !entries.is_empty() {
        log_app("INFO", &put_back_line(&entries, now.is_some()));
    }
    entries
}

fn put_back_line(entries: &[DnsEntry], compared: bool) -> String {
    let adapters: std::collections::BTreeSet<u32> = entries.iter().map(|e| e.index).collect();
    let why = if compared {
        "their DNS servers have changed since the connect"
    } else {
        "the adapters could not be read"
    };
    format!("[dns-guard] put back: {} adapters, {why}", adapters.len())
}

// PURE + unit-tested: builds the restore PowerShell commands — ONE command per interface.
//
// AUDIT-2026-06-11 #18: the snapshot stores one entry per (interface, address family),
// but Set-DnsClientServerAddress has NO address-family scope: `-ServerAddresses` replaces
// the interface's FULL static server list (both families) and `-ResetServerAddresses`
// resets BOTH families to automatic. The previous shape (one command per entry) made the
// later IPv6 dhcp entry's reset wipe a just-restored static IPv4 list on dual-stack
// adapters (Pi-hole / corporate static-DNS setups). So entries are grouped by
// InterfaceIndex: if ANY family was static, emit a single `-ServerAddresses` with the
// combined static-family server list (the cmdlet accepts mixed families; the family with
// no addresses in the list falls back to automatic, which is exactly what dhcp means);
// `-ResetServerAddresses` only when ALL families for that interface were dhcp. Servers
// snapshotted for a dhcp family are deliberately NOT included — freezing DHCP-provided
// servers as static would corrupt the baseline the other way.
//
// Server addresses are whitelist-filtered (hex/./: only) so a malformed value can never
// inject shell into the command we run.
fn build_restore_commands(entries: &[DnsEntry]) -> Vec<String> {
    // (InterfaceIndex, combined static servers), preserving first-seen interface order
    // (SNAPSHOT_PS emits all IPv4 entries first, then IPv6 — so combined lists are
    // IPv4-then-IPv6, matching the cmdlet's conventional ordering).
    let mut groups: Vec<(u32, Vec<String>)> = Vec::new();
    for e in entries {
        if !groups.iter().any(|(i, _)| *i == e.index) {
            groups.push((e.index, Vec::new()));
        }
        if e.mode != "static" {
            continue;
        }
        let clean = e
            .servers
            .iter()
            .filter(|s| {
                s.chars()
                    .all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':')
            })
            .cloned();
        if let Some((_, servers)) = groups.iter_mut().find(|(i, _)| *i == e.index) {
            servers.extend(clean);
        }
    }
    groups
        .iter()
        .map(|(index, servers)| {
            if servers.is_empty() {
                // All families dhcp (or "static" with no usable servers — must not emit
                // an empty -ServerAddresses): reset the whole interface to automatic.
                format!("Set-DnsClientServerAddress -InterfaceIndex {index} -ResetServerAddresses")
            } else {
                let list = servers
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "Set-DnsClientServerAddress -InterfaceIndex {index} -ServerAddresses {list}"
                )
            }
        })
        .collect()
}

/// Snapshot the current system DNS ONCE, before the first tunnel comes up. Guarded so a
/// reconnect / connect-while-connected can never overwrite the pre-VPN baseline.
pub fn snapshot_system_dns() {
    let Some(dir) = snapshot_dir() else {
        return;
    };
    if dir.join(SNAPSHOT_FILE).exists() {
        return;
    }
    let json = match read_adapters() {
        Some(now) => serde_json::to_string(&now).ok(),
        None => run_ps(SNAPSHOT_PS).ok(),
    };
    if let Some(json) = json {
        write_snapshot(&dir, &json);
    }
}

/// Restore the snapshotted DNS exactly where it has changed (any static family → set combined
/// servers; all dhcp → reset to automatic), let the DNS client settle, then drop the snapshot
/// file — but ONLY when every interface restored cleanly. No-op when no snapshot exists.
pub fn restore_system_dns() {
    let Some(path) = left_behind(first_launch_offer_pending) else {
        return;
    };
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(_) => return,
    };
    // A corrupt/unparseable snapshot yields zero commands and IS deleted below: retrying
    // can never repair it, and keeping it would block future baseline snapshots forever.
    let entries = to_put_back(&raw, read_adapters().as_deref());
    // AUDIT-2026-06-11 #17: the snapshot file is the ONLY copy of the pre-VPN baseline.
    // Previously every restore result was discarded and the file unconditionally deleted,
    // so one failed run (interface temporarily absent — undocked laptop, unplugged USB
    // NIC — or PowerShell blocked by AV) destroyed the baseline permanently. Now we track
    // per-command success and keep the snapshot on any failure so the next teardown or
    // startup sweep retries. Keeping the file is safe: snapshot_system_dns's exists-guard
    // means it can never be overwritten with tunnel-resolver state.
    let mut all_restored = true;
    for cmd in build_restore_commands(&entries) {
        if run_ps(&cmd).is_err() {
            all_restored = false;
        }
    }
    // Best-effort: it must not gate baseline deletion.
    crate::dns_client::settle();
    if all_restored {
        let _ = std::fs::remove_file(&path);
    }
}

/// Marker the merged respawn script prints for a restore command that failed.
const RESPAWN_RESTORE_FAIL: &str = "TT_RESTORE_FAIL";
/// Marker line the merged respawn script prints between the restore and the snapshot output.
const RESPAWN_SNAPSHOT_MARK: &str = "TT_SNAPSHOT";

/// PURE: the one PowerShell script the respawn runs instead of four separate processes (research
/// Q4), in the order the owner's 2026-08-26 UAT rule requires: restore, snapshot, flush. Every
/// restore command is the validated output of `build_restore_commands` (its address whitelist is
/// untouched), wrapped so a failure prints `TT_RESTORE_FAIL` instead of ending the script. The
/// trailing flush is best-effort, so the script ends with `exit 0`: the markers and the snapshot
/// output carry the outcome, never the exit code of the last cmdlet.
fn build_respawn_dns_script(restore_cmds: &[String]) -> String {
    let mut script = String::new();
    for cmd in restore_cmds {
        script.push_str(&format!(
            "try {{ {cmd} -ErrorAction Stop }} catch {{ '{RESPAWN_RESTORE_FAIL}' }}\n"
        ));
    }
    script.push_str("Clear-DnsClientCache -ErrorAction SilentlyContinue\n");
    script.push_str(&format!("'{RESPAWN_SNAPSHOT_MARK}'\n"));
    script.push_str(SNAPSHOT_PS);
    script.push_str("\nClear-DnsClientCache -ErrorAction SilentlyContinue\nexit 0");
    script
}

/// PURE: split the output of the respawn script into «did every restore command succeed» and the
/// snapshot text after the marker line (`None` when the marker never came, so no snapshot was
/// read). A failure marker counts only before the snapshot marker.
fn parse_respawn_dns_output(out: &str) -> (bool, Option<String>) {
    let mut restore_ok = true;
    let mut snapshot: Option<String> = None;
    for line in out.lines() {
        match snapshot.as_mut() {
            Some(text) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(line);
            }
            None => {
                let line = line.trim();
                if line == RESPAWN_SNAPSHOT_MARK {
                    snapshot = Some(String::new());
                } else if line == RESPAWN_RESTORE_FAIL {
                    restore_ok = false;
                }
            }
        }
    }
    (restore_ok, snapshot.map(|text| text.trim().to_string()))
}

/// The respawn's three DNS steps: restore the old snapshot (when there is one), re-take the
/// baseline, flush the resolver cache. PowerShell runs, in ONE process, only when something has to
/// be put back or the adapters could not be read. The same file rules as running
/// `restore_system_dns`, `snapshot_system_dns` and `flush_dns_cache` in a row: the old snapshot is
/// removed only when every restore command succeeded, and a new one is written only when no
/// snapshot file remains (so a failed restore is never overwritten with tunnel-resolver state). A
/// run that fails as a whole changes nothing. Blocking: the async caller uses `spawn_blocking`.
pub fn restore_snapshot_flush() {
    let dir = snapshot_dir();
    let path = dir.as_ref().map(|dir| dir.join(SNAPSHOT_FILE));
    let old = path.as_ref().map(std::fs::read_to_string);
    let now = read_adapters();
    let (had_snapshot, entries) = match old {
        // As in `restore_system_dns`, a corrupt file yields no commands and is deleted below.
        Some(Ok(raw)) => (true, to_put_back(&raw, now.as_deref())),
        _ => (false, Vec::new()),
    };
    let (restore_ok, snapshot) = match now {
        Some(now) if entries.is_empty() => (true, serde_json::to_string(&now).ok()),
        _ => {
            let script = build_respawn_dns_script(&build_restore_commands(&entries));
            let Ok(out) = run_ps(&script) else {
                return;
            };
            parse_respawn_dns_output(&out)
        }
    };
    crate::dns_client::settle();
    let (Some(dir), Some(path)) = (dir, path) else {
        return;
    };
    if had_snapshot && restore_ok {
        let _ = std::fs::remove_file(&path);
    }
    if !path.exists() {
        if let Some(json) = snapshot {
            write_snapshot(&dir, &json);
        }
    }
}

/// Flush the OS resolver cache. Called on connect so an app that cached a pre-tunnel /
/// stale resolution re-resolves cleanly through the new tunnel.
pub fn flush_dns_cache() {
    crate::dns_client::flush_cache();
}

/// Whether a snapshot found at a start is one that nobody else will restore. The other instances
/// are asked for only when there is a snapshot, so an ordinary start reads no process list.
fn sweep_is_due(snapshot: bool, other_alive: impl FnOnce() -> bool) -> bool {
    snapshot && !other_alive()
}

/// Startup crash-sweep: a snapshot surviving across launches means the previous session
/// hard-died without restoring DNS — the system is still on the dead tunnel resolver.
/// Restore it now (mirrors kill_stale_sidecar's leftover-cleanup role).
///
/// Run once more when the first-launch offer is answered: until then the old place is not looked at
/// ([`left_behind`]), and it must not stay open to a file planted there later.
///
/// Not beside another instance of the app in this session (D-31): the snapshot is then its own, and
/// it restores in its exit. Skipping is safe: `snapshot_system_dns` never overwrites an existing
/// file, and a file that is left waits for the next start.
pub fn sweep_stale_dns_on_startup() {
    let snapshot = left_behind(first_launch_offer_pending).is_some();
    if sweep_is_due(snapshot, crate::processes::another_instance_alive) {
        restore_system_dns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: u32, family: &str, mode: &str, servers: &[&str]) -> DnsEntry {
        DnsEntry {
            guid: format!("{{0000{index:04}-0000-0000-0000-000000000000}}"),
            index,
            family: family.into(),
            mode: mode.into(),
            servers: servers.iter().map(|s| s.to_string()).collect(),
        }
    }

    // What has changed is put back, and nothing else.

    /// The adapters that would be set again, with everything the command needs for them.
    fn put_back(snapshot: &[DnsEntry], now: &[DnsEntry]) -> Vec<(u32, String)> {
        changed_since(snapshot.to_vec(), Some(now))
            .iter()
            .map(|e| (e.index, e.family.clone()))
            .collect()
    }

    #[test]
    fn nothing_is_put_back_while_the_adapters_are_as_the_snapshot_has_them() {
        let automatic = entry(12, "IPv4", "dhcp", &["192.0.2.1"]);
        // The router has handed out another server since: that is none of our business.
        let after = entry(12, "IPv4", "dhcp", &["192.0.2.9"]);
        assert!(put_back(std::slice::from_ref(&automatic), &[after]).is_empty());
        let without = entry(12, "IPv4", "dhcp", &[]);
        assert!(put_back(std::slice::from_ref(&automatic), &[without]).is_empty());

        let by_hand = [
            entry(12, "IPv4", "static", &["192.0.2.53", "192.0.2.54"]),
            entry(12, "IPv6", "static", &["2001:DB8:0:0::1"]),
            automatic,
        ];
        let same = [
            entry(12, "IPv4", "static", &["192.0.2.53", "192.0.2.54"]),
            entry(12, "IPv6", "static", &["2001:db8::1"]),
        ];
        assert!(put_back(&by_hand, &same).is_empty(), "another spelling");
        // An adapter that came later was never in the snapshot.
        let new = entry(30, "IPv4", "static", &["192.0.2.77"]);
        assert!(put_back(&by_hand, &[&same[..], &[new]].concat()).is_empty());
    }

    #[test]
    fn a_changed_adapter_is_put_back_with_both_of_its_families_and_no_other() {
        let snapshot = [
            entry(12, "IPv4", "static", &["192.0.2.53"]),
            entry(7, "IPv4", "dhcp", &[]),
            entry(12, "IPv6", "static", &["2001:db8::1"]),
            entry(7, "IPv6", "dhcp", &[]),
        ];
        let now = |v4: &[&str], v6: &[&str], other: &str| {
            vec![
                entry(12, "IPv4", "static", v4),
                entry(12, "IPv6", "static", v6),
                entry(7, "IPv4", other, &["192.0.2.99"]),
            ]
        };
        let both = [(12, "IPv4".to_string()), (12, "IPv6".to_string())];
        // One command sets the whole list, so the family that did not change goes with it.
        let one = now(&["192.0.2.53"], &["2001:db8::2"], "dhcp");
        assert_eq!(put_back(&snapshot, &one), both);
        let gone = now(&[], &["2001:db8::1"], "dhcp");
        assert_eq!(put_back(&snapshot, &gone), both);
        // Somebody set servers on the automatic one.
        let other = now(&["192.0.2.53"], &["2001:db8::1"], "static");
        let seven = [(7, "IPv4".to_string()), (7, "IPv6".to_string())];
        assert_eq!(put_back(&snapshot, &other), seven);
        // The order says which server is asked first.
        let two = [entry(12, "IPv4", "static", &["192.0.2.53", "192.0.2.54"])];
        let turned = [entry(12, "IPv4", "static", &["192.0.2.54", "192.0.2.53"])];
        assert_eq!(put_back(&two, &turned).len(), 1);
    }

    /// A cable that was pulled during the session: the snapshot used to wait for the adapter and
    /// undid, at the next start, what the user had set on it with the VPN off.
    #[test]
    fn an_adapter_that_has_gone_is_left_alone() {
        let there = [entry(7, "IPv4", "dhcp", &[])];
        let automatic = [entry(12, "IPv4", "dhcp", &["192.0.2.1"])];
        assert!(put_back(&automatic, &there).is_empty());
        let by_hand = [entry(12, "IPv4", "static", &["192.0.2.53"])];
        assert!(put_back(&by_hand, &there).is_empty());
    }

    #[test]
    fn an_adapter_is_found_by_its_identity_and_set_under_its_number_of_today() {
        let wifi = entry(12, "IPv4", "static", &["192.0.2.53"]);
        // After a restart another adapter has the number, and the old one has a new number.
        let cable = DnsEntry {
            index: 12,
            ..entry(7, "IPv4", "static", &["192.0.2.99"])
        };
        let moved = DnsEntry {
            guid: wifi.guid.to_uppercase(),
            index: 20,
            ..entry(12, "IPv4", "static", &["192.0.2.53"])
        };
        let snapshot = std::slice::from_ref(&wifi);
        assert!(put_back(snapshot, &[cable.clone(), moved.clone()]).is_empty());
        let changed = DnsEntry {
            servers: vec!["192.0.2.77".into()],
            ..moved
        };
        assert_eq!(
            put_back(snapshot, &[cable.clone(), changed]),
            [(20, "IPv4".to_string())]
        );
        // Nobody knows which adapter an entry without an identity means.
        let old = DnsEntry {
            guid: String::new(),
            ..wifi
        };
        assert!(put_back(&[old], &[cable]).is_empty());
    }

    #[test]
    fn when_the_adapters_cannot_be_read_everything_is_put_back_as_before() {
        let snapshot = vec![
            entry(12, "IPv4", "static", &["192.0.2.53"]),
            entry(7, "IPv4", "dhcp", &[]),
        ];
        assert_eq!(changed_since(snapshot, None).len(), 2);
        // Each door has the way through PowerShell for that case.
        let source = include_str!("./dns_guard.rs").replace("\r\n", "\n");
        for (door, way) in [
            (
                "pub fn snapshot_system_dns()",
                "None => run_ps(SNAPSHOT_PS)",
            ),
            ("pub fn restore_system_dns()", "read_adapters().as_deref()"),
            ("pub fn restore_snapshot_flush()", "run_ps(&script)"),
        ] {
            let body = source.split(door).nth(1).expect("the door");
            let body = body.split("\n}\n").next().expect("its end");
            assert!(body.contains(way), "{door}");
        }
    }

    #[test]
    fn the_log_says_how_many_adapters_are_put_back_and_no_server() {
        let entries = [
            entry(12, "IPv4", "static", &["192.0.2.53"]),
            entry(12, "IPv6", "dhcp", &[]),
            entry(7, "IPv4", "dhcp", &[]),
        ];
        assert_eq!(
            put_back_line(&entries, true),
            "[dns-guard] put back: 2 adapters, their DNS servers have changed since the connect"
        );
        assert!(put_back_line(&entries, false).ends_with("the adapters could not be read"));
    }

    #[test]
    fn the_servers_of_the_registry_are_separated_by_commas_or_spaces() {
        let two = ["192.0.2.53", "192.0.2.54"];
        assert_eq!(server_list("192.0.2.53,192.0.2.54"), two);
        assert_eq!(server_list(" 192.0.2.53 192.0.2.54 "), two);
        assert!(server_list("").is_empty());
    }

    /// Reads only.
    #[cfg(windows)]
    #[test]
    fn the_adapters_of_this_pc_can_be_read_and_say_the_same_twice() {
        let now = read_adapters().expect("a PC has a network adapter");
        assert!(now.iter().all(|e| e.index != 0));
        assert!(now
            .iter()
            .all(|e| (e.mode == "static") != e.servers.is_empty()));
        assert!(changed_since(now.clone(), read_adapters().as_deref()).is_empty());
        let kept = entries_of(&serde_json::to_string(&now).expect("json"));
        assert_eq!(kept.len(), now.len(), "the file is read back as it was");
    }

    /// By hand, it takes seconds: `cargo test --lib -- --ignored powershell_says_the_same`.
    #[cfg(windows)]
    #[test]
    #[ignore = "starts PowerShell; reads only"]
    fn powershell_says_the_same() {
        let old = entries_of(&run_ps(SNAPSHOT_PS).expect("PowerShell"));
        let now = read_adapters().expect("the adapters");
        assert!(!old.is_empty());
        for e in &old {
            let same = |n: &&DnsEntry| n.index == e.index && n.family == e.family;
            // PowerShell also names a family that is switched off on the adapter, as automatic.
            let mode = now.iter().find(same).map_or("dhcp", |n| &n.mode);
            assert_eq!(mode, e.mode, "adapter {} {}", e.index, e.family);
        }
        assert!(changed_since(old.clone(), Some(&now)).is_empty());
        assert!(changed_since(now, Some(&old)).is_empty());
    }

    // SEC-LINK-01: the snapshot lies in the protected tree.

    const ONE_ENTRY: &str =
        r#"{"index":12,"family":"IPv4","mode":"static","servers":["192.0.2.53"]}"#;

    /// What lies in `dir` under the name of the snapshot.
    fn kept(dir: &Path) -> Option<String> {
        std::fs::read_to_string(dir.join(SNAPSHOT_FILE)).ok()
    }

    #[test]
    fn a_snapshot_is_read_as_a_list_and_as_a_single_entry() {
        assert_eq!(entries_of(ONE_ENTRY).len(), 1);
        assert_eq!(
            entries_of(&format!("[{ONE_ENTRY},{ONE_ENTRY}]")).len(),
            2,
            "two families of one adapter"
        );
        assert!(entries_of("{ not json").is_empty());
        assert!(entries_of("").is_empty());
    }

    /// The only test that uses the shared test folder of this account.
    #[test]
    fn the_old_snapshot_is_taken_over_once_and_a_later_one_is_never_read() {
        let old = user_data_dir().join(SNAPSHOT_FILE);
        if let Ok(dir) = protected_dir::dns_dir_path() {
            let _ = std::fs::remove_dir_all(dir);
        }
        std::fs::write(&old, ONE_ENTRY).expect("the file of an earlier build");

        assert_eq!(left_behind(|| true), None, "the offer can bring another");
        assert!(protected_dir::dns_dir_path().is_ok_and(|dir| !dir.exists()));
        assert!(old.exists());

        let dir = snapshot_dir().expect("the protected folder");
        assert_eq!(Some(&dir), protected_dir::dns_dir_path().ok().as_ref());
        assert_eq!(kept(&dir).as_deref(), Some(ONE_ENTRY));
        assert!(!old.exists(), "a step back must not restore it again");
        let waits = Some(dir.join(SNAPSHOT_FILE));
        assert_eq!(left_behind(|| false), waits);
        assert_eq!(left_behind(|| true), waits, "a connect left it");

        std::fs::remove_file(dir.join(SNAPSHOT_FILE)).expect("restored");
        std::fs::write(&old, ONE_ENTRY).expect("a planted file");
        assert_eq!(snapshot_dir().as_ref(), Some(&dir));
        assert_eq!(kept(&dir), None);
        assert_eq!(left_behind(|| false), None);
        assert!(old.exists(), "neither read nor removed");
        let _ = std::fs::remove_file(&old);
    }

    #[test]
    fn an_old_file_without_a_usable_entry_is_only_removed() {
        let place = std::env::temp_dir().join(format!("tt-dns-takeover-{}", std::process::id()));
        std::fs::create_dir_all(&place).expect("folder");
        let old = place.join("old.json");
        for useless in ["", "[]", "{ not json", r#"{"index":"twelve"}"#] {
            std::fs::write(&old, useless).expect("fixture");
            take_over(&old, &place);
            assert!(!old.exists(), "{useless}");
            assert_eq!(kept(&place), None, "{useless}");
        }
        // Nothing there: nothing happens.
        take_over(&old, &place);
        assert_eq!(kept(&place), None);
        // A failed write keeps the only copy.
        std::fs::write(&old, ONE_ENTRY).expect("fixture");
        take_over(&old, &place.join("missing"));
        assert!(old.exists());
        let _ = std::fs::remove_dir_all(&place);
    }

    #[test]
    fn no_plain_write_is_left_for_the_snapshot() {
        let source = include_str!("dns_guard.rs");
        let code = source.split("#[cfg(test)]").next().expect("the code");
        assert!(!code.contains("fs::write("));
        assert_eq!(
            code.matches("user_data_dir()").count(),
            1,
            "only the take-over looks at the old place"
        );
    }

    #[test]
    fn static_sets_exact_servers() {
        let cmds = build_restore_commands(&[entry(12, "IPv4", "static", &["1.1.1.1", "8.8.8.8"])]);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-InterfaceIndex 12"));
        assert!(cmds[0].contains("-ServerAddresses '1.1.1.1','8.8.8.8'"));
        assert!(!cmds[0].contains("-ResetServerAddresses"));
    }

    #[test]
    fn dhcp_resets_to_automatic() {
        let cmds = build_restore_commands(&[entry(12, "IPv4", "dhcp", &[])]);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-ResetServerAddresses"));
        assert!(!cmds[0].contains("-ServerAddresses '"));
    }

    #[test]
    fn static_but_no_servers_falls_back_to_reset() {
        // A "static" mode with no captured servers must not emit an empty -ServerAddresses.
        let cmds = build_restore_commands(&[entry(12, "IPv4", "static", &[])]);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-ResetServerAddresses"));
    }

    #[test]
    fn injection_chars_are_filtered_out() {
        let cmds = build_restore_commands(&[entry(12, "IPv4", "static", &["1.1.1.1'; rm -rf /"])]);
        assert_eq!(cmds.len(), 1);
        assert!(!cmds[0].contains("rm"));
        assert!(!cmds[0].contains(';'));
    }

    // AUDIT-2026-06-11 #18: the four dual-stack interleavings. The per-entry shape used
    // to emit two commands for one interface, where the second (IPv6) clobbered the
    // first because Set-DnsClientServerAddress has no address-family scope.

    #[test]
    fn static_v4_plus_dhcp_v6_keeps_static_v4() {
        let cmds = build_restore_commands(&[
            entry(12, "IPv4", "static", &["192.168.1.5"]),
            entry(12, "IPv6", "dhcp", &["fe80::1"]),
        ]);
        // ONE command for the interface: static v4 wins; the dhcp v6 reset must NOT run
        // (it would wipe the just-restored static IPv4 — the original #18 bug).
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-ServerAddresses '192.168.1.5'"));
        assert!(!cmds[0].contains("-ResetServerAddresses"));
        // DHCP-provided v6 servers must not be frozen as static.
        assert!(!cmds[0].contains("fe80::1"));
    }

    #[test]
    fn dhcp_v4_plus_static_v6_keeps_static_v6() {
        let cmds = build_restore_commands(&[
            entry(12, "IPv4", "dhcp", &["10.0.0.1"]),
            entry(12, "IPv6", "static", &["2606:4700:4700::1111"]),
        ]);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-ServerAddresses '2606:4700:4700::1111'"));
        assert!(!cmds[0].contains("-ResetServerAddresses"));
        // DHCP-provided v4 servers must not be frozen as static.
        assert!(!cmds[0].contains("10.0.0.1"));
    }

    #[test]
    fn all_dhcp_emits_single_reset() {
        let cmds = build_restore_commands(&[
            entry(12, "IPv4", "dhcp", &["10.0.0.1"]),
            entry(12, "IPv6", "dhcp", &["fe80::1"]),
        ]);
        // Both families automatic → exactly one reset, not one per family.
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-InterfaceIndex 12"));
        assert!(cmds[0].contains("-ResetServerAddresses"));
    }

    #[test]
    fn all_static_combines_both_families_in_one_command() {
        let cmds = build_restore_commands(&[
            entry(12, "IPv4", "static", &["1.1.1.1"]),
            entry(12, "IPv6", "static", &["2606:4700:4700::1111"]),
        ]);
        // Mixed-family list in ONE -ServerAddresses (the cmdlet accepts it); two separate
        // commands would each erase the other family's static list.
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains("-ServerAddresses '1.1.1.1','2606:4700:4700::1111'"));
        assert!(!cmds[0].contains("-ResetServerAddresses"));
    }

    // 37.2-10 research Q4: the merged respawn script.

    #[test]
    fn the_respawn_script_keeps_the_order_restore_snapshot_flush() {
        let cmds = vec![
            "Set-DnsClientServerAddress -InterfaceIndex 12 -ServerAddresses '1.1.1.1'".to_string(),
            "Set-DnsClientServerAddress -InterfaceIndex 7 -ResetServerAddresses".to_string(),
        ];
        let script = build_respawn_dns_script(&cmds);
        let first = script.find(&cmds[0]).expect("first restore command");
        let second = script.find(&cmds[1]).expect("second restore command");
        let flush = script.find("Clear-DnsClientCache").expect("first flush");
        let mark = script.find("TT_SNAPSHOT").expect("snapshot marker");
        let snap = script.find(SNAPSHOT_PS).expect("the snapshot script");
        let last_flush = script.rfind("Clear-DnsClientCache").expect("final flush");
        assert!(
            first < second && second < flush && flush < mark && mark < snap && snap < last_flush
        );
        assert_eq!(
            script.matches("TT_RESTORE_FAIL").count(),
            2,
            "every restore command is wrapped so a failure prints the marker"
        );
        assert!(script.contains("-ErrorAction Stop"));
    }

    #[test]
    fn the_respawn_script_without_a_snapshot_file_only_snapshots_and_flushes() {
        let script = build_respawn_dns_script(&[]);
        assert!(!script.contains("TT_RESTORE_FAIL"));
        assert!(script.contains(SNAPSHOT_PS));
        assert!(script.trim_end().ends_with("exit 0"));
    }

    #[test]
    fn the_respawn_output_parser_reads_the_failure_marker_and_the_snapshot() {
        assert_eq!(
            parse_respawn_dns_output("TT_RESTORE_FAIL\nTT_SNAPSHOT\n[json]"),
            (false, Some("[json]".to_string()))
        );
        assert_eq!(
            parse_respawn_dns_output("TT_SNAPSHOT\r\n[{\"index\":1}]\r\n"),
            (true, Some("[{\"index\":1}]".to_string()))
        );
        assert_eq!(parse_respawn_dns_output(""), (true, None));
        assert_eq!(
            parse_respawn_dns_output("TT_RESTORE_FAIL\n"),
            (false, None),
            "no snapshot marker: nothing was read"
        );
        assert_eq!(
            parse_respawn_dns_output("TT_SNAPSHOT\n"),
            (true, Some(String::new()))
        );
        // A failure marker AFTER the snapshot marker is snapshot text, not a failed restore.
        assert_eq!(
            parse_respawn_dns_output("TT_SNAPSHOT\nTT_RESTORE_FAIL"),
            (true, Some("TT_RESTORE_FAIL".to_string()))
        );
    }

    #[test]
    fn the_respawn_script_runs_only_validated_restore_commands() {
        let cmds = build_restore_commands(&[entry(12, "IPv4", "static", &["1.1.1.1'; rm -rf /"])]);
        let script = build_respawn_dns_script(&cmds);
        assert!(!script.contains("rm -rf"));
        let source = include_str!("./dns_guard.rs");
        let function = source
            .split("fn restore_snapshot_flush()")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("restore_snapshot_flush moved");
        assert!(function.contains("build_restore_commands("));
        assert!(function.contains("run_ps("));
    }

    #[test]
    fn interfaces_are_grouped_independently() {
        let cmds = build_restore_commands(&[
            entry(12, "IPv4", "static", &["192.168.1.5"]),
            entry(7, "IPv4", "dhcp", &[]),
            entry(12, "IPv6", "dhcp", &[]),
            entry(7, "IPv6", "dhcp", &[]),
        ]);
        // One command per interface, first-seen order: 12 (static wins), then 7 (reset).
        assert_eq!(cmds.len(), 2);
        assert!(cmds[0].contains("-InterfaceIndex 12"));
        assert!(cmds[0].contains("-ServerAddresses '192.168.1.5'"));
        assert!(cmds[1].contains("-InterfaceIndex 7"));
        assert!(cmds[1].contains("-ResetServerAddresses"));
    }

    #[test]
    fn the_dns_sweep_is_left_to_a_living_instance() {
        let never = || -> bool { panic!("without a snapshot the processes are not read") };
        assert!(!sweep_is_due(false, never));
        assert!(!sweep_is_due(false, never));
        assert!(!sweep_is_due(true, || true), "the living one restores");
        assert!(sweep_is_due(true, || false), "a crash left it");
        // The start asks exactly that. It cannot run here: it would restore the DNS of this PC.
        let source = include_str!("./dns_guard.rs").replace("\r\n", "\n");
        let body = source
            .split("pub fn sweep_stale_dns_on_startup() {")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the sweep of the start");
        let code: String = body.split_whitespace().collect();
        assert_eq!(
            code,
            "letsnapshot=left_behind(first_launch_offer_pending).is_some();\
             ifsweep_is_due(snapshot,crate::processes::another_instance_alive)\
             {restore_system_dns();}"
        );
    }
}
