//! Egress-interface guard: make the connect immune to OTHER installed network/VPN software.
//!
//! # The defect this works around
//!
//! The C++ core picks, ONCE per process, the single Windows interface every handshake socket is
//! bound to. The picker lives in the `native_libs_common` conan dependency
//! (`utils::win_detect_active_if`, wrapped at `net/src/utils.cpp:598`, called from
//! `trusttunnel/src/auto_network_monitor.cpp:71` and again by `set_system_dns`,
//! `trusttunnel/src/client.cpp:229`). Its algorithm (read from the conan cache source):
//!
//!   1. "physical" adapters := `IfType ∈ {6 Ethernet, 71 Wi-Fi, 243/244 WWAN}` AND
//!      `OperStatus ∈ {Up, Dormant}` AND has a unicast address (`is_physical_adapter`); BOTH the
//!      IPv4 and IPv6 interface indices of each such adapter are recorded;
//!   2. ∩ interfaces holding ANY default route (`0.0.0.0/0` or `::/0`) — the route's OWN metric is
//!      never read (`get_default_route_ifs`);
//!   3. winner := lowest **interface** metric per family, `row.Connected` required
//!      (`get_min_metric_if`); a tie between families is awarded to IPv6.
//!
//! Nothing there branches on the Windows version, and no gateway/reachability check is made. A
//! Hamachi-class virtual NIC — **Radmin VPN** is the confirmed real-world case — registers as
//! `IfType 6` Ethernet, is kept `Up` by its boot-started service even when the product's GUI is
//! closed, and (being "fast") gets a low auto interface metric. It therefore wins the pick, and the
//! core then hard-binds every location ping to it (`bind()` to that adapter's source address +
//! `IP_UNICAST_IF`, `net/src/os_tunnel_win.cpp:521-577`). The pings black-hole →
//! `Failed to ping location` ×5 → `Error: 9 Number of connection attempts exceeded`, while the
//! WinTUN adapter itself came up fine. Windows' own routing never makes this mistake because it
//! sums route+interface metric; the core looks at the interface metric alone.
//!
//! Empirically confirmed by the owner: uninstalling the Radmin VPN drivers (product not even
//! running) flipped the connect from always-fail to working. This is NOT a Windows-10 bug — it is
//! machine-correlated; a Win11 box with such an adapter is affected identically.
//!
//! # The fix
//!
//! `[listener.tun] bound_if` already exists in the core's config and, when set, **disables the
//! auto-detection entirely** (`auto_network_monitor.cpp:54-66`); on Windows it accepts a plain
//! decimal interface index (`:39-44`). So we ask Windows itself which interface reaches the server
//! (`GetBestInterfaceEx`, the same lookup the OS routing uses) and pass that index down.
//!
//! Two honest limits of the `bound_if` contract, so nobody later relies on more than it gives
//! (`auto_network_monitor.cpp:33-46`): only a NON-NUMERIC value fails fast — a numeric index for an
//! adapter that has since vanished is accepted and stored unchecked, so a stale index costs one
//! failed connect cycle before the supervisor respawns and recomputes; and with `bound_if` set the
//! core stops following network changes, so an overridden session does not adapt to Wi-Fi→Ethernet
//! roaming until it respawns. Both are acceptable because on Windows the core has no live
//! re-detection to lose in the first place, and we recompute at every connect and every respawn.
//!
//! Safety gate: we inject ONLY when our answer differs from what the core's algorithm could pick
//! (replicated below). When they provably agree — the healthy majority — nothing is written and the
//! spawned config is byte-identical to today, so a machine that connects now structurally cannot
//! regress. The override goes to a THROWAWAY COPY; the user's real `.toml` is never modified.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Interface descriptions of the adapters of other VPN programs, which have no business being the
/// machine's Internet egress. Matched case-insensitively against the adapter description, like
/// [`VM_ADAPTER_PATTERNS`]. Neither list makes the egress decision itself (that is
/// destination-driven, so it needs no vendor list and covers products we have never heard of): they
/// serve the log, and [`WaysOut::none`], because such an adapter stays up without any network.
const VPN_ADAPTER_PATTERNS: &[&str] = &[
    "radmin",
    "famatech",
    "hamachi",
    "logmein",
    "zerotier",
    "tailscale",
    "wireguard",
    "wintun",
    "tap-windows",
    "openvpn",
    "amnezia",
    "anyconnect",
    "nordlynx",
    "proton",
    "surfshark",
    "expressvpn",
];

/// Interface descriptions of the adapters of virtual machines. Most lead nowhere, but a PC behind an
/// external Hyper-V switch really goes out through one.
const VM_ADAPTER_PATTERNS: &[&str] = &[
    "virtualbox",
    "vmware",
    "hyper-v",
    "virtual ethernet",
    "vethernet",
    "npcap",
];

/// The products among [`VM_ADAPTER_PATTERNS`]. An adapter of theirs may hold the default route, in a
/// guest it always does, and it is never another VPN. The general words "virtual ethernet" are left
/// out on purpose: some VPN programs use them.
const VM_PRODUCT_PATTERNS: &[&str] = &["virtualbox", "vmware", "hyper-v", "npcap"];

/// Does an adapter description hold one of the patterns?
fn describes(description: &str, patterns: &[&str]) -> bool {
    let lower = description.to_lowercase();
    patterns.iter().any(|pattern| lower.contains(pattern))
}

/// The core's sentinel for "no metric found" (`NL_MAX_METRIC_COMPONENT`).
#[cfg(windows)]
const NL_MAX_METRIC_COMPONENT: u32 = 0x7FFF_FFFF;

/// Serial number for override files, so two overlapping spawns of this process can never write the
/// same path. The file name also carries the process id: the protected runtime folder is
/// machine-wide, so apps running in two Windows sessions share it.
static OVERRIDE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Subdirectory (under the portable data dir) for throwaway runtime files.
///
/// It MUST NOT be the data-dir root: `commands::manifest` treats that root as the source of truth
/// for server cards and adopts every config-shaped `.toml` it finds there (`looks_like_config` +
/// the adopt loop). An override copy dropped in the root would show up as a phantom duplicate
/// server card carrying the endpoint password, and deleting the card would delete a file the next
/// connect recreates. `read_dir` there is non-recursive, so a subdirectory is invisible to both the
/// adoption scan and the folder watcher.
const RUNTIME_SUBDIR: &str = "runtime";

/// What we learned about this machine's egress, and what we decided to do about it.
#[derive(Debug, Clone, Default)]
pub struct EgressDecision {
    /// The interface Windows itself would use to reach the server (`GetBestInterfaceEx`).
    pub best_if: Option<u32>,
    /// Every index the core's algorithm COULD pick. Usually one; more than one when interfaces tie
    /// on metric, where the core's winner depends on hash-set iteration order and is therefore not
    /// predictable. `{0}` mirrors the core's "detection failed" result.
    pub core_picks: HashSet<u32>,
    /// The index to write as `bound_if`, when an override is warranted.
    pub inject: Option<u32>,
    /// Foreign virtual adapters found holding a default route (descriptions, for the log).
    pub suspects: Vec<String>,
}

// ─── Windows implementation ──────────────────────────────────────────────────────────────────

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetBestInterfaceEx, GetIfEntry2, GetIpForwardTable2,
        GetIpInterfaceEntry, InitializeIpInterfaceEntry, GAA_FLAG_INCLUDE_GATEWAYS,
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
        MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    };

    /// `IfType` values the core accepts as "physical" (`is_physical_adapter`). Note that virtual
    /// NDIS miniports (Radmin, Hamachi, host-only adapters…) all report `6` — which is exactly why
    /// the core's filter fails to exclude them.
    const PHYSICAL_IF_TYPES: [u32; 4] = [6, 71, 243, 244];
    /// `IfOperStatusUp` / `IfOperStatusDormant`.
    const OPER_STATUS_UP: i32 = 1;
    const OPER_STATUS_DORMANT: i32 = 5;
    /// `ERROR_BUFFER_OVERFLOW` — the expected result of the sizing call.
    const ERROR_BUFFER_OVERFLOW: u32 = 111;

    /// One adapter, reduced to the fields the core's algorithm (and our logging) cares about.
    pub struct AdapterRow {
        /// IPv4 interface index (`IfIndex`); `0` when the adapter is not IPv4-bound.
        pub index: u32,
        /// IPv6 interface index (`Ipv6IfIndex`); `0` when not IPv6-bound. The core records BOTH, so
        /// omitting this would make our replica blind to an IPv6-only foreign adapter.
        pub ipv6_index: u32,
        pub if_type: u32,
        pub oper_status: i32,
        pub has_unicast: bool,
        pub has_gateway: bool,
        pub description: String,
        /// The connection name Windows shows the user (what `Get-NetAdapter` calls `Name`). Ours is
        /// `TrustTunnel (<host>)`, which is how we tell our own tunnel from a foreign one — the
        /// DESCRIPTION cannot do that job, because WireGuard ships the very same `wintun` driver and
        /// therefore the same description as us.
        pub friendly_name: String,
        /// The GUID in braces under which the registry keeps the settings of the adapter.
        pub guid: String,
        pub dns: Vec<String>,
        /// The network profile GUID Windows keeps per network (`NetworkGuid`), laid out
        /// little-endian. All zero when the adapter has none. Read by `net_identity` as the
        /// fallback network identifier when the gateway MAC is unknown.
        pub network_guid: [u8; 16],
    }

    impl AdapterRow {
        /// Faithful port of the dependency's `is_physical_adapter`.
        pub fn is_physical(&self) -> bool {
            PHYSICAL_IF_TYPES.contains(&self.if_type) && self.is_up() && self.has_unicast
        }

        pub fn is_up(&self) -> bool {
            self.oper_status == OPER_STATUS_UP || self.oper_status == OPER_STATUS_DORMANT
        }

        /// Does this adapter own `index` under either address family?
        pub fn owns(&self, index: u32) -> bool {
            (self.index != 0 && self.index == index)
                || (self.ipv6_index != 0 && self.ipv6_index == index)
        }

        pub fn looks_virtual(&self) -> bool {
            self.is_of_another_vpn() || describes(&self.description, VM_ADAPTER_PATTERNS)
        }

        pub fn is_of_another_vpn(&self) -> bool {
            describes(&self.description, VPN_ADAPTER_PATTERNS)
        }

        /// The network card of a virtual machine, or the switch such machines hang on.
        pub fn is_of_a_virtual_machine(&self) -> bool {
            !self.is_of_another_vpn() && describes(&self.description, VM_PRODUCT_PATTERNS)
        }

        /// Is this OUR tunnel adapter? Matched on the connection NAME (`TrustTunnel (<host>)`),
        /// never the description: our description is plain `wintun Tunnel`, which WireGuard also
        /// produces because it ships the same driver — excluding by description would hide a
        /// genuine WireGuard conflict. Once our tunnel is up it holds the default route, so without
        /// this it would report itself as a foreign adapter.
        pub fn is_own_tunnel(&self) -> bool {
            self.friendly_name.to_lowercase().contains("trusttunnel")
        }
    }

    fn wide_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: Windows hands us NUL-terminated UTF-16; we walk to the terminator.
        unsafe {
            let mut len = 0usize;
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    fn ansi_to_string(p: *const u8) -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: Windows hands us a NUL-terminated string.
        let text = unsafe { std::ffi::CStr::from_ptr(p.cast()) };
        text.to_string_lossy().into_owned()
    }

    /// Render a `SOCKADDR` as a plain IP string (no port). Only v4/v6 are recognised.
    fn sockaddr_to_ip(sa: *const SOCKADDR) -> Option<String> {
        if sa.is_null() {
            return None;
        }
        // SAFETY: we only read the family, then the matching concrete struct.
        unsafe {
            match (*sa).sa_family {
                f if f == AF_INET => {
                    let v4 = &*(sa as *const SOCKADDR_IN);
                    let b = v4.sin_addr.S_un.S_addr.to_ne_bytes();
                    Some(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string())
                }
                f if f == AF_INET6 => {
                    let v6 = &*(sa as *const SOCKADDR_IN6);
                    Some(std::net::Ipv6Addr::from(v6.sin6_addr.u.Byte).to_string())
                }
                _ => None,
            }
        }
    }

    fn guid_bytes(g: &windows_sys::core::GUID) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..4].copy_from_slice(&g.data1.to_le_bytes());
        out[4..6].copy_from_slice(&g.data2.to_le_bytes());
        out[6..8].copy_from_slice(&g.data3.to_le_bytes());
        out[8..].copy_from_slice(&g.data4);
        out
    }

    /// Enumerate adapters with the same flags the core uses — EXCEPT that we keep DNS servers
    /// (the core passes `GAA_FLAG_SKIP_DNS_SERVER`; we surface them in the diagnostic dump).
    pub fn enumerate_adapters() -> Vec<AdapterRow> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_INCLUDE_GATEWAYS;
        let mut size: u32 = 0;
        // SAFETY: documented two-call pattern — first call sizes the buffer, second fills it. The
        // backing store is a `Vec<u64>` (not `Vec<u8>`) so the allocation is 8-byte aligned as
        // `IP_ADAPTER_ADDRESSES_LH` requires; relying on the allocator to over-align a `u8` buffer
        // would be an implementation detail, not a guarantee.
        unsafe {
            if GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut size,
            ) != ERROR_BUFFER_OVERFLOW
            {
                return Vec::new();
            }
            let mut buf: Vec<u64> = vec![0; (size as usize).div_ceil(8)];
            let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            if GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), head, &mut size) != 0
            {
                return Vec::new();
            }
            let mut out = Vec::new();
            let mut cur = head;
            while !cur.is_null() {
                let a = &*cur;
                let mut dns = Vec::new();
                let mut d = a.FirstDnsServerAddress;
                while !d.is_null() {
                    if let Some(ip) = sockaddr_to_ip((*d).Address.lpSockaddr) {
                        dns.push(ip);
                    }
                    d = (*d).Next;
                }
                out.push(AdapterRow {
                    index: a.Anonymous1.Anonymous.IfIndex,
                    ipv6_index: a.Ipv6IfIndex,
                    if_type: a.IfType,
                    oper_status: a.OperStatus,
                    has_unicast: !a.FirstUnicastAddress.is_null(),
                    has_gateway: !a.FirstGatewayAddress.is_null(),
                    description: wide_to_string(a.Description),
                    friendly_name: wide_to_string(a.FriendlyName),
                    guid: ansi_to_string(a.AdapterName),
                    dns,
                    network_guid: guid_bytes(&a.NetworkGuid),
                });
                cur = a.Next;
            }
            out
        }
    }

    /// Total bytes received and sent on the interface with this index since it came up, or `None`
    /// when the interface is gone or the call fails.
    fn octets_of(index: u32) -> Option<(u64, u64)> {
        // SAFETY: `MIB_IF_ROW2` is plain data, so the all-zero value is valid. `GetIfEntry2` reads
        // `InterfaceIndex` from the row we pass and fills the rest only when it returns 0.
        unsafe {
            let mut row: MIB_IF_ROW2 = std::mem::zeroed();
            row.InterfaceIndex = index;
            if GetIfEntry2(&mut row) == 0 {
                Some((row.InOctets, row.OutOctets))
            } else {
                None
            }
        }
    }

    /// The Windows read behind `own_tunnel_octets`.
    ///
    /// `cached_index` keeps the interface index between reads, so the steady state is one cheap
    /// `GetIfEntry2` call. When no index is cached or the cached one no longer reads (the adapter
    /// was re-created with a new index), the adapter is looked up again by its connection name and
    /// the read is retried once. `None` means "cannot tell": the caller then treats the probe
    /// exactly as it did before the rule existed. Nothing is logged here.
    pub fn read_own_tunnel_octets(cached_index: &mut Option<u32>) -> Option<(u64, u64)> {
        if let Some(index) = *cached_index {
            if let Some(octets) = octets_of(index) {
                return Some(octets);
            }
            *cached_index = None;
        }
        let adapters = enumerate_adapters();
        // A leftover adapter of ours that is down must not shadow the live one.
        let own = adapters
            .iter()
            .filter(|a| a.is_own_tunnel())
            .find(|a| a.oper_status == OPER_STATUS_UP)
            .or_else(|| adapters.iter().find(|a| a.is_own_tunnel()))?;
        let index = if own.index != 0 {
            own.index
        } else {
            own.ipv6_index
        };
        if index == 0 {
            return None;
        }
        let octets = octets_of(index)?;
        *cached_index = Some(index);
        Some(octets)
    }

    /// Every interface index the core would treat as "physical" — BOTH families, zeros skipped,
    /// exactly like the dependency's `win_get_physical_interfaces`.
    pub fn physical_indices(adapters: &[AdapterRow]) -> HashSet<u32> {
        let mut set = HashSet::new();
        for a in adapters.iter().filter(|a| a.is_physical()) {
            if a.index != 0 {
                set.insert(a.index);
            }
            if a.ipv6_index != 0 {
                set.insert(a.ipv6_index);
            }
        }
        set
    }

    /// Interfaces holding a default route, per family — faithful port of `get_default_route_ifs`
    /// (any `0.0.0.0/0` / `::/0` row counts; the route's own metric is deliberately NOT considered,
    /// exactly like the core, so that our replica reproduces the core's candidate set).
    pub fn default_route_ifs() -> (HashSet<u32>, HashSet<u32>) {
        (
            collect_default_routes(AF_INET),
            collect_default_routes(AF_INET6),
        )
    }

    fn collect_default_routes(family: u16) -> HashSet<u32> {
        let mut set = HashSet::new();
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIpForwardTable2 allocates; we read NumEntries rows then FreeMibTable exactly
        // once. `Table` is a flexible array member declared as `[T; 1]`, so we take its address
        // rather than a reference to the 1-element array (whose provenance would not cover row 1+).
        unsafe {
            if GetIpForwardTable2(family, &mut table) != 0 || table.is_null() {
                return set;
            }
            let n = (*table).NumEntries as usize;
            let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IPFORWARD_ROW2;
            for i in 0..n {
                let row = &*rows.add(i);
                if row.DestinationPrefix.PrefixLength == 0 {
                    set.insert(row.InterfaceIndex);
                }
            }
            FreeMibTable(table as *const c_void);
        }
        set
    }

    /// `(metric, connected)` for one interface+family — the input to `get_min_metric_if`.
    fn interface_metric(family: u16, index: u32) -> Option<(u32, bool)> {
        let mut row: MIB_IPINTERFACE_ROW = unsafe { std::mem::zeroed() };
        // SAFETY: documented Initialize→fill-keys→Get pattern.
        unsafe {
            InitializeIpInterfaceEntry(&mut row);
            row.Family = family;
            row.InterfaceIndex = index;
            if GetIpInterfaceEntry(&mut row) != 0 {
                return None;
            }
        }
        Some((row.Metric, row.Connected != 0))
    }

    /// `get_min_metric_if`, but returning EVERY candidate tied at the minimum metric rather than
    /// one winner.
    ///
    /// The dependency keeps the first candidate seen with a strictly-smaller metric while iterating
    /// an `unordered_set`, so when two interfaces tie the winner depends on hash iteration order —
    /// unpredictable from the outside. Ties are common, not exotic: Windows assigns bucketed
    /// automatic metrics (e.g. 25 for every link ≥200 Mb), so a virtual NIC and the real NIC
    /// routinely share one. Returning the whole tied set lets the caller treat an ambiguous pick as
    /// "cannot prove agreement" instead of guessing — guessing wrong in the "agree" direction would
    /// silently skip the fix on exactly the machines that need it.
    fn min_metric_candidates(candidates: &HashSet<u32>, family: u16) -> (u32, HashSet<u32>) {
        let mut min = NL_MAX_METRIC_COMPONENT;
        let mut winners: HashSet<u32> = HashSet::new();
        for &i in candidates {
            if let Some((metric, connected)) = interface_metric(family, i) {
                if !connected {
                    continue;
                }
                if metric < min {
                    min = metric;
                    winners.clear();
                    winners.insert(i);
                } else if metric == min {
                    winners.insert(i);
                }
            }
        }
        (min, winners)
    }

    /// Every index `utils::win_detect_active_if()` could return on this machine.
    ///
    /// Mirrors the dependency step for step, except that a metric tie yields the whole tied set
    /// (see `min_metric_candidates`). `{0}` is the core's own "detection failed" outcome.
    pub fn possible_core_picks(adapters: &[AdapterRow]) -> HashSet<u32> {
        let physical = physical_indices(adapters);
        if physical.is_empty() {
            return HashSet::from([0]);
        }
        let (mut v4, mut v6) = default_route_ifs();
        v4.retain(|i| physical.contains(i));
        v6.retain(|i| physical.contains(i));

        let (min_v4, win_v4) = min_metric_candidates(&v4, AF_INET);
        let (min_v6, win_v6) = min_metric_candidates(&v6, AF_INET6);
        if min_v4 == NL_MAX_METRIC_COMPONENT && min_v6 == NL_MAX_METRIC_COMPONENT {
            return HashSet::from([0]);
        }
        // The core returns the v4 winner ONLY when v4's metric is strictly smaller; every other
        // case (including an exact tie between families) returns the v6 winner. Replicate that
        // asymmetry rather than "improving" it.
        if min_v4 < min_v6 {
            win_v4
        } else {
            win_v6
        }
    }

    /// Ask Windows which interface reaches `ip` — the same routing decision the OS itself makes
    /// (route metric + interface metric), which is what the core's picker fails to do.
    pub fn best_interface_for(ip: IpAddr) -> Option<u32> {
        let mut index: u32 = 0;
        // SAFETY: we build a properly-sized sockaddr for the address family and pass it by pointer.
        let rc = unsafe {
            match ip {
                IpAddr::V4(v4) => {
                    let mut sa: SOCKADDR_IN = std::mem::zeroed();
                    sa.sin_family = AF_INET;
                    sa.sin_addr.S_un.S_addr = u32::from_ne_bytes(v4.octets());
                    GetBestInterfaceEx(&sa as *const _ as *const SOCKADDR, &mut index)
                }
                IpAddr::V6(v6) => {
                    let mut sa: SOCKADDR_IN6 = std::mem::zeroed();
                    sa.sin6_family = AF_INET6;
                    sa.sin6_addr.u.Byte = v6.octets();
                    GetBestInterfaceEx(&sa as *const _ as *const SOCKADDR, &mut index)
                }
            }
        };
        if rc == 0 && index != 0 {
            Some(index)
        } else {
            None
        }
    }
}

// ─── Non-Windows stubs (the whole guard is a Windows concern) ────────────────────────────────

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub struct AdapterRow {
        pub index: u32,
        pub ipv6_index: u32,
        pub if_type: u32,
        pub description: String,
        pub friendly_name: String,
        pub guid: String,
        pub has_unicast: bool,
        pub has_gateway: bool,
        pub dns: Vec<String>,
        pub network_guid: [u8; 16],
    }
    impl AdapterRow {
        pub fn is_physical(&self) -> bool {
            false
        }
        pub fn is_up(&self) -> bool {
            false
        }
        pub fn owns(&self, _index: u32) -> bool {
            false
        }
        pub fn looks_virtual(&self) -> bool {
            false
        }
        pub fn is_of_another_vpn(&self) -> bool {
            false
        }
        pub fn is_of_a_virtual_machine(&self) -> bool {
            false
        }
        pub fn is_own_tunnel(&self) -> bool {
            false
        }
    }
    pub fn enumerate_adapters() -> Vec<AdapterRow> {
        Vec::new()
    }
    pub fn read_own_tunnel_octets(_cached_index: &mut Option<u32>) -> Option<(u64, u64)> {
        None
    }
    pub fn physical_indices(_adapters: &[AdapterRow]) -> HashSet<u32> {
        HashSet::new()
    }
    pub fn default_route_ifs() -> (HashSet<u32>, HashSet<u32>) {
        (HashSet::new(), HashSet::new())
    }
    pub fn possible_core_picks(_adapters: &[AdapterRow]) -> HashSet<u32> {
        HashSet::from([0])
    }
    pub fn best_interface_for(_ip: IpAddr) -> Option<u32> {
        None
    }
}

// The adapter list is the one place that already knows which interfaces are physical, virtual or
// our own tunnel; `net_identity` reuses it instead of keeping a second copy of those rules.
pub(crate) use imp::{default_route_ifs, enumerate_adapters, AdapterRow};

/// The adapters this PC goes out through, the way a core sees them. A core asks Windows once, at its
/// start, and keeps the answer. Without an adapter it ends at once, before any block of its own
/// stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WaysOut {
    /// Every physical adapter with a default route.
    all: HashSet<u32>,
    /// The one a core that starts now takes; several where Windows ranks them alike.
    choice: HashSet<u32>,
    /// Is there a network behind them ([`a_network_is_there`])?
    network: bool,
    /// Does the PC go out through an adapter of its own and not only through one of another VPN
    /// program ([`goes_out_by_itself`])? A core that starts while the own adapter still waits for
    /// its address gets the other program's one and keeps it.
    routed: bool,
    /// The one a core was told to take (`bound_if`). It stays there whatever Windows prefers later.
    bound: Option<u32>,
}

/// An adapter that a core may be bound to, and that is not another VPN program's: that one is up
/// and has a route to everywhere also when Wi-Fi is off.
fn is_an_own_way(adapter: &imp::AdapterRow) -> bool {
    adapter.is_physical() && !adapter.is_of_another_vpn()
}

/// Does an adapter of this PC lead to a network? The one of another VPN program does not by itself:
/// it is up and holds a default route also when Wi-Fi is off. An adapter of a virtual machine does
/// only with a default route, a real one always: a VPN program may have taken its route away.
fn a_network_is_there(adapters: &[imp::AdapterRow], default_routes: &HashSet<u32>) -> bool {
    adapters
        .iter()
        .filter(|a| is_an_own_way(a))
        .any(|a| !a.looks_virtual() || default_routes.iter().any(|index| a.owns(*index)))
}

/// Does an adapter of this PC hold the default route that a core dials over? That is the IPv4 one
/// where a physical adapter has it: servers are dialled over IPv4 first, and an own IPv6 route beside
/// the IPv4 route of another VPN program does not carry them.
fn goes_out_by_itself(
    adapters: &[imp::AdapterRow],
    physical: &HashSet<u32>,
    v4: &HashSet<u32>,
    v6: &HashSet<u32>,
) -> bool {
    let dialled = if v4.is_disjoint(physical) { v6 } else { v4 };
    adapters
        .iter()
        .filter(|a| is_an_own_way(a))
        .any(|a| dialled.iter().any(|index| a.owns(*index)))
}

impl WaysOut {
    pub(crate) fn now() -> Self {
        let adapters = imp::enumerate_adapters();
        let mut choice = imp::possible_core_picks(&adapters);
        // The core's own word for «found nothing».
        choice.remove(&0);
        let physical = imp::physical_indices(&adapters);
        let (v4, v6) = imp::default_route_ifs();
        let all: HashSet<u32> = v4
            .union(&v6)
            .copied()
            .filter(|index| physical.contains(index))
            .collect();
        Self {
            network: a_network_is_there(&adapters, &all),
            routed: goes_out_by_itself(&adapters, &physical, &v4, &v6),
            all,
            choice,
            bound: None,
        }
    }

    /// Would a core that starts now find no adapter, or only one without a network behind it?
    pub(crate) fn none(&self) -> bool {
        self.choice.is_empty() || !self.network
    }

    /// The core of these ways out was started with this `bound_if`.
    pub(crate) fn bind(&mut self, index: Option<u32>) {
        self.bound = index;
    }

    /// Does a core that was started with `self` sit on the wrong adapter `now`? Its own one leads
    /// nowhere any more, or Windows prefers one that was not there at its start (a cable plugged
    /// in). Two adapters that only change their rank do not count. A core that was told its adapter
    /// is judged by that one alone: the adapter Windows ranks first may be another VPN's, which
    /// stays whatever happens to the network. While the PC has no way out of its own, a new adapter
    /// that Windows prefers is no reason either: it does not lead to the server.
    pub(crate) fn left_behind(&self, now: &Self) -> bool {
        if now.none() {
            return false;
        }
        // Without a route of its own the PC goes out through another VPN only. The own adapter waits
        // for its address then: a core on it comes back with it, and a new one would take the other
        // program's adapter. A core that was started meanwhile sits on that one.
        if self.routed != now.routed {
            return now.routed;
        }
        match self.bound {
            Some(own) => self.all.contains(&own) && !now.all.contains(&own),
            None => {
                self.choice.is_disjoint(&now.all)
                    || (now.routed && now.choice.is_disjoint(&self.all))
            }
        }
    }
}

/// Bytes received so far on the app's own tunnel adapter (`InOctets`), for the busy-tunnel rule
/// (D-16). `cached_index` keeps the interface index between reads. `None` means "cannot tell"
/// (no own adapter, the call failed, or this is not Windows); the caller then judges a probe
/// exactly as it did before the rule existed.
pub(crate) fn own_tunnel_in_octets(cached_index: &mut Option<u32>) -> Option<u64> {
    own_tunnel_octets(cached_index).map(|(received, _)| received)
}

/// Bytes received and sent so far on the app's own tunnel adapter; `None` as above.
pub(crate) fn own_tunnel_octets(cached_index: &mut Option<u32>) -> Option<(u64, u64)> {
    imp::read_own_tunnel_octets(cached_index)
}

// ─── Decision ────────────────────────────────────────────────────────────────────────────────

/// In-tunnel resolvers pinned when we override on a machine whose DNS bootstrap is poisoned.
///
/// Public resolvers ON PURPOSE: `dns_upstreams` are reached THROUGH the tunnel, so pinning the
/// machine's own LAN servers (`192.168.x.1`, an RA link-local…) would be unreachable from the
/// server side and would trade a broken connect for a connected-but-no-DNS session.
const FALLBACK_DNS: &[&str] = &["tls://1.1.1.1", "tls://8.8.8.8"];

/// The whole override decision, as a pure function so every branch is unit-testable without a live
/// network stack.
///
/// Returns `Some(index)` — the value to write as `bound_if` — ONLY when all three hold:
/// * Windows gave us an answer for "which interface reaches the server" (`best_if`);
/// * that interface is one the core itself would treat as a real egress (`best_is_usable`) — this
///   rejects a tunnel/loopback answer, which as `bound_if` would be a routing loop;
/// * agreement with the core cannot be PROVEN, i.e. the set of indices the core could pick is not
///   exactly `{best_if}`. Requiring proof (rather than "differs from our single guess") is what
///   makes a metric tie — where the core's winner is genuinely unpredictable — resolve towards
///   fixing the machine instead of silently skipping it. `{0}` (detection failed) is never equal to
///   a real index, so it too resolves towards injecting.
fn should_inject(
    best_if: Option<u32>,
    best_is_usable: bool,
    core_picks: &HashSet<u32>,
) -> Option<u32> {
    let best = best_if?;
    if !best_is_usable {
        return None;
    }
    let provably_agrees = core_picks.len() == 1 && core_picks.contains(&best);
    if provably_agrees {
        None
    } else {
        Some(best)
    }
}

/// The adapters that can actually steal the core's egress pick: a FOREIGN (not ours) virtual NIC
/// that the core's own filter would accept as "physical" AND that holds a default route.
///
/// All three conditions matter. Without the physical-by-IfType filter we would list adapters the
/// core could never choose; without the default-route condition we would list every virtual NIC on
/// the machine, most of which are idle and harmless; and without the own-tunnel exclusion we would
/// report ourselves the moment our tunnel comes up and takes the default route.
fn foreign_rows<'a>(
    adapters: &'a [imp::AdapterRow],
    route_v4: &'a HashSet<u32>,
    route_v6: &'a HashSet<u32>,
) -> impl Iterator<Item = &'a imp::AdapterRow> {
    adapters
        .iter()
        .filter(|a| a.is_physical() && a.looks_virtual() && !a.is_own_tunnel())
        .filter(move |a| {
            route_v4.contains(&a.index)
                || route_v6.contains(&a.index)
                || route_v6.contains(&a.ipv6_index)
        })
}

/// Foreign VPN-ish adapters currently able to hijack our egress, by the name Windows shows the user.
///
/// The list behind the UI's second-VPN banner (`commands::vpn::detect_conflicting_adapters`): what
/// the connect-time egress guard suspects ([`foreign_rows`]), without the network cards of virtual
/// machines. Such a card can be the only way out of the PC, so the guard has to know it, but to call
/// it another VPN is wrong (SECOND-VPN-VM-01). The banner
/// used to run its own PowerShell scan with a substring match on
/// `WireGuard|Wintun|TAP-Windows|tun|Amnezia|OpenVPN`, which was wrong in three ways at once: the
/// bare `tun` matched Windows' own hidden `… Tunneling Adapter` pseudo-devices and any description
/// that merely contained those letters; it fired on adapters that were merely INSTALLED and idle
/// (an `OpenVPN Data Channel Offload` driver is not a running client); and it could not match the
/// one product that provably breaks connects — Radmin VPN's adapter contains none of those words.
/// Reading the names through `GetAdaptersAddresses` (UTF-16) also fixes the mojibake the PowerShell
/// path produced for non-ASCII names, since its stdout is the console codepage, not UTF-8.
pub fn foreign_adapters_on_default_route() -> Vec<String> {
    let adapters = imp::enumerate_adapters();
    let (route_v4, route_v6) = imp::default_route_ifs();
    names_of_other_vpns(&adapters, &route_v4, &route_v6)
}

fn names_of_other_vpns(
    adapters: &[imp::AdapterRow],
    route_v4: &HashSet<u32>,
    route_v6: &HashSet<u32>,
) -> Vec<String> {
    foreign_rows(adapters, route_v4, route_v6)
        .filter(|a| !a.is_of_a_virtual_machine())
        .map(|a| {
            if a.friendly_name.is_empty() {
                a.description.clone()
            } else {
                a.friendly_name.clone()
            }
        })
        .collect()
}

/// Does this PC reach `server` through an adapter of its own? A server in the home network or behind
/// a route of its own has one without any default route, and [`decide`] names it to the core.
/// `server` may look up a name, so it is asked only where some adapter is up.
pub(crate) fn leads_to(server: impl FnOnce() -> Option<IpAddr>) -> bool {
    let adapters = imp::enumerate_adapters();
    adapters.iter().any(is_an_own_way)
        && server()
            .and_then(imp::best_interface_for)
            .is_some_and(|index| goes_an_own_way(index, &adapters))
}

fn goes_an_own_way(index: u32, adapters: &[imp::AdapterRow]) -> bool {
    adapters.iter().any(|a| a.owns(index) && is_an_own_way(a))
}

/// Inspect this machine and decide whether the core needs its egress interface pinned.
///
/// `server_ip` is the resolved dial address of the server we are about to connect to. Without it we
/// cannot ask "which interface reaches the server", so no override is made (behaviour as today).
pub fn decide(server_ip: Option<IpAddr>) -> EgressDecision {
    let adapters = imp::enumerate_adapters();
    let (route_v4, route_v6) = imp::default_route_ifs();
    let core_picks = imp::possible_core_picks(&adapters);

    // Suspicious = a virtual/VPN-ish adapter that the core WOULD consider (physical-by-IfType and
    // holding a default route). A virtual adapter without a default route can never win the pick,
    // so flagging it would be noise. This drives LOGGING only — never the decision.
    let suspects: Vec<String> = foreign_rows(&adapters, &route_v4, &route_v6)
        .map(|a| format!("{} (if {})", a.description, a.index))
        .collect();

    let best_if = server_ip.and_then(imp::best_interface_for);

    // The OS answer is only USABLE as `bound_if` if it names an interface the core itself would
    // consider a real egress (its own `is_physical_adapter` set). This guard is not cosmetic: a
    // live smoke test on the dev machine had `GetBestInterfaceEx` return the WINTUN TUNNEL
    // (`IfType 53`) while a tunnel was up — pinning that would bind the handshake to the tunnel
    // being established, i.e. a routing loop. It also rules out loopback (`IfType 24`). When the OS
    // best route is not a physical adapter we make NO override (behaviour exactly as today) rather
    // than guessing a replacement.
    let best_is_usable = best_if
        .and_then(|idx| adapters.iter().find(|a| a.owns(idx)))
        .map(|a| a.is_physical())
        .unwrap_or(false);

    let inject = should_inject(best_if, best_is_usable, &core_picks);
    if best_if.is_some() && !best_is_usable {
        crate::logging::log_app(
            "INFO",
            "[egress] OS best route points at a non-physical interface (tunnel/loopback) — leaving the core's own choice alone",
        );
    }

    let decision = EgressDecision {
        best_if,
        core_picks,
        inject,
        suspects,
    };
    log_decision(&decision, server_ip, &adapters);
    decision
}

/// One compact, always-emitted line per connect (plus detail only when something is off), so a
/// field failure is attributable from a single log read. Interface indices and adapter descriptions
/// are not secrets (D-29); the server IP is never logged.
fn log_decision(d: &EgressDecision, server_ip: Option<IpAddr>, adapters: &[imp::AdapterRow]) {
    let mut picks: Vec<String> = d.core_picks.iter().map(|v| v.to_string()).collect();
    picks.sort();
    let best = d
        .best_if
        .map(|v| v.to_string())
        .unwrap_or_else(|| "n/a".into());
    let target = if server_ip.is_some() {
        "resolved"
    } else {
        "unknown"
    };
    crate::logging::log_app(
        "INFO",
        &format!(
            "[egress] core-could-pick if={{{}}}, os-best-route if={best} (server {target}) -> {}",
            picks.join(","),
            match d.inject {
                Some(i) => format!("PINNING bound_if={i}"),
                None => "no override".to_string(),
            }
        ),
    );
    if !d.suspects.is_empty() {
        crate::logging::log_app(
            "WARN",
            &format!(
                "[egress] foreign virtual adapter(s) on a default route — a known cause of failed connects: {}",
                d.suspects.join("; ")
            ),
        );
    }
    if d.inject.is_some() {
        // The mismatch IS the bug firing. Dump the candidate set once so the cause is provable.
        for a in adapters.iter().filter(|a| a.is_physical()) {
            crate::logging::log_app(
                "INFO",
                &format!(
                    "[egress]   if {} | gw={} | dns={} | {}",
                    a.index,
                    a.has_gateway,
                    a.dns.len(),
                    a.description
                ),
            );
        }
    }
}

// ─── Applying the decision ───────────────────────────────────────────────────────────────────

/// The folder the runtime copies live in: the protected runtime folder, which only administrators
/// can read (D-03). Creating and validating it is `protected_dir`'s job; an error is its stable code.
pub(crate) fn runtime_dir() -> Result<PathBuf, String> {
    crate::protected_dir::runtime_dir()
}

/// The pre-38 copy folder inside the data root. Nothing is written there any more; it is only
/// swept at startup so a copy a crashed older run left behind does not survive (E-09).
fn legacy_runtime_dir() -> PathBuf {
    crate::ssh::user_data_dir().join(RUNTIME_SUBDIR)
}

/// Delete leftover override copies at startup. They are password-bearing throwaways whose only
/// reader is a sidecar that has long exited, so nothing should outlive the session that wrote it.
/// Mirrors the existing startup sweeps (`kill_stale_sidecar`, `sweep_stale_dns_on_startup`).
///
/// Both folders are swept (E-09): the old runtime folder inside the data root and the protected
/// one. A protected folder that cannot be prepared skips that half with one fixed line (no path).
pub fn sweep_stale_overrides() {
    sweep_stale_overrides_in(&legacy_runtime_dir());
    match runtime_dir() {
        Ok(dir) => sweep_stale_overrides_in(&dir),
        Err(_) => crate::logging::log_app(
            "WARN",
            "[egress] protected runtime folder unavailable — leftovers there not swept",
        ),
    }
}

/// Directory-parameterised leg, so the test can run the real sweep against a temp folder.
///
/// Also removes the temp leftover of a crash between create and rename, which already holds the
/// password: `atomic_write` names it `<name>.<pid>.<n>.tmp`, `protected_dir::write_atomic_in`
/// names it `<name>.tmp-<id>`.
fn sweep_stale_overrides_in(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("connect_override-")
            && (name.ends_with(".toml") || name.ends_with(".tmp") || name.contains(".tmp-"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Apply the egress decision to a parsed profile: pin `bound_if` and, on a machine whose interface
/// detection is provably wrong, a DNS rider. Returns `true` when the document was changed, so a
/// caller that also applies session edits can write ONE copy for both (E-11).
pub(crate) fn apply_egress_edits(
    doc: &mut toml_edit::DocumentMut,
    decision: &EgressDecision,
) -> bool {
    let Some(index) = decision.inject else {
        return false;
    };

    // [listener.tun] always exists in configs we generate (ssh/mod.rs build_client_config); for an
    // imported config that lacks it, create it rather than silently skipping the fix.
    let tun = doc
        .entry("listener")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .and_then(|l| l.entry("tun").or_insert(toml_edit::table()).as_table_mut());
    match tun {
        Some(t) => t["bound_if"] = toml_edit::value(index.to_string()),
        None => {
            crate::logging::log_app(
                "WARN",
                "[egress] config has a non-table [listener.tun] — cannot pin bound_if",
            );
            return false;
        }
    }

    // DNS rider, ONLY on a machine we are already overriding (i.e. one whose interface detection is
    // provably wrong). The core reads the DNS servers of the pinned adapter since 3.3.1, but the
    // router behind it may be the wrong one to ask on such a machine, and it may name none: then
    // Windows 10 answers with the dead `fec0::` anycast servers. A user-chosen value always
    // wins, also one that an old profile holds above the tables: the key written here would hide it
    // from the core. A healthy machine never reaches this code, so nobody's working DNS is touched.
    if crate::session_override::dns_upstreams_item(doc).is_none() {
        if let Some(endpoint) = doc.get_mut("endpoint").and_then(|e| e.as_table_mut()) {
            let mut arr = toml_edit::Array::new();
            for s in FALLBACK_DNS {
                arr.push(*s);
            }
            endpoint["dns_upstreams"] = toml_edit::value(arr);
        }
    }
    true
}

/// Write a parsed profile as a THROWAWAY runtime copy and return its path.
///
/// The copy carries the endpoint password, so it lives only in the protected runtime folder (D-03)
/// and goes through `protected_dir::write_atomic_in` (temp, fsync, rename inside that folder); the
/// writer never logs bytes. The filename (`connect_override-<pid>-<n>.toml`) is unique per spawn so
/// two overlapping connects, e.g. a stale supervisor respawn racing a fresh manual connect to a
/// DIFFERENT server, can never hand one session the other's config. The process id keeps apps in
/// two Windows sessions apart: the folder is machine-wide, and a per-process counter alone would
/// give both the same name, so one core could start with the other account's profile and password
/// and one guard's drop would delete the other's copy. The error text carries no path.
///
/// Residual: the startup sweep removes every `connect_override-*` file, so an app starting in
/// another Windows session can still delete a copy in flight; the core has normally read it by
/// then.
pub(crate) fn write_override_copy(doc: &toml_edit::DocumentMut) -> Result<PathBuf, String> {
    let dir = runtime_dir().map_err(|_| COPY_WRITE_FAILED.to_string())?;
    write_override_copy_in(&dir, doc)
}

const COPY_WRITE_FAILED: &str = "override copy could not be written";

/// [`write_override_copy`] into a folder the caller has already prepared. It never creates the
/// folder (E-15): a folder made here would carry an inherited ACL.
fn write_override_copy_in(
    dir: &std::path::Path,
    doc: &toml_edit::DocumentMut,
) -> Result<PathBuf, String> {
    let seq = OVERRIDE_SEQ.fetch_add(1, Ordering::SeqCst);
    let name = format!("connect_override-{}-{seq}.toml", std::process::id());
    crate::protected_dir::write_atomic_in(dir, &name, doc.to_string().as_bytes())
        .map(|()| dir.join(&name))
        .map_err(|_| COPY_WRITE_FAILED.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dns_rider_never_hides_a_list_the_core_would_use() {
        let decision = EgressDecision {
            best_if: Some(7),
            core_picks: HashSet::new(),
            inject: Some(7),
            suspects: Vec::new(),
        };
        let written = |text: &str| {
            let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
            assert!(apply_egress_edits(&mut doc, &decision));
            doc["endpoint"].get("dns_upstreams").map(|v| v.to_string())
        };
        // The list of an old official client stands above the tables.
        assert_eq!(
            written("dns_upstreams = [\"tls://192.0.2.1\"]\n[endpoint]\n"),
            None
        );
        assert!(
            written("[endpoint]\ndns_upstreams = [\"tls://192.0.2.1\"]\n")
                .is_some_and(|list| list.contains("192.0.2.1"))
        );
        assert!(written("[endpoint]\n").is_some_and(|list| list.contains(FALLBACK_DNS[0])));
    }

    fn picks(v: &[u32]) -> HashSet<u32> {
        v.iter().copied().collect()
    }

    #[test]
    fn a_core_is_left_behind_when_its_adapter_is_gone_or_a_new_one_wins() {
        let ways = |all: &[u32], choice: &[u32]| WaysOut {
            all: picks(all),
            choice: picks(choice),
            network: true,
            routed: true,
            bound: None,
        };
        let wifi = ways(&[5], &[5]);
        assert!(!wifi.left_behind(&wifi));
        // A cable is plugged in and Windows prefers it, or the Wi-Fi is gone.
        assert!(wifi.left_behind(&ways(&[5, 9], &[9])));
        assert!(wifi.left_behind(&ways(&[9], &[9])));
        // A second way out that Windows does not prefer changes nothing.
        assert!(!wifi.left_behind(&ways(&[5, 9], &[5])));
        // Two that were there from the start and only changed their rank: the core's one works.
        assert!(!ways(&[5, 9], &[5]).left_behind(&ways(&[5, 9], &[9])));
        // Without a network a new core would find nothing either.
        assert!(!wifi.left_behind(&WaysOut::default()));
        assert!(WaysOut::default().none() && !wifi.none());

        // Another VPN's adapter (20) ranks first all the time, and the core was told to take 5.
        let mut told = ways(&[5, 20], &[20]);
        told.bind(Some(5));
        assert!(!told.left_behind(&ways(&[5, 20], &[20])));
        assert!(told.left_behind(&ways(&[9, 20], &[20])), "Wi-Fi to cable");
        assert!(
            !told.left_behind(&ways(&[5], &[5])),
            "the other VPN stopped"
        );
        assert!(!told.left_behind(&WaysOut {
            network: false,
            ..ways(&[20], &[20])
        }));
        // An adapter without a default route from the start (a server in the home network) is no
        // reason to start one core after another.
        let mut at_home = ways(&[20], &[20]);
        at_home.bind(Some(5));
        assert!(!at_home.left_behind(&ways(&[20], &[20])));

        // The router starts anew: 5 is up, waits for its address and has no route yet.
        let through_another_vpn = |index: u32| WaysOut {
            routed: false,
            ..ways(&[index], &[index])
        };
        let waiting = through_another_vpn(20);
        assert!(!told.left_behind(&waiting) && !wifi.left_behind(&waiting));
        // A core that was started then sits on 20, told or not, and the address has come. The next
        // one stays where it is put.
        let mut told_then = waiting.clone();
        told_then.bind(Some(20));
        let back = ways(&[5, 20], &[20]);
        assert!(waiting.left_behind(&back) && told_then.left_behind(&back));
        assert!(!waiting.left_behind(&waiting) && !told_then.left_behind(&waiting));
        let mut told_again = back.clone();
        told_again.bind(Some(20));
        assert!(!back.left_behind(&back) && !told_again.left_behind(&back));
        // The other program took the route of the PC away for good, and makes its adapter anew.
        let anew = through_another_vpn(25);
        assert!(waiting.left_behind(&anew) && told_then.left_behind(&anew));
        // The own adapter gets an IPv6 route first and Windows ranks it higher. The server is dialled
        // over IPv4, which only the other program carries, until the own IPv4 route is there.
        let ipv6_only = WaysOut {
            routed: false,
            ..ways(&[5, 20], &[5])
        };
        assert!(!waiting.left_behind(&ipv6_only));
        assert!(waiting.left_behind(&ways(&[5, 20], &[5])));
    }

    #[cfg(windows)]
    #[test]
    fn an_own_ipv6_route_beside_a_foreign_ipv4_one_is_no_way_out() {
        let row = |index: u32, ipv6_index: u32, description: &str| imp::AdapterRow {
            index,
            ipv6_index,
            if_type: 6,
            oper_status: 1,
            has_unicast: true,
            has_gateway: true,
            description: description.into(),
            friendly_name: String::new(),
            guid: String::new(),
            dns: vec![],
            network_guid: [0; 16],
        };
        let adapters = [
            row(20, 20, "Famatech Radmin VPN Ethernet Adapter"),
            row(5, 6, "Intel(R) Wi-Fi 6 AX201 160MHz"),
        ];
        let physical = imp::physical_indices(&adapters);
        let own = |v4: &[u32], v6: &[u32]| {
            goes_out_by_itself(&adapters, &physical, &picks(v4), &picks(v6))
        };
        assert!(!own(&[20], &[6]), "IPv6 came first");
        assert!(own(&[5, 20], &[6]) && own(&[5], &[]));
        assert!(own(&[], &[6]), "a network with IPv6 only");
        // A tunnel adapter that is not physical may hold the IPv4 route: it is not asked.
        assert!(own(&[99], &[6]));
        assert!(!own(&[20], &[]) && !own(&[], &[]));
    }

    /// Wi-Fi is off and Radmin VPN is up as ever: no core may be started, and none replaced.
    #[cfg(windows)]
    #[test]
    fn the_adapter_of_another_vpn_alone_is_no_network() {
        let row = |index: u32, description: &str| imp::AdapterRow {
            index,
            ipv6_index: 0,
            if_type: 6,
            oper_status: 1,
            has_unicast: true,
            has_gateway: true,
            description: description.into(),
            friendly_name: String::new(),
            guid: String::new(),
            dns: vec![],
            network_guid: [0; 16],
        };
        let radmin = || row(20, "Famatech Radmin VPN Ethernet Adapter");
        let there =
            |rows: &[imp::AdapterRow], routes: &[u32]| a_network_is_there(rows, &picks(routes));
        assert!(!there(&[radmin()], &[20]));
        let wifi = || row(5, "Intel(R) Wi-Fi 6 AX201 160MHz");
        assert!(there(&[radmin(), wifi()], &[5, 20]));
        assert!(
            there(&[radmin(), wifi()], &[20]),
            "a VPN program that took the default route away"
        );
        let vm = || row(7, "Hyper-V Virtual Ethernet Adapter");
        assert!(there(&[vm()], &[7]), "an external switch is the way out");
        assert!(!there(&[radmin(), vm()], &[20]), "an inner switch is none");
        assert!(!there(&[], &[]));

        // The way to one server: the adapter that Windows takes for it.
        let adapters = [radmin(), wifi(), row(9, "wintun Tunnel")];
        assert!(goes_an_own_way(5, &adapters));
        assert!(
            !goes_an_own_way(20, &adapters),
            "another VPN's route to everywhere"
        );
        assert!(
            !goes_an_own_way(1, &adapters),
            "an adapter that is not in the list"
        );
    }

    /// SECOND-VPN-VM-01: a PC that is a virtual machine goes out through the card its host gives it, a
    /// PC with an external switch through that switch. The notice about another VPN named both.
    #[cfg(windows)]
    #[test]
    fn the_card_of_a_virtual_machine_is_not_called_another_vpn() {
        let row = |index: u32, name: &str, description: &str| imp::AdapterRow {
            index,
            ipv6_index: 0,
            if_type: 6,
            oper_status: 1,
            has_unicast: true,
            has_gateway: true,
            description: description.into(),
            friendly_name: name.into(),
            guid: String::new(),
            dns: vec![],
            network_guid: [0; 16],
        };
        let named = |rows: &[imp::AdapterRow]| {
            let routes: Vec<u32> = rows.iter().map(|a| a.index).collect();
            names_of_other_vpns(rows, &picks(&routes), &picks(&[]))
        };
        for card in [
            "Microsoft Hyper-V Network Adapter",
            "Hyper-V Virtual Ethernet Adapter",
            "VMware Virtual Ethernet Adapter for VMnet8",
            "VirtualBox Host-Only Ethernet Adapter",
            "Npcap Loopback Adapter",
        ] {
            let card = row(5, "Ethernet", card);
            assert!(card.looks_virtual(), "the rest of the app goes on asking");
            assert!(named(&[card]).is_empty());
        }
        let guest = || row(5, "Ethernet", "Microsoft Hyper-V Network Adapter");
        let radmin = row(20, "Radmin VPN", "Famatech Radmin VPN Ethernet Adapter");
        assert_eq!(named(&[guest(), radmin]), ["Radmin VPN"]);
        // The words "virtual ethernet" alone say nothing about a virtual machine.
        let forti = row(21, "", "Fortinet Virtual Ethernet Adapter (NDIS 6.30)");
        assert_eq!(
            named(&[guest(), forti]),
            ["Fortinet Virtual Ethernet Adapter (NDIS 6.30)"]
        );
    }

    /// The question every start of a core asks first, on this very PC: with a network there is one.
    #[cfg(windows)]
    #[test]
    fn the_ways_out_of_a_pc_are_the_ones_the_core_would_take() {
        let now = WaysOut::now();
        let mut picks = imp::possible_core_picks(&imp::enumerate_adapters());
        picks.remove(&0);
        assert_eq!(now.choice, picks);
        assert_eq!(now.none(), picks.is_empty() || !now.network);
        assert!(now.choice.is_subset(&now.all));
    }

    #[test]
    fn override_only_when_agreement_cannot_be_proven() {
        // The Radmin case: the core would bind to the foreign adapter (20) while Windows routes to
        // the real NIC (5) → pin 5.
        assert_eq!(should_inject(Some(5), true, &picks(&[20])), Some(5));
        // Healthy machine — provable agreement, so nothing is written and the config stays
        // byte-identical to today.
        assert_eq!(should_inject(Some(5), true, &picks(&[5])), None);
        // METRIC TIE: the core could pick either 5 or 20 and the winner depends on hash order.
        // "Probably fine" is not good enough — the machine that needs the fix must get it.
        assert_eq!(should_inject(Some(5), true, &picks(&[5, 20])), Some(5));
        // The core's own "detection failed" sentinel is never a real index → inject.
        assert_eq!(should_inject(Some(5), true, &picks(&[0])), Some(5));
        // Windows answered with a tunnel/loopback interface — pinning it would be a routing loop.
        // Observed for real: with a tunnel up, GetBestInterfaceEx returned the wintun adapter.
        assert_eq!(should_inject(Some(18), false, &picks(&[5])), None);
        // No answer at all (hostname-only config / API failure) → behave exactly as today.
        assert_eq!(should_inject(None, false, &picks(&[20])), None);
        assert_eq!(should_inject(None, true, &picks(&[0])), None);
    }

    /// Live smoke test against the real Windows APIs (the FFI is the risky part of this module —
    /// it can compile perfectly and still return garbage). Asserts only invariants that hold on any
    /// Windows box with a network, and prints the full picture under `--nocapture` so a developer
    /// can eyeball this machine's actual egress decision.
    #[cfg(windows)]
    #[test]
    fn live_enumeration_returns_sane_values() {
        let adapters = imp::enumerate_adapters();
        assert!(
            !adapters.is_empty(),
            "GetAdaptersAddresses returned nothing — FFI is wrong"
        );
        for a in &adapters {
            assert!(
                a.index != 0 || a.ipv6_index != 0,
                "an adapter must carry at least one non-zero interface index"
            );
            println!(
                "if {:>3}/v6 {:>3} type={:<3} oper={} gw={} dns={:?} :: {}",
                a.index,
                a.ipv6_index,
                a.if_type,
                a.oper_status,
                a.has_gateway,
                a.dns,
                a.description
            );
        }
        assert!(
            adapters.iter().any(|a| a.is_physical()),
            "no adapter passed the core's physical filter — the filter port is wrong"
        );

        let (v4, v6) = imp::default_route_ifs();
        println!("default-route ifs: v4={v4:?} v6={v6:?}");

        let core_picks = imp::possible_core_picks(&adapters);
        let best = imp::best_interface_for("8.8.8.8".parse().unwrap());
        println!("core-could-pick={core_picks:?} os-best-route-to-8.8.8.8={best:?}");
        assert!(
            !core_picks.is_empty(),
            "the replica must always yield at least one candidate"
        );
        if let Some(b) = best {
            assert!(
                adapters.iter().any(|a| a.owns(b)),
                "GetBestInterfaceEx returned index {b}, which is not a real adapter — FFI is wrong"
            );
        }
    }

    /// Our own tunnel must never be reported as "another VPN".
    ///
    /// It is excluded by connection NAME, not description: ours reads `wintun Tunnel`, exactly like
    /// a real WireGuard adapter, so a description-based exclusion would either nag about ourselves
    /// or hide a genuine WireGuard conflict. This matters the moment we connect — the tunnel then
    /// holds the default route and would otherwise qualify as a hijacker of our own egress.
    #[cfg(windows)]
    #[test]
    fn our_own_tunnel_is_identified_by_name_not_description() {
        fn row(friendly: &str, desc: &str) -> imp::AdapterRow {
            imp::AdapterRow {
                index: 18,
                ipv6_index: 18,
                if_type: 6,
                oper_status: 1,
                has_unicast: true,
                has_gateway: false,
                description: desc.into(),
                friendly_name: friendly.into(),
                guid: String::new(),
                dns: vec![],
                network_guid: [0; 16],
            }
        }
        assert!(row("TrustTunnel (de1.example.com)", "wintun Tunnel").is_own_tunnel());
        // Same DRIVER, different product — must NOT be mistaken for ours.
        assert!(!row("WireGuard Tunnel", "wintun Tunnel").is_own_tunnel());
        assert!(!row("Ethernet", "Intel(R) Ethernet Controller I226-V").is_own_tunnel());
        // The description alone cannot tell the two tunnels apart — that is the whole point.
        assert_eq!(
            row("TrustTunnel (x)", "wintun Tunnel").description,
            row("WireGuard Tunnel", "wintun Tunnel").description,
        );
    }

    #[test]
    fn suspect_patterns_cover_the_confirmed_offender_and_the_class() {
        // Radmin VPN is the empirically confirmed case; the list must also catch its class without
        // matching an ordinary physical NIC.
        let hit = |s: &str| describes(s, VPN_ADAPTER_PATTERNS) || describes(s, VM_ADAPTER_PATTERNS);
        assert!(hit("Radmin VPN Ethernet Adapter"));
        assert!(hit("Hamachi Network Interface"));
        assert!(hit("VirtualBox Host-Only Ethernet Adapter"));
        assert!(hit("TAP-Windows Adapter V9"));
        assert!(!hit("Intel(R) Ethernet Connection I219-V"));
        assert!(!hit("Realtek PCIe GbE Family Controller"));
        assert!(!hit("Intel(R) Wi-Fi 6 AX201 160MHz"));
    }

    #[test]
    fn the_start_sweep_removes_override_copies_and_their_crash_temps_only() {
        let dir = std::env::temp_dir().join(format!("tt_sweep_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let doomed = [
            "connect_override-4321-0.toml",
            "connect_override-4321-0.toml.123.0.tmp",
            "connect_override-a.toml",
        ];
        let kept = ["other.toml", "other.toml.123.0.tmp", "notes.txt"];
        for name in doomed.iter().chain(kept.iter()) {
            std::fs::write(dir.join(name), b"password = \"x\"").unwrap();
        }
        sweep_stale_overrides_in(&dir);
        let left: Vec<bool> = doomed.iter().map(|n| dir.join(n).exists()).collect();
        let kept_left: Vec<bool> = kept.iter().map(|n| dir.join(n).exists()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            left,
            vec![false, false, false],
            "override copies of any process and crash temps are swept"
        );
        assert_eq!(kept_left, vec![true, true, true], "nothing else is touched");
    }

    #[test]
    fn the_startup_sweep_clears_the_legacy_and_the_protected_runtime_folders() {
        // E-09: a copy left in the old data-root folder or in the protected one never survives a
        // restart, and a file that is not ours is left alone in both.
        let _g = crate::protected_dir::RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let legacy = legacy_runtime_dir();
        std::fs::create_dir_all(&legacy).unwrap();
        let protected = runtime_dir().unwrap();
        let doomed = [
            "connect_override-4321-1.toml",
            "connect_override-4321-2.toml.tmp",
            "connect_override-4321-3.toml.tmp-0123456789abcdef",
        ];
        let kept = "unrelated-keep.txt";
        for dir in [&legacy, &protected] {
            for name in doomed.iter().chain(std::iter::once(&kept)) {
                std::fs::write(dir.join(name), b"password = \"x\"").unwrap();
            }
        }
        sweep_stale_overrides();
        let mut left = Vec::new();
        let mut kept_left = Vec::new();
        for dir in [&legacy, &protected] {
            for name in doomed {
                left.push(dir.join(name).exists());
            }
            kept_left.push(dir.join(kept).exists());
            let _ = std::fs::remove_file(dir.join(kept));
        }
        assert!(left.iter().all(|exists| !exists), "{left:?}");
        assert_eq!(kept_left, vec![true, true], "nothing else is touched");
    }

    #[test]
    fn override_files_live_outside_the_config_adoption_scan() {
        // The data-dir ROOT is the folder-as-truth source for server cards: any config-shaped .toml
        // there is adopted as a card. An override copy must therefore live in a subdirectory, or a
        // phantom duplicate server (with the password inside) appears in the UI.
        let legacy = legacy_runtime_dir();
        assert_eq!(legacy.file_name().unwrap(), RUNTIME_SUBDIR);
        assert_eq!(legacy.parent().unwrap(), crate::ssh::user_data_dir());
        // D-03: the live folder is the protected one, never inside the data root at all.
        let live = runtime_dir().unwrap();
        assert_eq!(live, crate::protected_dir::runtime_dir().unwrap());
        assert!(!live.starts_with(crate::ssh::user_data_dir()));
    }

    #[test]
    fn the_copy_writer_creates_no_folder_and_fails_without_one() {
        // E-15: a folder made by the writer would carry an inherited ACL.
        let missing =
            std::env::temp_dir().join(format!("tt_nofolder_{}", uuid::Uuid::new_v4().simple()));
        let doc: toml_edit::DocumentMut = "[endpoint]
hostname = \"h\"
"
        .parse()
        .unwrap();
        let err = write_override_copy_in(&missing, &doc).expect_err("no folder, no copy");
        assert_eq!(err, COPY_WRITE_FAILED, "the error text carries no path");
        assert!(!missing.exists(), "the writer must not create the folder");
    }

    #[test]
    fn the_copy_lands_in_the_protected_runtime_folder_under_a_unique_name() {
        let _g = crate::protected_dir::RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let doc: toml_edit::DocumentMut = "[endpoint]
hostname = \"h\"
"
        .parse()
        .unwrap();
        let first = write_override_copy(&doc).expect("first copy");
        let second = write_override_copy(&doc).expect("second copy");
        let dir = crate::protected_dir::runtime_dir().unwrap();
        let ok = first.parent() == Some(dir.as_path())
            && second.parent() == Some(dir.as_path())
            && first != second
            && std::fs::read_to_string(&first).unwrap() == doc.to_string();
        let names: Vec<String> = [&first, &second]
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::remove_file(&second);
        assert!(ok);
        // The folder is machine-wide: the name carries this process's id, so an app in another
        // Windows session never writes or deletes the same file.
        let own = format!("connect_override-{}-", std::process::id());
        for name in &names {
            assert!(name.starts_with(&own) && name.ends_with(".toml"), "{name}");
        }
    }

    #[test]
    fn a_protected_folder_that_cannot_be_prepared_fails_the_copy_with_no_path() {
        let doc: toml_edit::DocumentMut = "[endpoint]
hostname = \"h\"
"
        .parse()
        .unwrap();
        crate::protected_dir::force_failure_for_test(Some("create"));
        let result = write_override_copy(&doc);
        crate::protected_dir::force_failure_for_test(None);
        assert_eq!(result.expect_err("no folder"), COPY_WRITE_FAILED);
    }

    #[test]
    fn the_own_tunnel_counter_never_goes_backwards_between_two_reads() {
        // Whatever this machine has: no own adapter reads None, and a readable counter only grows.
        let mut cached = None;
        let first = own_tunnel_in_octets(&mut cached);
        let second = own_tunnel_in_octets(&mut cached);
        if let (Some(a), Some(b)) = (first, second) {
            assert!(b >= a, "{a} -> {b}");
            assert!(
                cached.is_some(),
                "a successful read caches the interface index"
            );
        }
    }
}
