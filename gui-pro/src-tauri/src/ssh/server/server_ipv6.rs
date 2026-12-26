use super::super::*;
use super::server_camouflage::{
    acquire_site_lock, as_root, build_vpn_toml_read, endpoint_is_active, SiteLockGuard,
};
use super::server_config::{
    refuse_while_site_change_pending, restart_endpoint, update_listen_address_in_toml,
    write_vpn_toml_file,
};
use russh::client;
use std::net::Ipv6Addr;

// ═══════════════════════════════════════════════════════════════
//   IPv6 detection (Phase 40, CONN-11, D-23 / D-23a / D-24)
//   Read-only: every command below only reads. The answer to the
//   frontend carries a state word, never the address (D-29).
// ═══════════════════════════════════════════════════════════════

/// Public resolver used only as a route-lookup target: `ip -6 route get` asks the kernel which
/// source address it would pick and sends no packet.
pub(crate) const IPV6_ROUTE_PROBE_TARGET: &str = "2606:4700:4700::1111";

/// What the server's firewall does with IPv6 (D-24). `UfwV6Off` is the only unusable family:
/// ufw is active and `/etc/default/ufw` has `IPV6=no`, so an unqualified allow rule never gets
/// its IPv6 twin and the endpoint would be unreachable over IPv6 (RESEARCH A3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ipv6Firewall {
    UfwV6On,
    UfwV6Off,
    Ip6tablesRestrictive,
    Open,
}

/// Everything the probe learned about one server. `address` stays on the Rust side; only
/// `ipv6_state` leaves it.
#[derive(Debug, Clone)]
pub(crate) struct Ipv6Probe {
    pub address: Option<Ipv6Addr>,
    pub firewall: Ipv6Firewall,
    pub listener_dual_stack: bool,
    pub port: u16,
    /// True when `vpn.toml` has no `listen_address` or it equals `0.0.0.0:<port>`, so the panel
    /// never offers to replace an admin's own listen address.
    pub listen_is_default: bool,
    /// True when both tagged `trusttunnel-managed` ip6tables rules for `port` exist. Only read
    /// while the INPUT policy is restrictive; otherwise false and irrelevant (F2).
    pub ip6_open: bool,
}

/// The Tauri answer. One field on purpose: the address must never reach the webview (D-29).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ipv6Status {
    pub state: &'static str,
}

/// Build the read-only address probe. Prints one global unicast source address, or `NO6`.
///
/// `NO6` when the kernel has IPv6 off (`/proc/net/if_inet6` unreadable or `disable_ipv6` not 0)
/// or `ip` is missing (RESEARCH A4: such a server fails closed to IPv4-only). The address is the
/// ` src ` of the kernel's own route lookup, kept only if `ip -6 -o addr show scope global` lists
/// it without `temporary`, `deprecated` or `tentative` (a privacy address would change). The
/// lookup target is a constant, never server text.
pub(crate) fn build_ipv6_probe_script(sudo: &str) -> String {
    format!(
        "if [ ! -r /proc/net/if_inet6 ] || [ \"$(cat /proc/sys/net/ipv6/conf/all/disable_ipv6 2>/dev/null)\" != 0 ] || ! command -v ip >/dev/null 2>&1; then echo NO6; exit 0; fi; \
         tt_src=$({sudo}ip -6 route get {IPV6_ROUTE_PROBE_TARGET} 2>/dev/null | head -n 1 | sed -n 's/.* src \\([0-9a-fA-F:]*\\).*/\\1/p'); \
         if [ -n \"$tt_src\" ] && {sudo}ip -6 -o addr show scope global 2>/dev/null | grep -F \" $tt_src/\" | grep -viE 'temporary|deprecated|tentative' | grep -q .; then echo \"$tt_src\"; else echo NO6; fi"
    )
}

/// Parse the probe output into a usable global unicast address, whitelist-first (SAFETY-01,
/// T-40-60): first non-empty line, must parse as `Ipv6Addr`, must sit in the global unicast
/// block (first three bits 001) and outside the documentation ranges 2001:db8::/32 and the
/// 20-bit block that starts with 3fff. Link-local, unique-local, loopback, unspecified,
/// multicast and IPv4-mapped values all fall outside that block. Anything else is None.
pub(crate) fn parse_ipv6_probe(output: &str) -> Option<std::net::Ipv6Addr> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let addr: Ipv6Addr = line.parse().ok()?;
    let seg = addr.segments();
    if seg[0] & 0xe000 != 0x2000 {
        return None;
    }
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return None;
    }
    if seg[0] == 0x3fff && seg[1] & 0xf000 == 0 {
        return None;
    }
    Some(addr)
}

/// True when the server has a usable address and its firewall does not drop the IPv6 twin.
pub(crate) fn ipv6_usable(p: &Ipv6Probe) -> bool {
    p.address.is_some() && p.firewall != Ipv6Firewall::UfwV6Off
}

/// True when the server's firewall lets IPv6 reach the endpoint port right now: usable, and
/// under a restrictive ip6tables policy the app's own tagged rule for the port exists. That rule
/// is a runtime rule (`ip6tables -I`, never saved), so a reboot that restores the saved policy
/// drops it while the listener stays dual-stack (F2).
pub(crate) fn ipv6_reachable(p: &Ipv6Probe) -> bool {
    ipv6_usable(p) && (p.firewall != Ipv6Firewall::Ip6tablesRestrictive || p.ip6_open)
}

/// The address a client config export may advertise: only when IPv6 is reachable AND the endpoint
/// already listens dual-stack. An address the endpoint does not listen on, or the firewall drops,
/// would break clients.
pub(crate) fn export_ipv6_for(p: &Ipv6Probe) -> Option<Ipv6Addr> {
    if ipv6_reachable(p) && p.listener_dual_stack {
        p.address
    } else {
        None
    }
}

/// `unavailable` (stay quiet), `offer` (usable, endpoint IPv4-only on the default listen address,
/// or dual-stack behind a restrictive ip6tables policy whose tagged rule is missing) or `on`
/// (dual-stack listener the firewall lets through). An admin's own listen address is never
/// offered a replacement.
pub(crate) fn ipv6_state(p: &Ipv6Probe) -> &'static str {
    if !ipv6_usable(p) {
        "unavailable"
    } else if p.listener_dual_stack {
        if ipv6_reachable(p) {
            "on"
        } else {
            "offer"
        }
    } else if p.listen_is_default {
        "offer"
    } else {
        "unavailable"
    }
}

/// Map a probe result to the answer. Any error reads `unavailable`: a server that cannot be
/// probed is treated as IPv4-only and nothing reaches the user (D-23a, Edge CONN-11).
pub(crate) fn status_from_probe(result: Result<Ipv6Probe, String>) -> Ipv6Status {
    match result {
        Ok(p) => Ipv6Status {
            state: ipv6_state(&p),
        },
        Err(_) => Ipv6Status {
            state: "unavailable",
        },
    }
}

/// Build the read-only firewall probe (D-24). Prints `UFW_ACTIVE` plus the first `^IPV6=` line of
/// `/etc/default/ufw` when `ufw status` reports the whole word `active`, else `UFW_INACTIVE` plus
/// the `-P INPUT ...` policy line of `ip6tables -S INPUT` (when `ip6tables` exists).
///
/// Read-only on purpose: no `ufw reload`, no write to `/etc/default/ufw`, no rule change. The
/// admin's own firewall setup is theirs; the switch plans open the port by a tagged rule instead.
/// `grep -qiw active` matches the whole word, so the status `inactive` never matches.
pub(crate) fn build_ipv6_firewall_read(sudo: &str) -> String {
    format!(
        "if command -v ufw >/dev/null 2>&1 && LANGUAGE=C {sudo}ufw status 2>/dev/null | head -n 1 | grep -qiw active; then \
         echo UFW_ACTIVE; {sudo}grep -m1 '^IPV6=' /etc/default/ufw 2>/dev/null; \
         else echo UFW_INACTIVE; \
         if command -v ip6tables >/dev/null 2>&1; then {sudo}ip6tables -S INPUT 2>/dev/null | grep -m1 '^-P INPUT'; fi; \
         fi; true"
    )
}

/// Parse the firewall read. While ufw is active it owns the policy: `IPV6=yes` (any case) is
/// `UfwV6On`, `IPV6=no` or a missing line is `UfwV6Off` (RESEARCH A3: a missing line is treated as
/// off, so an unqualified allow rule gets no IPv6 twin). With ufw inactive, an `ip6tables` INPUT
/// policy of DROP or REJECT is `Ip6tablesRestrictive`; anything else, including empty or garbage
/// text, is `Open`.
pub(crate) fn parse_ipv6_firewall(output: &str) -> Ipv6Firewall {
    let lines: Vec<&str> = output.lines().map(str::trim).collect();
    if lines.contains(&"UFW_ACTIVE") {
        let on = lines
            .iter()
            .find_map(|l| l.strip_prefix("IPV6="))
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("yes"));
        return if on {
            Ipv6Firewall::UfwV6On
        } else {
            Ipv6Firewall::UfwV6Off
        };
    }
    if lines
        .iter()
        .any(|l| *l == "-P INPUT DROP" || *l == "-P INPUT REJECT")
    {
        Ipv6Firewall::Ip6tablesRestrictive
    } else {
        Ipv6Firewall::Open
    }
}

/// Build the listener read. Under `-6` an IPv4-only `0.0.0.0` socket is not listed at all, so a
/// row on the any-address means the endpoint is dual-stack. Read-only; never fails the probe.
pub(crate) fn build_listener_read(sudo: &str) -> String {
    format!("{sudo}ss -6 -tuln 2>/dev/null || true")
}

/// True only when one `tcp` row and one `udp` row both have the local column exactly `*:PORT`,
/// `[::]:PORT` or `:::PORT`. Columns with `-t -u` together: `Netid State Recv-Q Send-Q Local Peer`.
/// Current iproute2 prints a dual-stack socket as `*:PORT`; older builds print `[::]:PORT` or
/// `:::PORT`. Exact equality keeps `*:4433` from matching port 443, and a header row never
/// matches because its first column is not a protocol.
pub(crate) fn parse_listener_check(output: &str, port: u16) -> bool {
    let wanted = [
        format!("*:{port}"),
        format!("[::]:{port}"),
        format!(":::{port}"),
    ];
    let (mut tcp, mut udp) = (false, false);
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 || !wanted.iter().any(|w| w == cols[4]) {
            continue;
        }
        match cols[0] {
            "tcp" => tcp = true,
            "udp" => udp = true,
            _ => {}
        }
    }
    tcp && udp
}

/// Build the `listen_address` read of the endpoint config. Prints nothing when the file or the
/// key is absent (the endpoint then listens on its default `0.0.0.0:443`). Same grep the client
/// exports use, so both agree on what the endpoint listens on.
pub(crate) fn build_listen_address_read(sudo: &str) -> String {
    format!(
        r#"{sudo}grep -oP 'listen_address\s*=\s*"\K[^"]+' {ENDPOINT_CONFIG} 2>/dev/null || true"#
    )
}

/// Parse the listen-address read into `(port, listen_is_default)`, whitelist-first (SAFETY-01,
/// T-40-60). Empty text is the default `(443, true)`. Otherwise the text must be a valid socket
/// address with a port of 1..=65535; `listen_is_default` is true only for exactly
/// `0.0.0.0:<port>`. Anything else (a second line, shell text, a bad port) is None.
pub(crate) fn parse_listen_setting(raw: &str) -> Option<(u16, bool)> {
    let text = raw.trim();
    if text.is_empty() {
        return Some((443, true));
    }
    crate::ssh::sanitize::validate_listen_address(text).ok()?;
    let port = crate::ssh::sanitize::validate_export_port(text).ok()?;
    Some((port, text == format!("0.0.0.0:{port}")))
}

/// Build the IPv6 firewall opening for the endpoint port (tcp and udp), used by the wizard and
/// the panel switch (wave 17). Each rule is tagged `trusttunnel-managed`, exactly like the
/// iptables rules in `deploy.rs`, so uninstall can remove it by ownership and never touches an
/// admin's own rule. The `-C` guard carries the same tag, so re-running never grows the chain.
/// Prints `IP6_OPEN_OK` only when both `-C` re-checks pass afterwards. The port is a `u16`, never
/// text. It never touches ufw, SSH rules or existing rules.
pub(crate) fn build_ip6tables_open(sudo: &str, port: u16) -> String {
    let tag = "-j ACCEPT -m comment --comment trusttunnel-managed";
    let rule = |proto: &str| {
        format!(
            "{sudo}ip6tables -C INPUT -p {proto} --dport {port} {tag} 2>/dev/null || {sudo}ip6tables -I INPUT 1 -p {proto} --dport {port} {tag} 2>/dev/null || true\n"
        )
    };
    let check = |proto: &str| {
        format!("{sudo}ip6tables -C INPUT -p {proto} --dport {port} {tag} 2>/dev/null")
    };
    format!(
        "if command -v ip6tables >/dev/null 2>&1; then\n{tcp}{udp}if {c_tcp} && {c_udp}; then echo IP6_OPEN_OK; fi\nfi",
        tcp = rule("tcp"),
        udp = rule("udp"),
        c_tcp = check("tcp"),
        c_udp = check("udp"),
    )
}

/// Read-only twin of [`build_ip6tables_open`]: prints `IP6_OPEN_YES` only when both tagged
/// `trusttunnel-managed` rules for the port pass `ip6tables -C`. `-C` changes nothing. The port
/// is a `u16`, never text.
pub(crate) fn build_ip6tables_open_check(sudo: &str, port: u16) -> String {
    let tag = "-j ACCEPT -m comment --comment trusttunnel-managed";
    let check = |proto: &str| {
        format!("{sudo}ip6tables -C INPUT -p {proto} --dport {port} {tag} 2>/dev/null")
    };
    format!(
        "if command -v ip6tables >/dev/null 2>&1 && {c_tcp} && {c_udp}; then echo IP6_OPEN_YES; fi",
        c_tcp = check("tcp"),
        c_udp = check("udp"),
    )
}

/// Whole-line match of the open-check token; anything else is "not open".
pub(crate) fn parse_ip6_open(output: &str) -> bool {
    output.lines().any(|l| l.trim() == "IP6_OPEN_YES")
}

/// Build the loopback accept check: a TCP connect to `127.0.0.1:<port>` and `[::1]:<port>` on the
/// server itself, each under `timeout 3`. Prints `V4_ACCEPT` / `V6_ACCEPT` per successful connect.
/// It proves the endpoint accepts on that family without an outside round trip. The port is a
/// `u16`; the command never writes anything.
pub(crate) fn build_loopback_accept_check(port: u16) -> String {
    format!(
        "timeout 3 bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}' >/dev/null 2>&1 && echo V4_ACCEPT; \
         timeout 3 bash -c 'exec 3<>/dev/tcp/::1/{port}' >/dev/null 2>&1 && echo V6_ACCEPT; true"
    )
}

/// Parse the loopback check into `(v4_accepts, v6_accepts)`: whole-line token matches only.
pub(crate) fn parse_loopback_accept(output: &str) -> (bool, bool) {
    let has = |token: &str| output.lines().any(|l| l.trim() == token);
    (has("V4_ACCEPT"), has("V6_ACCEPT"))
}

/// Run the read-only probe. Every read goes through `exec_command_quiet`: the echoing
/// `exec_command` would write the address to app.log (D-29, T-40-61). A server without a usable
/// address skips the remaining reads: nothing else matters for it.
pub(crate) async fn probe_ipv6(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<Ipv6Probe, String> {
    let sudo = quiet_sudo(handle).await;
    let (addr_out, _) = ended(exec_command_quiet(handle, &build_ipv6_probe_script(sudo)).await?)?;
    let address = parse_ipv6_probe(&addr_out);
    if address.is_none() {
        return Ok(Ipv6Probe {
            address: None,
            firewall: Ipv6Firewall::Open,
            listener_dual_stack: false,
            port: 443,
            listen_is_default: true,
            ip6_open: false,
        });
    }
    let (listen_out, _) =
        ended(exec_command_quiet(handle, &build_listen_address_read(sudo)).await?)?;
    let (port, listen_is_default) =
        parse_listen_setting(&listen_out).ok_or_else(|| "IPV6_PROBE_FAILED|listen".to_string())?;
    let (firewall_out, _) =
        ended(exec_command_quiet(handle, &build_ipv6_firewall_read(sudo)).await?)?;
    let (listener_out, _) = ended(exec_command_quiet(handle, &build_listener_read(sudo)).await?)?;
    let firewall = parse_ipv6_firewall(&firewall_out);
    // Only a restrictive policy needs the app's tagged rule. A failed read counts as "not open":
    // the card then offers the switch instead of advertising an address the server may drop.
    let ip6_open = if firewall == Ipv6Firewall::Ip6tablesRestrictive {
        exec_command_quiet(handle, &build_ip6tables_open_check(sudo, port))
            .await
            .is_ok_and(|(out, _)| parse_ip6_open(&out))
    } else {
        false
    };
    Ok(Ipv6Probe {
        address,
        firewall,
        listener_dual_stack: parse_listener_check(&listener_out, port),
        port,
        listen_is_default,
        ip6_open,
    })
}

/// Tauri entry (pooled): `unavailable`, `offer` or `on`. Never an error, never an address.
pub async fn server_detect_ipv6(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<Ipv6Status, String> {
    Ok(status_from_probe(probe_ipv6(app, handle).await))
}

// ═══════════════════════════════════════════════════════════════
//   Panel switch of an existing server to dual-stack (Phase 40, CONN-11, D-24, R-08)
//   detect, (ip6tables), back up, arm a server-side guard, write, restart, verify, confirm;
//   any failure after the first change restores the backup. The address stays on the Rust
//   side: every read is quiet, the answer is two counts, every error is a stable token (D-29).
// ═══════════════════════════════════════════════════════════════

/// Copy of `vpn.toml` kept while a switch is unfinished (removed on confirm or rollback).
pub(crate) const IPV6_VPN_BACKUP: &str = "/opt/trusttunnel/vpn.toml.pre-ipv6";
/// Transient systemd timer that restores the backup when the app is gone.
pub(crate) const IPV6_GUARD_UNIT: &str = "tt-ipv6-guard";
/// Seconds before the server restores the backup on its own.
pub(crate) const IPV6_GUARD_SECS: u64 = 120;
/// Verify rounds and the pause between them: 16 s at most, far under the 5-minute rule.
const IPV6_VERIFY_ATTEMPTS: u32 = 8;
const IPV6_VERIFY_INTERVAL_SECS: u64 = 2;

/// What the switch has to do for one probed server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnablePlan {
    /// The endpoint already listens dual-stack and the firewall lets IPv6 in: change nothing on
    /// the server.
    AlreadyOn(Ipv6Addr, u16),
    /// Dual-stack listener behind a restrictive ip6tables policy whose tagged rule is gone (a
    /// reboot dropped it): open the port again, change nothing else (F2).
    OpenFirewall(Ipv6Addr, u16),
    /// Rewrite the listen address; open ip6tables first when its INPUT policy is restrictive.
    Switch {
        v6: Ipv6Addr,
        port: u16,
        open_ip6tables: bool,
    },
}

/// Decide the switch from the probe, whitelist-first: only a usable address with a firewall that
/// lets IPv6 through, and a default listen address (an admin's own is never replaced), is
/// switched. The Err value is the stage token `detect`.
pub(crate) fn ipv6_enable_plan(p: &Ipv6Probe) -> Result<EnablePlan, &'static str> {
    let v6 = match p.address {
        Some(v6) if ipv6_usable(p) => v6,
        _ => return Err("detect"),
    };
    if p.listener_dual_stack {
        return Ok(if ipv6_reachable(p) {
            EnablePlan::AlreadyOn(v6, p.port)
        } else {
            EnablePlan::OpenFirewall(v6, p.port)
        });
    }
    if !p.listen_is_default {
        return Err("detect");
    }
    Ok(EnablePlan::Switch {
        v6,
        port: p.port,
        open_ip6tables: p.firewall == Ipv6Firewall::Ip6tablesRestrictive,
    })
}

/// The restore text the server-side guard runs (also embedded in `systemd-run ... sh -c '...'`,
/// so it holds no single quote). Constants only. It restores only while the backup exists; the
/// copy goes through a temporary name, so a cut-off copy never replaces `vpn.toml`.
pub(crate) fn build_ipv6_guard_body() -> String {
    let vpn = ENDPOINT_CONFIG;
    let backup = IPV6_VPN_BACKUP;
    let restart = restart::restart_now("");
    format!(
        "if [ -f {backup} ]; then cp -a {backup} {vpn}.restore && mv -f {vpn}.restore {vpn} && rm -f {backup} && {restart}; fi"
    )
}

/// The way back, prepared before anything changes: a copy of `vpn.toml` published only after
/// `cmp -s` proves it equal, then the guard timer. An existing backup is the original of an
/// unfinished run and is never overwritten while that run's guard (timer or service) is still
/// active (`IPV6_BACKUP_EXISTS`, exit 1). A backup with no active guard is a leftover (the
/// transient timer died with a server reboot, or a rollback was cut off): the switch only runs
/// when the live config has the default listen address, so the copy is safe to discard and
/// would otherwise block every later press. Prints
/// `IPV6_BACKUP_OK` only after the copy and the armed guard; a guard that cannot be armed
/// removes the copy again. Numbers and constants only.
pub(crate) fn build_ipv6_backup_and_guard(sudo: &str) -> String {
    let vpn = ENDPOINT_CONFIG;
    let backup = IPV6_VPN_BACKUP;
    let unit = IPV6_GUARD_UNIT;
    let secs = IPV6_GUARD_SECS;
    let body = build_ipv6_guard_body();
    format!(
        "if {sudo}test -e {backup}; then if {sudo}systemctl is-active --quiet {unit}.timer || {sudo}systemctl is-active --quiet {unit}.service; then echo IPV6_BACKUP_EXISTS; exit 1; fi; {sudo}rm -f {backup}; fi\n\
{sudo}cp -a {vpn} {backup}.tmp && {sudo}cmp -s {vpn} {backup}.tmp && {sudo}mv -f {backup}.tmp {backup} || {{ {sudo}rm -f {backup}.tmp; exit 1; }}\n\
{sudo}systemctl stop {unit}.timer 2>/dev/null || true\n\
{sudo}systemctl reset-failed {unit}.service 2>/dev/null || true\n\
if {sudo}systemd-run --unit={unit} --on-active={secs} --collect /bin/sh -c '{body}' >/dev/null 2>&1; then echo IPV6_BACKUP_OK; else {sudo}rm -f {backup}; exit 1; fi"
    )
}

/// Close a verified switch: first require the guard timer to be still armed and the backup to
/// still exist (a run slower than the guard window lets the guard fire, restore the IPv4 config
/// and delete the backup: that is not a confirmed switch, exit 1), then stop the timer and remove
/// the backup (a guard that still fires finds no backup and does nothing). Prints
/// `IPV6_CONFIRMED` only when the backup is gone.
pub(crate) fn build_ipv6_confirm(sudo: &str) -> String {
    let backup = IPV6_VPN_BACKUP;
    let unit = IPV6_GUARD_UNIT;
    format!(
        "{sudo}systemctl is-active --quiet {unit}.timer && {sudo}test -f {backup} || exit 1\n\
{sudo}systemctl stop {unit}.timer 2>/dev/null || true\n\
{sudo}rm -f {backup}\n\
if {sudo}test -e {backup}; then exit 1; fi\n\
echo IPV6_CONFIRMED"
    )
}

/// The panel answer: two counts and nothing else (the address must never reach the webview).
#[derive(serde::Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Ipv6EnableOutcome {
    pub profiles_updated: u32,
    pub profiles_failed: u32,
    /// Profiles that already held the address.
    pub profiles_unchanged: u32,
    /// Profiles that reach the server by name only and resolve IPv6 themselves.
    pub profiles_by_name: u32,
}

/// One switch per server at a time: the per-server site lock, shared with every site action
/// that writes `vpn.toml`. A second press, or a site change running, is refused before any
/// change. The key never reaches an error string.
fn ipv6_switch_lock(host: &str, port: u16) -> Result<SiteLockGuard, String> {
    acquire_site_lock(host, port).map_err(|_| "IPV6_ENABLE_FAILED|config".to_string())
}

/// The way back, run in a root shell: when the backup exists, put it back over `vpn.toml`
/// through a temporary name (a failed copy prints `IPV6_ROLLBACK_FAILED`, exits 1 and keeps the
/// backup and the guard), stop the guard timer, remove the backup and have the endpoint restarted a
/// moment after the answer; only then `IPV6_ROLLED_BACK`. Without a backup it does nothing.
/// Constants only.
pub(crate) fn build_ipv6_rollback(sudo: &str) -> String {
    let vpn = ENDPOINT_CONFIG;
    let backup = IPV6_VPN_BACKUP;
    let unit = IPV6_GUARD_UNIT;
    let restart = restart::restart_soon(sudo);
    format!(
        "if {sudo}test -f {backup}; then\n\
{sudo}cp -a {backup} {vpn}.restore && {sudo}mv -f {vpn}.restore {vpn} || {{ {sudo}rm -f {vpn}.restore; echo IPV6_ROLLBACK_FAILED; exit 1; }}\n\
{sudo}systemctl stop {unit}.timer 2>/dev/null || true\n\
{sudo}rm -f {backup}\n\
{restart}\n\
echo IPV6_ROLLED_BACK\n\
fi"
    )
}

/// Remove the two tagged ip6tables rules a switch added for `port`. Every `-D` line carries the
/// `trusttunnel-managed` tag, so an admin's own rule is never matched; a rule that is not there
/// is not an error. It never touches ufw, the SSH rule or another port.
pub(crate) fn build_ip6tables_remove(sudo: &str, port: u16) -> String {
    let tag = "-j ACCEPT -m comment --comment trusttunnel-managed";
    ["tcp", "udp"]
        .iter()
        .map(|proto| {
            format!("{sudo}ip6tables -D INPUT -p {proto} --dport {port} {tag} 2>/dev/null || true")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Undo a failed switch, best effort: remove the ip6tables rules this run opened, restore the
/// backup and restart (the rollback script), then wait for the service to be `active` again. The
/// restart comes last, because it can cut the connection. Never panics and logs nothing; a run it
/// cannot finish is finished by the guard.
async fn rollback_ipv6_switch(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    port: u16,
    opened_ip6tables: bool,
) {
    if opened_ip6tables {
        let _ = exec_command_quiet(handle, &as_root(sudo, &build_ip6tables_remove("", port))).await;
    }
    let undone = exec_command_quiet(handle, &as_root(sudo, &build_ipv6_rollback(""))).await;
    if matches!(undone, Ok((out, _)) if out.lines().any(|l| l.trim() == "IPV6_ROLLED_BACK")) {
        restart::note_restart();
    }
    let fresh = restart::connection_after_restart(app, handle, params)
        .await
        .ok()
        .flatten();
    let handle = fresh.as_ref().unwrap_or(handle);
    for _ in 0..IPV6_VERIFY_ATTEMPTS {
        tokio::time::sleep(std::time::Duration::from_secs(IPV6_VERIFY_INTERVAL_SECS)).await;
        if matches!(
            exec_command_quiet(handle, &format!("{sudo}systemctl is-active trusttunnel")).await,
            Ok((out, _)) if endpoint_is_active(&out)
        ) {
            return;
        }
    }
}

/// Behavioural proof that the endpoint serves both families: the service is `active`, the
/// listener is on the any-address for tcp and udp, and TCP connects succeed on both loopbacks.
/// Rounds are `IPV6_VERIFY_INTERVAL_SECS` apart (the restart is queued with `--no-block`).
/// Every read is quiet.
async fn verify_dual_stack(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    port: u16,
) -> bool {
    for _ in 0..IPV6_VERIFY_ATTEMPTS {
        tokio::time::sleep(std::time::Duration::from_secs(IPV6_VERIFY_INTERVAL_SECS)).await;
        let Ok((active, _)) =
            exec_command_quiet(handle, &format!("{sudo}systemctl is-active trusttunnel")).await
        else {
            continue;
        };
        if !endpoint_is_active(&active) {
            continue;
        }
        let Ok((listener, _)) = exec_command_quiet(handle, &build_listener_read(sudo)).await else {
            continue;
        };
        if !parse_listener_check(&listener, port) {
            continue;
        }
        let Ok((accepts, _)) = exec_command_quiet(handle, &build_loopback_accept_check(port)).await
        else {
            continue;
        };
        if parse_loopback_accept(&accepts) == (true, true) {
            return true;
        }
    }
    false
}

/// Switch an existing server to dual-stack and give its saved profiles the IPv6 address.
///
/// Order: lock, pending site change, probe and plan, then (for a switch) read and rewrite the
/// config text, open ip6tables when restrictive, back up and arm the guard, write, restart,
/// verify, confirm; the profile step follows a confirmed switch or an already dual-stack server.
/// Every failure after the backup restores it before the stage token returns; a run cut off
/// between change and verify is restored by the server-side guard.
pub async fn server_enable_ipv6(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
) -> Result<Ipv6EnableOutcome, String> {
    let _switch = ipv6_switch_lock(&params.host, params.port)?;
    let fresh;
    let sudo = quiet_sudo(handle).await;
    refuse_while_site_change_pending(handle, sudo)
        .await
        .map_err(|_| "IPV6_ENABLE_FAILED|config".to_string())?;
    let probe = probe_ipv6(app, handle)
        .await
        .map_err(|_| "IPV6_ENABLE_FAILED|detect".to_string())?;
    let plan = ipv6_enable_plan(&probe).map_err(|stage| format!("IPV6_ENABLE_FAILED|{stage}"))?;
    let (handle, v6, port) = match plan {
        EnablePlan::AlreadyOn(v6, port) => (handle, v6, port),
        EnablePlan::OpenFirewall(v6, port) => {
            // The listener is already dual-stack; only the idempotent tagged rules are added
            // again, and the profile step follows once both are in place.
            let opened = matches!(
                exec_command_quiet(handle, &as_root(sudo, &build_ip6tables_open("", port))).await,
                Ok((out, _)) if out.lines().any(|l| l.trim() == "IP6_OPEN_OK")
            );
            if !opened {
                let _ =
                    exec_command_quiet(handle, &as_root(sudo, &build_ip6tables_remove("", port)))
                        .await;
                return Err("IPV6_ENABLE_FAILED|firewall".to_string());
            }
            (handle, v6, port)
        }
        EnablePlan::Switch {
            v6,
            port,
            open_ip6tables,
        } => {
            // The new text is computed before anything changes, so a config that cannot be
            // rewritten refuses the switch with nothing to undo.
            let new_toml = match exec_command_quiet(handle, &build_vpn_toml_read(sudo)).await {
                Ok((raw, 0)) => update_listen_address_in_toml(&raw, &format!("[::]:{port}"))
                    .map_err(|_| "IPV6_ENABLE_FAILED|config".to_string())?,
                _ => return Err("IPV6_ENABLE_FAILED|config".to_string()),
            };
            if open_ip6tables {
                let opened = matches!(
                    exec_command_quiet(handle, &as_root(sudo, &build_ip6tables_open("", port)))
                        .await,
                    Ok((out, _)) if out.lines().any(|l| l.trim() == "IP6_OPEN_OK")
                );
                if !opened {
                    // A half-opened pair (tcp without udp) goes again; tagged rules only.
                    let _ = exec_command_quiet(
                        handle,
                        &as_root(sudo, &build_ip6tables_remove("", port)),
                    )
                    .await;
                    return Err("IPV6_ENABLE_FAILED|firewall".to_string());
                }
            }
            let backed_up = matches!(
                exec_command_quiet(handle, &as_root(sudo, &build_ipv6_backup_and_guard(""))).await,
                Ok((out, _)) if out.lines().any(|l| l.trim() == "IPV6_BACKUP_OK")
            );
            if !backed_up {
                // No rollback here: a refused backup may be the original of an unfinished run
                // and restoring it over the current file would undo newer work.
                if open_ip6tables {
                    let _ = exec_command_quiet(
                        handle,
                        &as_root(sudo, &build_ip6tables_remove("", port)),
                    )
                    .await;
                }
                return Err("IPV6_ENABLE_FAILED|config".to_string());
            }
            if write_vpn_toml_file(app, handle, &new_toml, "ipv6_listen")
                .await
                .is_err()
            {
                rollback_ipv6_switch(app, handle, params, sudo, port, open_ip6tables).await;
                return Err("IPV6_ENABLE_FAILED|config".to_string());
            }
            if !restart_endpoint(app, handle, sudo).await {
                rollback_ipv6_switch(app, handle, params, sudo, port, open_ip6tables).await;
                return Err("IPV6_ENABLE_FAILED|restart".to_string());
            }
            // Without a way back to the server the check below fails, and the guard undoes the
            // change.
            fresh = restart::connection_after_restart(app, handle, params)
                .await
                .ok()
                .flatten();
            let handle = fresh.as_ref().unwrap_or(handle);
            if !verify_dual_stack(app, handle, sudo, port).await {
                rollback_ipv6_switch(app, handle, params, sudo, port, open_ip6tables).await;
                return Err("IPV6_ENABLE_FAILED|verify".to_string());
            }
            let confirmed = matches!(
                exec_command_quiet(handle, &as_root(sudo, &build_ipv6_confirm(""))).await,
                Ok((out, _)) if out.lines().any(|l| l.trim() == "IPV6_CONFIRMED")
            );
            if !confirmed {
                // The guard must never undo a verified change behind the user's back: undo it
                // here, explicitly, and report it as unverified.
                rollback_ipv6_switch(app, handle, params, sudo, port, open_ip6tables).await;
                return Err("IPV6_ENABLE_FAILED|verify".to_string());
            }
            (handle, v6, port)
        }
    };
    // Owner check G1 (2026-11-14): a profile may name the server by the IP the card holds or by
    // the server's domain, so both are matched. The domain is read from the server's own
    // `hosts.toml`; a missing or unusable one only narrows the match to the IP.
    let domain = read_server_domain(handle, sudo).await;
    let mut hosts = vec![params.host.as_str()];
    hosts.extend(domain.as_deref());
    // R-09: the one in-app writer of a second address; the Phase 43.1 binding rewrite hooks in here.
    let outcome = crate::commands::profile_ipv6::append_ipv6_address(&hosts, v6, port);
    Ok(Ipv6EnableOutcome {
        profiles_updated: outcome.updated,
        profiles_failed: outcome.failed,
        profiles_unchanged: outcome.unchanged,
        profiles_by_name: outcome.by_name,
    })
}

/// The first `hostname` of the server's `hosts.toml` (read-only).
fn build_server_domain_read(sudo: &str) -> String {
    let hosts = format!("{}/hosts.toml", crate::ssh::ENDPOINT_DIR);
    format!(
        "TT_HN=$({sudo}grep -m1 -E '^[[:space:]]*hostname[[:space:]]*=' {hosts} 2>/dev/null | sed -E 's/^[^=]*=[[:space:]]*\"([^\"]*)\".*$/\\1/')\necho \"HOSTNAME=$TT_HN\""
    )
}

/// The `HOSTNAME=` line, kept only when it is a real domain (the camouflage rule: no IP, no
/// installer placeholder, whitelisted characters).
fn parse_server_domain(out: &str) -> Option<String> {
    out.lines()
        .find_map(|line| line.trim().strip_prefix("HOSTNAME="))
        .map(str::trim)
        .filter(|host| {
            crate::ssh::server::server_camouflage::validate_camouflage_host(host).is_ok()
        })
        .map(str::to_string)
}

async fn read_server_domain(handle: &client::Handle<SshHandler>, sudo: &str) -> Option<String> {
    let (out, _) = exec_command_quiet(handle, &build_server_domain_read(sudo))
        .await
        .ok()?;
    parse_server_domain(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::script_harness::ScriptHarness;
    use std::net::Ipv6Addr;

    /// A global unicast address that the privacy gate allows in source (public resolver).
    fn global() -> Ipv6Addr {
        "2606:4700:4700::1111".parse().unwrap()
    }

    fn probe(address: Option<Ipv6Addr>, firewall: Ipv6Firewall) -> Ipv6Probe {
        Ipv6Probe {
            address,
            firewall,
            listener_dual_stack: false,
            port: 443,
            listen_is_default: true,
            ip6_open: false,
        }
    }

    #[test]
    fn probe_output_with_a_global_address_parses() {
        assert_eq!(parse_ipv6_probe("2606:4700:4700::1111\n"), Some(global()));
        assert_eq!(
            parse_ipv6_probe("  2606:4700:4700::1111\r\n"),
            Some(global())
        );
        // Only the first non-empty line counts.
        assert_eq!(
            parse_ipv6_probe("\n\n2606:4700:4700::1111\nNO6\n"),
            Some(global())
        );
    }

    #[test]
    fn probe_output_that_is_not_a_usable_global_address_is_none() {
        let three_fff = Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 1).to_string();
        let rows = [
            "NO6",
            "",
            "   \n",
            "garbage",
            "fe80::1",
            "fd00::1",
            "::1",
            "::",
            "ff02::1",
            "::ffff:203.0.113.1",
            "2001:db8::1",
            three_fff.as_str(),
            "2606:4700:4700::1111; reboot",
        ];
        for row in rows {
            assert_eq!(parse_ipv6_probe(row), None, "row {row:?}");
        }
    }

    #[test]
    fn state_follows_address_firewall_and_listener() {
        // The probe carries the endpoint port for the switch plans.
        assert_eq!(probe(None, Ipv6Firewall::Open).port, 443);
        // No address -> unavailable, whatever else is true.
        assert_eq!(ipv6_state(&probe(None, Ipv6Firewall::Open)), "unavailable");
        // ufw with IPV6=no -> unavailable.
        assert_eq!(
            ipv6_state(&probe(Some(global()), Ipv6Firewall::UfwV6Off)),
            "unavailable"
        );
        // Usable, IPv4-only listener on the default address -> offer.
        for fw in [
            Ipv6Firewall::UfwV6On,
            Ipv6Firewall::Ip6tablesRestrictive,
            Ipv6Firewall::Open,
        ] {
            assert_eq!(ipv6_state(&probe(Some(global()), fw)), "offer", "{fw:?}");
        }
        // Usable, but the admin chose their own listen address -> unavailable.
        let mut custom = probe(Some(global()), Ipv6Firewall::Open);
        custom.listen_is_default = false;
        assert_eq!(ipv6_state(&custom), "unavailable");
        // Dual-stack listener -> on.
        let mut dual = probe(Some(global()), Ipv6Firewall::UfwV6On);
        dual.listener_dual_stack = true;
        assert_eq!(ipv6_state(&dual), "on");
    }

    #[test]
    fn export_address_only_when_the_state_is_on() {
        let mut dual = probe(Some(global()), Ipv6Firewall::Open);
        dual.listener_dual_stack = true;
        assert_eq!(export_ipv6_for(&dual), Some(global()));
        assert_eq!(
            export_ipv6_for(&probe(Some(global()), Ipv6Firewall::Open)),
            None
        );
        let mut blocked = probe(Some(global()), Ipv6Firewall::UfwV6Off);
        blocked.listener_dual_stack = true;
        assert_eq!(export_ipv6_for(&blocked), None);
        assert_eq!(export_ipv6_for(&probe(None, Ipv6Firewall::Open)), None);
    }

    /// F2: a restrictive ip6tables policy counts as open only when the app's tagged rule for the
    /// port exists. The rule is a runtime rule: a reboot with iptables-persistent drops it while
    /// the listener stays dual-stack, and an address advertised then is dropped by the server.
    #[test]
    fn restrictive_ip6tables_without_the_tagged_rule_is_not_on_and_not_exported() {
        let mut p = probe(Some(global()), Ipv6Firewall::Ip6tablesRestrictive);
        p.listener_dual_stack = true;
        p.ip6_open = false;
        assert_eq!(ipv6_state(&p), "offer");
        assert_eq!(export_ipv6_for(&p), None);
        assert_eq!(
            ipv6_enable_plan(&p),
            Ok(EnablePlan::OpenFirewall(global(), 443)),
            "the profile step must not run before the firewall is opened"
        );
        // The tagged rule is there: the endpoint is reachable over IPv6.
        p.ip6_open = true;
        assert_eq!(ipv6_state(&p), "on");
        assert_eq!(export_ipv6_for(&p), Some(global()));
        assert!(matches!(
            ipv6_enable_plan(&p),
            Ok(EnablePlan::AlreadyOn(..))
        ));
        // A policy that is not restrictive never needs the rule.
        for fw in [Ipv6Firewall::Open, Ipv6Firewall::UfwV6On] {
            let mut q = probe(Some(global()), fw);
            q.listener_dual_stack = true;
            assert_eq!(ipv6_state(&q), "on", "{fw:?}");
            assert_eq!(export_ipv6_for(&q), Some(global()), "{fw:?}");
        }
    }

    #[test]
    fn open_check_reads_both_tagged_rules_and_changes_nothing() {
        let s = build_ip6tables_open_check("sudo ", 8443);
        let tag = "-j ACCEPT -m comment --comment trusttunnel-managed";
        for proto in ["tcp", "udp"] {
            assert!(
                s.contains(&format!(
                    "sudo ip6tables -C INPUT -p {proto} --dport 8443 {tag}"
                )),
                "{s}"
            );
        }
        assert!(s.contains("IP6_OPEN_YES"), "{s}");
        for write in [" -I ", " -A ", " -D ", " -F ", "ufw", "systemctl"] {
            assert!(!s.contains(write), "read-only: {write:?} in {s}");
        }
        assert!(parse_ip6_open(
            "IP6_OPEN_YES
"
        ));
        assert!(parse_ip6_open(
            "  IP6_OPEN_YES
"
        ));
        assert!(!parse_ip6_open(""));
        assert!(!parse_ip6_open("not IP6_OPEN_YES"));
    }

    #[test]
    fn probe_runs_the_open_check_only_under_a_restrictive_policy() {
        let body = production_fn("pub(crate) async fn probe_ipv6(");
        assert!(body.contains("build_ip6tables_open_check("), "{body}");
        assert!(
            body.contains("Ipv6Firewall::Ip6tablesRestrictive"),
            "{body}"
        );
        assert!(
            !body.contains("build_ip6tables_open("),
            "the probe never writes"
        );
    }

    #[test]
    fn usable_needs_an_address_and_a_firewall_that_lets_ipv6_through() {
        assert!(ipv6_usable(&probe(Some(global()), Ipv6Firewall::Open)));
        assert!(ipv6_usable(&probe(Some(global()), Ipv6Firewall::UfwV6On)));
        assert!(ipv6_usable(&probe(
            Some(global()),
            Ipv6Firewall::Ip6tablesRestrictive
        )));
        assert!(!ipv6_usable(&probe(Some(global()), Ipv6Firewall::UfwV6Off)));
        assert!(!ipv6_usable(&probe(None, Ipv6Firewall::Open)));
    }

    #[test]
    fn a_failed_probe_answers_unavailable_not_an_error() {
        let failed = status_from_probe(Err("SSH_CHANNEL_FAILED|x".to_string()));
        assert_eq!(failed.state, "unavailable");
        let listen = status_from_probe(Err("IPV6_PROBE_FAILED|listen".to_string()));
        assert_eq!(listen.state, "unavailable");
        let offer = status_from_probe(Ok(probe(Some(global()), Ipv6Firewall::Open)));
        assert_eq!(offer.state, "offer");
    }

    #[test]
    fn ipv6_status_serialises_only_the_state() {
        let v = serde_json::to_value(Ipv6Status { state: "offer" }).unwrap();
        assert_eq!(v, serde_json::json!({ "state": "offer" }));
        assert_eq!(v.as_object().unwrap().len(), 1);
    }

    #[test]
    fn probe_script_is_read_only() {
        let s = build_ipv6_probe_script("sudo ");
        assert!(s.contains("NO6"));
        assert!(s.contains("ip -6 route get"));
        assert!(s.contains("ip -6 -o addr show scope global"));
        assert!(s.contains("/proc/sys/net/ipv6/conf/all/disable_ipv6"));
        for write in [
            " tee ",
            ">>",
            "sysctl -w",
            " ufw reload",
            "ip6tables -I",
            "ip6tables -A",
            "rm ",
            " -D ",
        ] {
            assert!(!s.contains(write), "must not contain {write:?}");
        }
        // The route lookup target is the constant, never server text.
        assert!(s.contains(IPV6_ROUTE_PROBE_TARGET));
    }

    #[test]
    fn firewall_read_text_maps_to_a_family() {
        let rows = [
            ("UFW_ACTIVE\nIPV6=yes\n", Ipv6Firewall::UfwV6On),
            ("UFW_ACTIVE\nIPV6=YES\n", Ipv6Firewall::UfwV6On),
            ("UFW_ACTIVE\nIPV6=no\n", Ipv6Firewall::UfwV6Off),
            ("UFW_ACTIVE\n", Ipv6Firewall::UfwV6Off),
            // ufw owns the policy while it is active, whatever ip6tables prints.
            (
                "UFW_ACTIVE\nIPV6=yes\n-P INPUT DROP\n",
                Ipv6Firewall::UfwV6On,
            ),
            (
                "UFW_INACTIVE\n-P INPUT DROP\n",
                Ipv6Firewall::Ip6tablesRestrictive,
            ),
            (
                "UFW_INACTIVE\n-P INPUT REJECT\n",
                Ipv6Firewall::Ip6tablesRestrictive,
            ),
            ("UFW_INACTIVE\n-P INPUT ACCEPT\n", Ipv6Firewall::Open),
            ("UFW_INACTIVE\n", Ipv6Firewall::Open),
            ("", Ipv6Firewall::Open),
            ("garbage", Ipv6Firewall::Open),
        ];
        for (text, want) in rows {
            assert_eq!(parse_ipv6_firewall(text), want, "text {text:?}");
        }
    }

    #[test]
    fn firewall_read_is_read_only() {
        let s = build_ipv6_firewall_read("sudo ");
        assert!(s.contains("ufw status"));
        assert!(s.contains("grep -qiw active"));
        assert!(s.contains("/etc/default/ufw"));
        assert!(s.contains("ip6tables -S INPUT"));
        for write in [
            "ufw reload",
            "ufw allow",
            "ufw enable",
            "sed -i",
            "tee ",
            ">>",
            " > ",
        ] {
            assert!(!s.contains(write), "must not contain {write:?}");
        }
    }

    #[test]
    fn listener_check_needs_tcp_and_udp_on_the_any_address() {
        let head = "Netid State  Recv-Q Send-Q Local Address:Port Peer Address:Port Process\n";
        let star = format!(
            "{head}tcp   LISTEN 0      4096   *:443   *:*\nudp   UNCONN 0      0      *:443   *:*\n"
        );
        assert!(parse_listener_check(&star, 443));
        let bracket = "tcp LISTEN 0 4096 [::]:443 [::]:*\nudp UNCONN 0 0 [::]:443 [::]:*\n";
        assert!(parse_listener_check(bracket, 443));
        let old = "tcp LISTEN 0 4096 :::443 :::*\nudp UNCONN 0 0 :::443 :::*\n";
        assert!(parse_listener_check(old, 443));
        let mixed = "tcp LISTEN 0 4096 *:443 *:*\nudp UNCONN 0 0 [::]:443 [::]:*\n";
        assert!(parse_listener_check(mixed, 443));
        // One protocol is not enough.
        assert!(!parse_listener_check("tcp LISTEN 0 4096 *:443 *:*\n", 443));
        // A longer port is a different socket.
        assert!(!parse_listener_check(&star.replace("*:443", "*:4433"), 443));
        // A specific (non-any) address is not dual-stack.
        let specific =
            "tcp LISTEN 0 4096 [fd00::1]:443 [::]:*\nudp UNCONN 0 0 [fd00::1]:443 [::]:*\n";
        assert!(!parse_listener_check(specific, 443));
        assert!(!parse_listener_check(head, 443));
        assert!(!parse_listener_check("", 443));
    }

    #[test]
    fn listener_read_is_a_single_ss_call() {
        assert_eq!(
            build_listener_read("sudo "),
            "sudo ss -6 -tuln 2>/dev/null || true"
        );
    }

    #[test]
    fn listen_address_read_only_reads_the_endpoint_config() {
        let s = build_listen_address_read("sudo ");
        assert!(s.contains("listen_address"));
        assert!(s.contains(ENDPOINT_CONFIG));
        assert!(s.ends_with("2>/dev/null || true"));
        assert!(!s.contains("echo"));
    }

    #[test]
    fn listen_setting_is_whitelist_first() {
        let rows: [(&str, Option<(u16, bool)>); 11] = [
            ("", Some((443, true))),
            ("  \n", Some((443, true))),
            ("0.0.0.0:443\n", Some((443, true))),
            ("0.0.0.0:8443", Some((8443, true))),
            ("[::]:443", Some((443, false))),
            ("203.0.113.5:443", Some((443, false))),
            ("0.0.0.0:99999", None),
            ("0.0.0.0:0", None),
            ("0.0.0.0:443; reboot", None),
            ("0.0.0.0:443\n0.0.0.0:80", None),
            ("$(id):443", None),
        ];
        for (raw, want) in rows {
            assert_eq!(parse_listen_setting(raw), want, "raw {raw:?}");
        }
    }

    #[test]
    fn ip6tables_open_is_tagged_idempotent_and_never_touches_ufw_or_ssh() {
        let s = build_ip6tables_open("sudo ", 443);
        for proto in ["tcp", "udp"] {
            let check = format!(
                "ip6tables -C INPUT -p {proto} --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed"
            );
            let insert = format!(
                "|| sudo ip6tables -I INPUT 1 -p {proto} --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed"
            );
            let c = s.find(&check).unwrap_or_else(|| panic!("missing {check}"));
            let i = s
                .find(&insert)
                .unwrap_or_else(|| panic!("missing {insert}"));
            assert!(c < i, "{proto}: the -C guard comes before the insert");
        }
        assert!(s.contains("if command -v ip6tables"));
        assert!(s.contains("IP6_OPEN_OK"));
        for line in s.lines().filter(|l| l.contains("ip6tables")) {
            assert!(
                line.contains("command -v") || line.contains("trusttunnel-managed"),
                "untagged ip6tables line: {line}"
            );
        }
        for forbidden in ["ufw", "/etc/default/ufw", "--dport 22", "-D ", "-F", "-X"] {
            assert!(!s.contains(forbidden), "must not contain {forbidden:?}");
        }
        // Another port never leaks the first one.
        assert!(build_ip6tables_open("", 8443).contains("--dport 8443"));
        assert!(!build_ip6tables_open("", 8443).contains("--dport 443 "));
    }

    #[test]
    fn loopback_check_connects_to_v4_and_v6_with_a_timeout() {
        let s = build_loopback_accept_check(443);
        assert!(s.contains("timeout 3 bash -c 'exec 3<>/dev/tcp/127.0.0.1/443'"));
        assert!(s.contains("timeout 3 bash -c 'exec 3<>/dev/tcp/::1/443'"));
        assert!(s.contains("V4_ACCEPT"));
        assert!(s.contains("V6_ACCEPT"));
        assert_eq!(
            parse_loopback_accept("V4_ACCEPT\nV6_ACCEPT\n"),
            (true, true)
        );
        assert_eq!(parse_loopback_accept("V6_ACCEPT\n"), (false, true));
        assert_eq!(parse_loopback_accept("V4_ACCEPT\r\n"), (true, false));
        assert_eq!(parse_loopback_accept(""), (false, false));
        assert_eq!(parse_loopback_accept("garbage V4_ACCEPT"), (false, false));
    }

    #[test]
    fn probe_reads_only_through_the_quiet_exec() {
        let src = include_str!("server_ipv6.rs");
        let start = src
            .find("pub(crate) async fn probe_ipv6(")
            .expect("probe_ipv6 exists");
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").expect("probe_ipv6 ends")];
        assert!(
            body.matches("exec_command_quiet(").count() >= 4,
            "address, firewall, listener and listen-address reads are all quiet"
        );
        assert!(!body.contains("exec_command(handle"));
        assert!(!body.contains("emit_log"));
    }

    // ---- panel switch (40-31): plan, scripts, outcome, step order ------------------------------

    const VPN_LIVE: &str = ENDPOINT_CONFIG;
    const SITE_TOML: &str =
        "listen_address = \"0.0.0.0:443\"\nhosts = []\n\n[reverse_proxy]\nserver_address = \"127.0.0.1:8080\"\n";

    fn probe_full(
        address: Option<Ipv6Addr>,
        firewall: Ipv6Firewall,
        dual: bool,
        default_listen: bool,
    ) -> Ipv6Probe {
        Ipv6Probe {
            address,
            firewall,
            listener_dual_stack: dual,
            port: 8443,
            listen_is_default: default_listen,
            ip6_open: false,
        }
    }

    #[test]
    fn ipv6_enable_plan_table() {
        let v6 = global();
        let on = probe_full(Some(v6), Ipv6Firewall::Open, true, false);
        assert_eq!(ipv6_enable_plan(&on), Ok(EnablePlan::AlreadyOn(v6, 8443)));
        // The listener check wins: a dual-stack endpoint changes nothing, even behind ufw v6.
        let on_ufw = probe_full(Some(v6), Ipv6Firewall::UfwV6On, true, true);
        assert_eq!(
            ipv6_enable_plan(&on_ufw),
            Ok(EnablePlan::AlreadyOn(v6, 8443))
        );
        for (fw, open) in [
            (Ipv6Firewall::Open, false),
            (Ipv6Firewall::UfwV6On, false),
            (Ipv6Firewall::Ip6tablesRestrictive, true),
        ] {
            let p = probe_full(Some(v6), fw, false, true);
            assert_eq!(
                ipv6_enable_plan(&p),
                Ok(EnablePlan::Switch {
                    v6,
                    port: 8443,
                    open_ip6tables: open
                }),
                "{fw:?}"
            );
        }
        // An admin's own listen address is never replaced.
        let custom = probe_full(Some(v6), Ipv6Firewall::Open, false, false);
        assert_eq!(ipv6_enable_plan(&custom), Err("detect"));
        let none = probe_full(None, Ipv6Firewall::Open, false, true);
        assert_eq!(ipv6_enable_plan(&none), Err("detect"));
        let ufw_off = probe_full(Some(v6), Ipv6Firewall::UfwV6Off, false, true);
        assert_eq!(ipv6_enable_plan(&ufw_off), Err("detect"));
    }

    #[test]
    fn backup_script_copies_through_a_checked_temp_file_then_arms_the_guard() {
        let s = build_ipv6_backup_and_guard("sudo ");
        assert!(s.contains("IPV6_BACKUP_EXISTS"), "{s}");
        let exists = s.find("IPV6_BACKUP_EXISTS").unwrap();
        let cp = s
            .find("cp -a /opt/trusttunnel/vpn.toml /opt/trusttunnel/vpn.toml.pre-ipv6.tmp")
            .expect("copy to a temp name");
        let cmp = s.find("cmp -s").expect("copy is proved equal");
        let mv = s
            .find("mv -f /opt/trusttunnel/vpn.toml.pre-ipv6.tmp /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("temp is published");
        let arm = s
            .find("systemd-run --unit=tt-ipv6-guard --on-active=120 --collect")
            .expect("guard is armed");
        let ok = s.rfind("IPV6_BACKUP_OK").expect("prints ok");
        assert!(
            exists < cp && cp < cmp && cmp < mv && mv < arm && arm < ok,
            "{s}"
        );
        assert!(!s.contains("ufw"), "{s}");
    }

    #[test]
    fn guard_body_restores_only_when_the_backup_exists() {
        let b = build_ipv6_guard_body();
        assert!(
            b.starts_with("if [ -f /opt/trusttunnel/vpn.toml.pre-ipv6 ]; then"),
            "{b}"
        );
        let cp = b
            .find("cp -a /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("restore");
        let rm = b
            .find("rm -f /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("remove backup");
        let restart = b
            .find("systemctl --no-block restart trusttunnel")
            .expect("restart");
        assert!(cp < rm && rm < restart, "{b}");
        assert!(
            !b.contains('\''),
            "the body is embedded in sh -c '...': {b}"
        );
        assert!(b.trim_end().ends_with("fi"), "{b}");
    }

    #[test]
    fn confirm_script_stops_the_timer_before_it_removes_the_backup() {
        let s = build_ipv6_confirm("sudo ");
        let stop = s
            .find("systemctl stop tt-ipv6-guard.timer")
            .expect("timer is stopped");
        let rm = s
            .find("rm -f /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("backup is removed");
        let ok = s.find("IPV6_CONFIRMED").expect("prints confirmed");
        assert!(stop < rm && rm < ok, "{s}");
    }

    #[test]
    fn the_server_domain_is_read_and_kept_only_when_it_is_a_real_domain() {
        let script = build_server_domain_read("sudo ");
        assert!(script.contains("/opt/trusttunnel/hosts.toml"), "{script}");
        assert!(script.contains("echo \"HOSTNAME=$TT_HN\""), "{script}");
        assert_eq!(
            parse_server_domain("HOSTNAME=vpn.example.com\n").as_deref(),
            Some("vpn.example.com")
        );
        for bad in [
            "HOSTNAME=",
            "HOSTNAME=trusttunnel.local",
            "HOSTNAME=203.0.113.9",
            "HOSTNAME=a;example.com",
            "",
        ] {
            assert_eq!(parse_server_domain(bad), None, "{bad}");
        }
    }

    #[test]
    fn enable_outcome_serialises_only_counts() {
        let outcome = Ipv6EnableOutcome {
            profiles_updated: 2,
            profiles_failed: 0,
            profiles_unchanged: 1,
            profiles_by_name: 3,
        };
        assert_eq!(
            serde_json::to_string(&outcome).unwrap(),
            r#"{"profilesUpdated":2,"profilesFailed":0,"profilesUnchanged":1,"profilesByName":3}"#
        );
        assert_eq!(
            serde_json::to_value(&outcome)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            4
        );
    }

    /// Whitespace-free body of one production function of this file.
    fn production_fn(header: &str) -> String {
        let source = include_str!("server_ipv6.rs").replace("\r\n", "\n");
        source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half")
            .split(header)
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap_or_else(|| panic!("{header} missing"))
            .to_string()
    }

    #[test]
    fn enable_steps_run_in_order() {
        let body = production_fn("pub async fn server_enable_ipv6(");
        let order = [
            "ipv6_switch_lock(",
            "refuse_while_site_change_pending(",
            "probe_ipv6(",
            "ipv6_enable_plan(",
            "build_ip6tables_open(",
            "build_ipv6_backup_and_guard(",
            "write_vpn_toml_file(",
            "restart_endpoint(",
            "verify_dual_stack(",
            "build_ipv6_confirm(",
            "append_ipv6_address(",
        ];
        let mut last = 0;
        for step in order {
            let at = body
                .find(step)
                .unwrap_or_else(|| panic!("{step} missing from the pipeline"));
            assert!(at >= last, "{step} is out of order");
            last = at;
        }
    }

    #[test]
    fn harness_backup_copies_the_config_and_arms_a_120_second_guard() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, SITE_TOML);
        let run = h.run(&build_ipv6_backup_and_guard("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_BACKUP_OK"), "{run:?}");
        assert_eq!(h.read(IPV6_VPN_BACKUP), SITE_TOML);
        assert_eq!(h.read(VPN_LIVE), SITE_TOML);
        assert!(
            run.called("systemd-run --unit=tt-ipv6-guard --on-active=120"),
            "{run:?}"
        );
        assert!(!h.exists("/opt/trusttunnel/vpn.toml.pre-ipv6.tmp"));
    }

    #[test]
    fn harness_an_existing_backup_with_a_live_guard_refuses_the_new_one() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, SITE_TOML);
        h.write(IPV6_VPN_BACKUP, "older original\n");
        // The guard timer is armed: the backup belongs to a run that is still unfinished.
        h.set_unit("tt-ipv6-guard.timer", true, false);
        let run = h.run(&build_ipv6_backup_and_guard("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_BACKUP_EXISTS"), "{run:?}");
        assert!(!run.printed("IPV6_BACKUP_OK"), "{run:?}");
        assert!(!run.called("systemd-run"), "{run:?}");
        assert_eq!(h.read(IPV6_VPN_BACKUP), "older original\n");
        assert_eq!(h.read(VPN_LIVE), SITE_TOML);
    }

    /// F1 (a): a backup left without a guard (server reboot inside the 120 s window loses the
    /// transient timer, or a rollback was cut off) must not block every later press forever.
    #[test]
    fn harness_a_stale_backup_without_a_guard_is_discarded_and_the_switch_proceeds() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, SITE_TOML);
        h.write(IPV6_VPN_BACKUP, "stale original\n");
        let run = h.run(&build_ipv6_backup_and_guard("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_BACKUP_OK"), "{run:?}");
        assert!(!run.printed("IPV6_BACKUP_EXISTS"), "{run:?}");
        assert_eq!(h.read(IPV6_VPN_BACKUP), SITE_TOML);
        assert!(run.called("systemd-run --unit=tt-ipv6-guard"), "{run:?}");
    }

    #[test]
    fn harness_a_live_guard_service_also_keeps_the_existing_backup() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, SITE_TOML);
        h.write(IPV6_VPN_BACKUP, "older original\n");
        // The timer already fired and its service is restoring right now.
        h.set_unit("tt-ipv6-guard.service", true, false);
        let run = h.run(&build_ipv6_backup_and_guard("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_BACKUP_EXISTS"), "{run:?}");
        assert_eq!(h.read(IPV6_VPN_BACKUP), "older original\n");
    }

    /// F1 (b): a run slower than the guard window lets the guard fire (restore plus backup
    /// removal) after the last good verify round; confirm must then fail, not print success.
    #[test]
    fn harness_confirm_fails_after_the_guard_fired() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        // Guard fired: the timer is gone and the backup was removed.
        let run = h.run(&build_ipv6_confirm("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("IPV6_CONFIRMED"), "{run:?}");
        // Timer gone but a backup somehow left: still not a confirmed switch.
        h.write(IPV6_VPN_BACKUP, SITE_TOML);
        let run = h.run(&build_ipv6_confirm("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("IPV6_CONFIRMED"), "{run:?}");
    }

    #[test]
    fn harness_confirm_with_an_armed_guard_stops_it_and_removes_the_backup() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        h.write(IPV6_VPN_BACKUP, SITE_TOML);
        h.set_unit("tt-ipv6-guard.timer", true, false);
        let run = h.run(&build_ipv6_confirm("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_CONFIRMED"), "{run:?}");
        assert!(!h.exists(IPV6_VPN_BACKUP));
        assert!(!h.unit_active("tt-ipv6-guard.timer"));
        assert_eq!(h.read(VPN_LIVE), OLD_TOML_HOST);
    }

    // ---- rollback (40-31 Task 2) ---------------------------------------------------------------

    const OLD_TOML_HOST: &str = "listen_address = \"[::]:443\"\nhosts = []\n";

    #[test]
    fn rollback_script_orders_restore_guard_stop_backup_removal_and_restart() {
        let s = build_ipv6_rollback("sudo ");
        assert!(
            s.contains("if sudo test -f /opt/trusttunnel/vpn.toml.pre-ipv6; then"),
            "{s}"
        );
        let restore = s
            .find("cp -a /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("restore");
        let restart = s.find("systemd-run --quiet --collect").expect("restart");
        let stop = s
            .find("systemctl stop tt-ipv6-guard.timer")
            .expect("guard stop");
        let rm = s
            .find("rm -f /opt/trusttunnel/vpn.toml.pre-ipv6")
            .expect("backup removal");
        let done = s.rfind("IPV6_ROLLED_BACK").expect("prints rolled back");
        assert!(
            restore < stop && stop < rm && rm < restart && restart < done,
            "{s}"
        );
        assert!(s.contains("exit 1"), "a failed copy exits 1: {s}");
    }

    #[test]
    fn ip6tables_remove_deletes_only_the_tagged_rules_of_one_port() {
        let s = build_ip6tables_remove("sudo ", 443);
        let tag = "-j ACCEPT -m comment --comment trusttunnel-managed";
        for proto in ["tcp", "udp"] {
            let want =
                format!("sudo ip6tables -D INPUT -p {proto} --dport 443 {tag} 2>/dev/null || true");
            assert!(s.lines().any(|l| l == want), "missing {want}: {s}");
        }
        assert_eq!(s.lines().count(), 2, "{s}");
        for line in s.lines().filter(|l| l.contains(" -D ")) {
            assert!(line.contains("--comment trusttunnel-managed"), "{line}");
        }
        for forbidden in ["ufw", "--dport 22", " -F", " -X", " -I ", " -A "] {
            assert!(!s.contains(forbidden), "must not contain {forbidden:?}");
        }
        assert!(!build_ip6tables_remove("", 8443).contains("--dport 443 "));
        assert!(build_ip6tables_remove("", 8443).contains("--dport 8443"));
    }

    #[test]
    fn rollback_restores_the_old_config_with_its_site_table() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        h.write(IPV6_VPN_BACKUP, SITE_TOML);
        h.set_unit("trusttunnel", true, true);
        let run = h.run(&build_ipv6_rollback("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("IPV6_ROLLED_BACK"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), SITE_TOML);
        assert!(h.read(VPN_LIVE).contains("[reverse_proxy]"));
        assert!(!h.exists(IPV6_VPN_BACKUP));
        assert!(run.called("systemd-run --quiet --collect"), "{run:?}");
        assert!(run.called("systemctl stop tt-ipv6-guard.timer"), "{run:?}");
    }

    #[test]
    fn rollback_without_a_backup_changes_nothing() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        let run = h.run(&build_ipv6_rollback("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(!run.printed("IPV6_ROLLED_BACK"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), OLD_TOML_HOST);
        assert!(!run.called("systemctl"), "{run:?}");
    }

    #[test]
    fn rollback_with_a_failed_copy_keeps_the_backup_and_the_guard() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        h.write(IPV6_VPN_BACKUP, SITE_TOML);
        h.fail("cp", "");
        let run = h.run(&build_ipv6_rollback("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("IPV6_ROLLED_BACK"), "{run:?}");
        assert_eq!(h.read(IPV6_VPN_BACKUP), SITE_TOML);
        assert_eq!(h.read(VPN_LIVE), OLD_TOML_HOST);
        assert!(!run.called("systemd-run"), "{run:?}");
        assert!(!run.called("systemctl stop tt-ipv6-guard"), "{run:?}");
    }

    #[test]
    fn guard_restores_only_when_a_backup_exists() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, OLD_TOML_HOST);
        h.write(IPV6_VPN_BACKUP, SITE_TOML);
        let run = h.run(&build_ipv6_guard_body());
        assert_eq!(run.status, 0, "{run:?}");
        assert_eq!(h.read(VPN_LIVE), SITE_TOML);
        assert!(!h.exists(IPV6_VPN_BACKUP));
        assert!(
            run.called("systemctl --no-block restart trusttunnel"),
            "{run:?}"
        );

        let h = ScriptHarness::new().expect("bash is required");
        h.write(VPN_LIVE, OLD_TOML_HOST);
        let run = h.run(&build_ipv6_guard_body());
        assert_eq!(run.status, 0, "{run:?}");
        assert_eq!(h.read(VPN_LIVE), OLD_TOML_HOST);
        assert!(!run.called("systemctl"), "{run:?}");
    }

    #[test]
    fn every_failure_after_the_backup_rolls_back_first() {
        let body = production_fn("pub async fn server_enable_ipv6(");
        let lines: Vec<&str> = body.lines().collect();
        let write_at = lines
            .iter()
            .position(|l| l.contains("write_vpn_toml_file("))
            .expect("the write step");
        let mut guarded = 0;
        for (i, line) in lines.iter().enumerate().skip(write_at) {
            let after_write = ["|config", "|restart", "|verify"]
                .iter()
                .any(|stage| line.contains(&format!("IPV6_ENABLE_FAILED{stage}")));
            if !after_write {
                continue;
            }
            let prev = lines[..i]
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .expect("a line before the return");
            assert!(prev.contains("rollback_ipv6_switch("), "unguarded: {line}");
            guarded += 1;
        }
        assert_eq!(guarded, 4, "write, restart, verify, confirm");
        // A firewall failure removes the half-opened tagged rules first.
        let fw = body
            .find("IPV6_ENABLE_FAILED|firewall")
            .expect("firewall stage");
        assert!(body[..fw].contains("build_ip6tables_remove("), "{body}");
        // A refused backup never restores (it may be the original of an unfinished run).
        let refused = body
            .find("if !backed_up {")
            .expect("the refused-backup branch");
        let write = body.find("write_vpn_toml_file(").expect("the write step");
        let branch = &body[refused..write];
        assert!(!branch.contains("rollback_ipv6_switch("), "{branch}");
        assert!(branch.contains("build_ip6tables_remove("), "{branch}");
    }

    // ---- one switch at a time, no address anywhere (40-31 Task 3) ------------------------------

    #[test]
    fn a_second_switch_waits_for_the_first() {
        let first = acquire_site_lock("203.0.113.77", 22).expect("the first lock is free");
        assert_eq!(
            ipv6_switch_lock("203.0.113.77", 22).err().as_deref(),
            Some("IPV6_ENABLE_FAILED|config")
        );
        // Another host, or another SSH port, is not blocked.
        assert!(ipv6_switch_lock("203.0.113.78", 22).is_ok());
        assert!(ipv6_switch_lock("203.0.113.77", 2222).is_ok());
        drop(first);
        assert!(ipv6_switch_lock("203.0.113.77", 22).is_ok());
    }

    #[test]
    fn enable_errors_are_stable_tokens_without_values() {
        let stages = ["detect", "firewall", "config", "restart", "verify"];
        let source = include_str!("server_ipv6.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half");
        // Every literal error token carries one of the five stages and nothing else.
        let mut found = 0;
        for piece in production.split("IPV6_ENABLE_FAILED|").skip(1) {
            let tail: String = piece
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            if piece.starts_with('{') {
                continue; // the plan stage formatted below
            }
            assert!(stages.contains(&tail.as_str()), "unknown stage {tail:?}");
            assert!(
                piece[tail.len()..].starts_with('"'),
                "a token carries no value after its stage: {piece:.40}"
            );
            found += 1;
        }
        assert!(found >= 8, "the pipeline returns its tokens literally");
        // The one formatted token is fed by the plan, whose Err values are stages.
        let plan = production_fn("pub(crate) fn ipv6_enable_plan(");
        for piece in plan.split("Err(\"").skip(1) {
            let stage = piece.split('"').next().unwrap();
            assert!(stages.contains(&stage), "plan stage {stage:?}");
        }
        let body = production_fn("pub async fn server_enable_ipv6(");
        assert!(body.contains("format!(\"IPV6_ENABLE_FAILED|{stage}\")"));
    }

    #[test]
    fn the_switch_never_logs_and_reads_only_quietly() {
        for header in [
            "pub async fn server_enable_ipv6(",
            "async fn verify_dual_stack(",
            "async fn rollback_ipv6_switch(",
        ] {
            let body = production_fn(header);
            let echoing = body.replace("exec_command_quiet(", "");
            assert!(!echoing.contains("exec_command("), "{header} reads aloud");
            for forbidden in ["emit_log", "log::", "eprintln!", "println!", "dbg!"] {
                assert!(!body.contains(forbidden), "{header} has {forbidden}");
            }
            // No format! template may interpolate the address (only the plan stage, the port
            // and the sudo prefix are allowed in).
            for line in body.lines().filter(|l| l.contains("format!(")) {
                let template = line.split('"').nth(1).unwrap_or("");
                for hole in ["{v6", "{probe", "{addr", "{raw", "{new_toml"] {
                    assert!(!template.contains(hole), "{header}: {line}");
                }
            }
        }
    }
}
