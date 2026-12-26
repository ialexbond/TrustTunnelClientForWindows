//! The network adapters as the sharing needs them: which one is the tunnel, which one leads to the
//! internet, which one is the hotspot, and the few facts a move depends on.
//!
//! Windows hands over names and addresses. None of them leaves this file: `RawAdapter` carries them, has
//! no `Debug` or `Display`, and is only ever read by `summarize`, which returns flags, indexes and ids.
//! An id finds an adapter again and is never written to a line. Everything here reads; a source guard
//! keeps the file to a short list of calls.

use super::codes::ErrCode;

/// At most this many adapters are read; a machine with more shows the first ones only.
const MAX_READ: usize = 32;

/// The adapter class. The first rule of `classify` that matches wins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Tun,
    Hs,
    Eth,
    Wifi,
    Wwan,
    Vtun,
    Veth,
    Lo,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Family {
    V4,
    V6,
}

/// An IPv4 address with its prefix length, host byte order.
#[derive(Clone, Copy, PartialEq, Eq)]
struct V4Addr {
    addr: u32,
    prefix: u8,
}

/// One adapter as Windows reported it. Deliberately without `Debug` and `Display`: a careless print of
/// this type does not compile.
#[derive(Clone)]
struct RawAdapter {
    index: u32,
    ipv6_index: u32,
    if_type: u32,
    hardware: bool,
    /// The interface GUID as a number (zero when unknown).
    guid: u128,
    up: bool,
    friendly_name: String,
    metric4: u32,
    metric6: u32,
    /// Does it forward IPv4? `None`: it could not be read.
    fwd4: Option<bool>,
    has_gateway: bool,
    v4: Vec<V4Addr>,
}

impl RawAdapter {
    /// Does a route that names `index` in `family` belong to this adapter?
    fn owns(&self, family: Family, index: u32) -> bool {
        let mine = match family {
            Family::V4 => self.index,
            Family::V6 if self.ipv6_index != 0 => self.ipv6_index,
            Family::V6 => self.index,
        };
        mine != 0 && mine == index
    }
}

/// One route of the table; only what the summary needs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RawRoute {
    family: Family,
    if_index: u32,
    /// The IPv4 prefix, host byte order. Zero for IPv6 routes, of which only the default ones count.
    prefix: u32,
    prefix_len: u8,
    metric: u32,
}

/// The interface indexes the byte counters follow, and the GUIDs that match an adapter to a connection
/// profile of Windows. Plain numbers, and no `Debug` on purpose.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdapterIds {
    pub tunnel: Option<u32>,
    pub uplink: Option<u32>,
    pub hotspot: Option<u32>,
    pub tunnel_guid: Option<u128>,
    pub uplink_guid: Option<u128>,
    pub hotspot_guid: Option<u128>,
}

impl AdapterIds {
    /// No adapter known: the adapter read failed, or none matched.
    pub(crate) const fn none() -> Self {
        Self {
            tunnel: None,
            uplink: None,
            hotspot: None,
            tunnel_guid: None,
            uplink_guid: None,
            hotspot_guid: None,
        }
    }
}

/// What the sharing asks about the adapters. No name and no address of a device is in here.
pub(super) struct AdapterFacts {
    pub ids: AdapterIds,
    /// The forwarding flag of the tunnel, the uplink and the hotspot adapter, in this order. `None` for
    /// an adapter that was not found or whose flag could not be read: never a guess.
    pub forwarding: [Option<bool>; 3],
    /// The computer has Wi-Fi hardware. A hotspot needs it.
    pub has_wifi: bool,
    /// A radio without a gateway forwards. So looks a hotspot whose addresses are not the usual ones:
    /// nothing else tells it from the Wi-Fi of the computer.
    pub a_radio_forwards: bool,
    /// Another network or route of the computer lies in the range of the hotspot.
    pub overlaps_sharing_range: bool,
    /// Does the hotspot adapter hold an address of that range? `None`: no hotspot adapter.
    pub hotspot_in_range: Option<bool>,
}

/// What one adapter had counted when it was read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Octets {
    /// The interface index; a different index than last time means another adapter.
    pub index: u32,
    pub input: u64,
    pub output: u64,
}

/// The three readings of one look.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Readings {
    pub tunnel: Option<Octets>,
    pub hotspot: Option<Octets>,
    pub uplink: Option<Octets>,
}

/// The IPv4 range the Windows sharing service hands out (192.168.137.0/24).
const ICS_NET: u32 = u32::from_be_bytes([192, 168, 137, 0]);
const ICS_LEN: u8 = 24;

fn in_ics_scope(addr: &V4Addr) -> bool {
    overlaps(addr.addr, 32, ICS_NET, ICS_LEN) && addr.prefix >= ICS_LEN
}

/// The first rule that matches decides (RESEARCH Q4).
fn classify(adapter: &RawAdapter) -> Class {
    // The connection name tells our own tunnel from a foreign one; the description cannot, because
    // other programs ship the same driver. The name is read here and goes no further.
    if adapter.friendly_name.to_lowercase().contains("trusttunnel") {
        return Class::Tun;
    }
    match adapter.if_type {
        24 => return Class::Lo,
        6 if adapter.hardware => return Class::Eth,
        // The hotspot adapter may look physical to the OS (the hardware bit is set), so for a
        // radio the sharing range without a gateway is tested before the hardware Wi-Fi rule.
        71 if !adapter.has_gateway && adapter.v4.iter().any(in_ics_scope) => return Class::Hs,
        71 if adapter.hardware => return Class::Wifi,
        _ => {}
    }
    // The hotspot adapter may look physical to the OS, so either of two signs is enough: the type
    // of a virtual radio, or the sharing range on an adapter that has no gateway of its own.
    if adapter.if_type == 71 || (!adapter.has_gateway && adapter.v4.iter().any(in_ics_scope)) {
        return Class::Hs;
    }
    match adapter.if_type {
        243 | 244 => Class::Wwan,
        53 | 131 => Class::Vtun,
        6 => Class::Veth,
        _ => Class::Other,
    }
}

/// Do two IPv4 networks share any address? Both are compared at the shorter prefix.
fn overlaps(a_net: u32, a_len: u8, b_net: u32, b_len: u8) -> bool {
    let len = u32::from(a_len.min(b_len).min(32));
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    a_net & mask == b_net & mask
}

/// The network of an address: its bits above the prefix.
fn network(addr: &V4Addr) -> (u32, u8) {
    let prefix = addr.prefix.min(32);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    (addr.addr & mask, prefix)
}

/// Adapters that are not "other networks" for the overlap. The hotspot is a Wi-Fi radio (type 71): the
/// switch of a virtual machine in its range has the same class and is a stranger.
fn is_own_side(class: Class, if_type: u32) -> bool {
    match class {
        Class::Tun | Class::Lo => true,
        Class::Hs => if_type == 71,
        _ => false,
    }
}

/// Reduces the raw read to the facts.
fn summarize(adapters: &[RawAdapter], routes: &[RawRoute]) -> AdapterFacts {
    let classes: Vec<Class> = adapters.iter().map(classify).collect();
    let owner = |route: &RawRoute| {
        adapters
            .iter()
            .position(|a| a.owns(route.family, route.if_index))
    };

    // The best default route outside the tunnel and the hotspot: its adapter is the uplink (Windows' own
    // `physical` test would count the hotspot).
    let mut best: [Option<(u32, usize)>; 2] = [None, None];
    for route in routes.iter().filter(|r| r.prefix_len == 0) {
        let Some(at) = owner(route) else { continue };
        if matches!(classes[at], Class::Tun | Class::Hs) {
            continue;
        }
        let slot = usize::from(route.family == Family::V6);
        let metric = match route.family {
            Family::V4 => adapters[at].metric4,
            Family::V6 => adapters[at].metric6,
        };
        let effective = route.metric.saturating_add(metric);
        if best[slot].is_none_or(|(m, _)| effective < m) {
            best[slot] = Some((effective, at));
        }
    }
    // IPv4 decides; IPv6 only when there is no IPv4 default route outside the tunnel.
    let uplink = best[0].or(best[1]).map(|(_, at)| &adapters[at]);

    let pick = |class: Class| {
        adapters
            .iter()
            .zip(&classes)
            .filter(|(_, c)| **c == class)
            .max_by_key(|(a, _)| (a.up, std::cmp::Reverse(a.index)))
            .map(|(a, _)| a)
    };
    // `max_by_key` keeps the last of equal keys; the reverse index makes that the first adapter.
    let tunnel = pick(Class::Tun);
    let hotspot = pick(Class::Hs);
    // A zero GUID means Windows did not give one: it must never match a profile.
    let guid = |a: &RawAdapter| (a.guid != 0).then_some(a.guid);
    let ids = AdapterIds {
        tunnel: tunnel.map(|a| a.index),
        uplink: uplink.map(|a| a.index),
        hotspot: hotspot.map(|a| a.index),
        tunnel_guid: tunnel.and_then(guid),
        uplink_guid: uplink.and_then(guid),
        hotspot_guid: hotspot.and_then(guid),
    };

    // Any other network or route inside the fixed range. An adapter that is not up keeps a fixed address
    // and clashes with nothing.
    let is_other = |at: usize| adapters[at].up && !is_own_side(classes[at], adapters[at].if_type);
    let mut foreign: Vec<(u32, u8)> = Vec::new();
    for (at, adapter) in adapters.iter().enumerate() {
        if is_other(at) {
            foreign.extend(adapter.v4.iter().map(network));
        }
    }
    for route in routes
        .iter()
        .filter(|r| r.family == Family::V4 && r.prefix_len >= 8)
    {
        if owner(route).is_none_or(is_other) {
            foreign.push((route.prefix, route.prefix_len));
        }
    }

    AdapterFacts {
        ids,
        forwarding: [tunnel, uplink, hotspot].map(|a| a.and_then(|a| a.fwd4)),
        has_wifi: classes.contains(&Class::Wifi),
        a_radio_forwards: adapters
            .iter()
            .zip(&classes)
            .any(|(a, class)| *class == Class::Wifi && !a.has_gateway && a.fwd4 == Some(true)),
        overlaps_sharing_range: foreign
            .iter()
            .any(|&(n, l)| overlaps(ICS_NET, ICS_LEN, n, l)),
        hotspot_in_range: hotspot.map(|a| a.v4.iter().any(in_ics_scope)),
    }
}

/// Reads the adapters and the routes, and reduces them to the facts. A failed adapter list is an error
/// with its code; without a route table no uplink is found.
pub(super) fn read() -> Result<AdapterFacts, ErrCode> {
    let adapters = imp::read_adapters()?;
    Ok(summarize(&adapters, &imp::read_routes()))
}

/// Does an adapter with this GUID exist in the adapter list now? `None` when the list cannot be
/// read. A profile may be missing for a moment while its adapter is there; no adapter at all is
/// the only sign that a connection is gone.
pub(super) fn exists(guid: u128) -> Option<bool> {
    let adapters = imp::read_adapters().ok()?;
    Some(guid != 0 && adapters.iter().any(|a| a.guid == guid))
}

/// The index that the adapter with this GUID has now. `None` without such an adapter.
pub(super) fn index(guid: u128) -> Option<u32> {
    let adapters = imp::read_adapters().ok()?;
    index_of(&adapters, guid)
}

fn index_of(adapters: &[RawAdapter], guid: u128) -> Option<u32> {
    let found = adapters.iter().find(|a| guid != 0 && a.guid == guid)?;
    (found.index != 0).then_some(found.index)
}

/// The byte counters of the adapters `ids` names; an index that cannot be read gives `None`.
pub(super) fn octets(ids: &AdapterIds) -> Readings {
    Readings {
        tunnel: ids.tunnel.and_then(imp::octets_of),
        hotspot: ids.hotspot.and_then(imp::octets_of),
        uplink: ids.uplink.and_then(imp::octets_of),
    }
}

/// The IP Helper readers. No route, address or adapter is created, set or deleted. Nothing is logged
/// here, no MAC is read, and the names Windows returns are dropped as soon as the class is decided.
mod imp {
    use std::ffi::c_void;

    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIfEntry2, GetIpForwardTable2, GetIpInterfaceEntry,
        InitializeIpInterfaceEntry, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
        MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN,
    };

    use super::super::codes::ErrCode;
    use super::{Family, Octets, RawAdapter, RawRoute, V4Addr, MAX_READ};

    /// The expected answer of the sizing call.
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    /// No adapter at all.
    const ERROR_NO_DATA: u32 = 232;
    /// `IfOperStatusUp`.
    const IS_UP: i32 = 1;
    /// The list can grow between the sizing call and the fill call; this many tries are made.
    const FILL_TRIES: u32 = 4;
    const MAX_ADDRESSES: usize = 64;
    const MAX_ROUTES: usize = 4096;
    /// Windows names are short; a missing terminator must not run the walk off the buffer.
    const MAX_NAME_UNITS: usize = 1024;

    fn wide_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: Windows hands over a NUL-terminated UTF-16 string inside the adapter buffer; the
        // walk stops at the terminator or at the bound, whichever comes first.
        unsafe {
            while len < MAX_NAME_UNITS && *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    /// Reads one IPv4 socket address, only when the reported length covers the structure it is read as.
    ///
    /// # Safety
    /// `sa` must be null or point at `len` readable bytes.
    unsafe fn read_v4(sa: *const SOCKADDR, len: i32) -> Option<u32> {
        let len = usize::try_from(len).ok()?;
        if sa.is_null() || len < std::mem::size_of::<SOCKADDR_IN>() {
            return None;
        }
        // SAFETY: the family is the first `u16` of every socket address, and `len` covers it.
        let family = unsafe { std::ptr::read_unaligned(sa as *const u16) };
        if family != AF_INET {
            return None;
        }
        // SAFETY: `len` covers a whole SOCKADDR_IN; an unaligned read needs no alignment.
        let v4 = unsafe { std::ptr::read_unaligned(sa as *const SOCKADDR_IN) };
        // SAFETY: reading the integer view of the address union is always valid.
        let bytes = unsafe { v4.sin_addr.S_un.S_addr }.to_ne_bytes();
        Some(u32::from_be_bytes(bytes))
    }

    /// The metric of an adapter in one family, and whether it forwards there. `None`: the read failed. An
    /// adapter without a binding for the family (index 0) has nothing to read, and forwards nothing.
    fn interface_facts(family: u16, index: u32) -> Option<(u32, bool)> {
        if index == 0 {
            return Some((0, false));
        }
        // SAFETY: MIB_IPINTERFACE_ROW is plain data, so the all-zero value is valid. The documented
        // pattern is: initialise, set the keys, then get; the fields are read only on success.
        unsafe {
            let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
            InitializeIpInterfaceEntry(&mut row);
            row.Family = family;
            row.InterfaceIndex = index;
            (GetIpInterfaceEntry(&mut row) == 0).then_some((row.Metric, row.ForwardingEnabled != 0))
        }
    }

    /// A GUID as one number, in the same order as `windows::core::GUID::to_u128`, so a value read
    /// here equals the one the WinRT side reads for the same adapter.
    pub(super) fn guid_u128(guid: &windows_sys::core::GUID) -> u128 {
        (u128::from(guid.data1) << 96)
            + (u128::from(guid.data2) << 80)
            + (u128::from(guid.data3) << 64)
            + u128::from(u64::from_be_bytes(guid.data4))
    }

    /// `GetIfEntry2` for one interface index; `None` when it failed or there is no index.
    fn if_entry(index: u32) -> Option<MIB_IF_ROW2> {
        if index == 0 {
            return None;
        }
        // SAFETY: MIB_IF_ROW2 is plain data, so the all-zero value is valid. `GetIfEntry2` reads the
        // index from the row we pass and fills the rest only when it returns 0.
        unsafe {
            let mut row: MIB_IF_ROW2 = std::mem::zeroed();
            row.InterfaceIndex = index;
            (GetIfEntry2(&mut row) == 0).then_some(row)
        }
    }

    pub(super) fn octets_of(index: u32) -> Option<Octets> {
        let row = if_entry(index)?;
        Some(Octets {
            index,
            input: row.InOctets,
            output: row.OutOctets,
        })
    }

    /// Reduces one list entry to the raw facts. The name and the addresses live only in the result.
    ///
    /// # Safety
    /// `a` must be a live entry of a list filled by `GetAdaptersAddresses`, and the buffer behind
    /// its pointers must stay alive for the whole call.
    unsafe fn raw_adapter(a: &IP_ADAPTER_ADDRESSES_LH) -> RawAdapter {
        let if_index = a.Anonymous1.Anonymous.IfIndex;
        let index = if if_index != 0 {
            if_index
        } else {
            a.Ipv6IfIndex
        };
        let mut v4 = Vec::new();
        let mut cur = a.FirstUnicastAddress;
        let mut seen = 0;
        while !cur.is_null() && seen < MAX_ADDRESSES {
            // SAFETY: `cur` is a node of the list in the live buffer; the list ends with null.
            let entry = unsafe { &*cur };
            // SAFETY: the address structure and its length come from the same list entry.
            if let Some(addr) =
                unsafe { read_v4(entry.Address.lpSockaddr, entry.Address.iSockaddrLength) }
            {
                v4.push(V4Addr {
                    addr,
                    prefix: entry.OnLinkPrefixLength,
                });
            }
            cur = entry.Next;
            seen += 1;
        }
        let f4 = interface_facts(AF_INET, if_index);
        let f6 = interface_facts(AF_INET6, a.Ipv6IfIndex);
        let entry = if_entry(index);
        RawAdapter {
            index,
            ipv6_index: a.Ipv6IfIndex,
            if_type: a.IfType,
            hardware: entry
                .as_ref()
                .is_some_and(|row| row.InterfaceAndOperStatusFlags._bitfield & 1 != 0),
            guid: entry
                .as_ref()
                .map_or(0, |row| guid_u128(&row.InterfaceGuid)),
            up: a.OperStatus == IS_UP,
            friendly_name: wide_to_string(a.FriendlyName),
            metric4: f4.map_or(0, |(metric, _)| metric),
            metric6: f6.map_or(0, |(metric, _)| metric),
            fwd4: f4.map(|(_, forwards)| forwards),
            has_gateway: !a.FirstGatewayAddress.is_null(),
            v4,
        }
    }

    /// At most `MAX_READ` adapters, in the order Windows lists them. Failing to list them at all is an
    /// error; a single value that cannot be read becomes 0 or false for that adapter.
    pub(super) fn read_adapters() -> Result<Vec<RawAdapter>, ErrCode> {
        let flags = GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER
            | GAA_FLAG_INCLUDE_GATEWAYS;
        let mut wanted: u32 = 0;
        for _ in 0..FILL_TRIES {
            // A `Vec<u64>` keeps the allocation 8-byte aligned, as `IP_ADAPTER_ADDRESSES_LH`
            // requires; a `Vec<u8>` would only be aligned by the allocator's habit.
            let mut buf: Vec<u64> = vec![0; (wanted as usize).div_ceil(8)];
            let mut size = (buf.len() * 8) as u32;
            let head = if buf.is_empty() {
                std::ptr::null_mut()
            } else {
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH
            };
            // SAFETY: `head` is null with size 0 (the sizing call), or points at `size` writable,
            // 8-byte aligned bytes owned by `buf`, which outlives the walk below.
            let code = unsafe {
                GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), head, &mut size)
            };
            match code {
                0 if !head.is_null() => {
                    let mut out = Vec::new();
                    let mut cur: *const IP_ADAPTER_ADDRESSES_LH = head;
                    while !cur.is_null() && out.len() < MAX_READ {
                        // SAFETY: `cur` is a node of the list `GetAdaptersAddresses` just filled
                        // inside `buf`; `Next` is null at the end of the list.
                        let entry = unsafe { &*cur };
                        // SAFETY: the entry belongs to that same live buffer.
                        out.push(unsafe { raw_adapter(entry) });
                        cur = entry.Next;
                    }
                    return Ok(out);
                }
                ERROR_NO_DATA => return Ok(Vec::new()),
                ERROR_BUFFER_OVERFLOW | 0 => wanted = size.max(wanted.saturating_add(1024)),
                other => return Err(ErrCode::from_win32(other)),
            }
        }
        Err(ErrCode::from_win32(ERROR_BUFFER_OVERFLOW))
    }

    /// The IPv4 routes, and the default routes of IPv6. A family whose table cannot be read, or that has
    /// no routes, adds none.
    pub(super) fn read_routes() -> Vec<RawRoute> {
        let mut out = Vec::new();
        for (family, kind) in [(AF_INET, Family::V4), (AF_INET6, Family::V6)] {
            let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
            // SAFETY: `GetIpForwardTable2` allocates the table; the rows are read only up to
            // `NumEntries`, and `FreeMibTable` runs exactly once after the last read. `Table` is a
            // flexible array declared with one element, so its address is taken instead of a
            // reference to that one element (whose provenance would not cover the later rows).
            unsafe {
                if GetIpForwardTable2(family, &mut table) != 0 || table.is_null() {
                    continue;
                }
                let n = ((*table).NumEntries as usize).min(MAX_ROUTES);
                let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IPFORWARD_ROW2;
                for i in 0..n {
                    let row = &*rows.add(i);
                    let prefix_len = row.DestinationPrefix.PrefixLength;
                    let prefix = match kind {
                        Family::V4 => {
                            let address = row.DestinationPrefix.Prefix.Ipv4.sin_addr;
                            u32::from_be_bytes(address.S_un.S_addr.to_ne_bytes())
                        }
                        Family::V6 if prefix_len == 0 => 0,
                        Family::V6 => continue,
                    };
                    out.push(RawRoute {
                        family: kind,
                        if_index: row.InterfaceIndex,
                        prefix,
                        prefix_len,
                        metric: row.Metric,
                    });
                }
                FreeMibTable(table as *const c_void);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(index: u32, if_type: u32, hardware: bool, name: &str) -> RawAdapter {
        RawAdapter {
            index,
            ipv6_index: index,
            if_type,
            hardware,
            guid: 0x1000_0000_0000_0000_0000_0000_0000_0000 + u128::from(index),
            up: true,
            friendly_name: name.to_string(),
            metric4: 25,
            metric6: 25,
            fwd4: Some(false),
            has_gateway: false,
            v4: Vec::new(),
        }
    }

    fn with_v4(mut adapter: RawAdapter, a: [u8; 4], prefix: u8) -> RawAdapter {
        adapter.v4.push(V4Addr {
            addr: u32::from_be_bytes(a),
            prefix,
        });
        adapter
    }

    fn default_route(family: Family, if_index: u32) -> RawRoute {
        RawRoute {
            family,
            if_index,
            prefix: 0,
            prefix_len: 0,
            metric: 0,
        }
    }

    fn v4_route(if_index: u32, a: [u8; 4], prefix_len: u8) -> RawRoute {
        RawRoute {
            family: Family::V4,
            if_index,
            prefix: u32::from_be_bytes(a),
            prefix_len,
            metric: 0,
        }
    }

    /// A tunnel, a cable that carries the default route and a hotspot adapter, with the given
    /// forwarding flags; `None` is a flag that could not be read.
    fn three_adapters(
        tunnel: Option<bool>,
        cable: Option<bool>,
        hotspot: Option<bool>,
    ) -> AdapterFacts {
        let set = |mut adapter: RawAdapter, flag: Option<bool>| {
            adapter.fwd4 = flag;
            adapter
        };
        let adapters = [
            set(raw(1, 53, false, "TrustTunnel"), tunnel),
            set(raw(2, 6, true, "Cable"), cable),
            set(
                with_v4(raw(3, 71, false, "Direct"), [192, 168, 137, 1], 24),
                hotspot,
            ),
        ];
        summarize(&adapters, &[default_route(Family::V4, 2)])
    }

    #[test]
    fn forwarding_names_the_tunnel_the_uplink_and_the_hotspot() {
        for flag in [Some(true), Some(false), None] {
            // One adapter at a time carries the flag; the others say the opposite.
            let other = Some(flag != Some(true));
            assert_eq!(
                three_adapters(flag, other, other).forwarding,
                [flag, other, other],
                "tunnel {flag:?}"
            );
            assert_eq!(
                three_adapters(other, flag, other).forwarding,
                [other, flag, other],
                "uplink {flag:?}"
            );
            assert_eq!(
                three_adapters(other, other, flag).forwarding,
                [other, other, flag],
                "hotspot {flag:?}"
            );
        }
        // No such adapter: nothing is claimed.
        let only_cable = summarize(&[raw(2, 6, true, "Cable")], &[default_route(Family::V4, 2)]);
        assert_eq!(only_cable.forwarding, [None, Some(false), None]);
        let none = summarize(&[], &[]);
        assert_eq!(none.forwarding, [None, None, None]);
        assert!(!none.has_wifi && !none.a_radio_forwards && !none.overlaps_sharing_range);
    }

    #[test]
    fn a_hotspot_with_unusual_addresses_is_a_radio_that_forwards() {
        // The virtual radio of the hotspot looks like hardware, and its addresses are not the usual ones.
        let adapter = |gateway: bool, fwd: Option<bool>| {
            let mut adapter = with_v4(raw(3, 71, true, "Direct"), [192, 168, 50, 1], 24);
            adapter.has_gateway = gateway;
            adapter.fwd4 = fwd;
            adapter
        };
        let radio = |gateway, fwd| summarize(&[adapter(gateway, fwd)], &[]).a_radio_forwards;
        assert!(radio(false, Some(true)));
        // The Wi-Fi of the computer has a gateway, and forwards nothing.
        assert!(!radio(true, Some(true)));
        assert!(!radio(false, Some(false)));
        assert!(
            !radio(false, None),
            "a flag that cannot be read says nothing"
        );
        // One with the usual addresses is the hotspot itself.
        let usual = three_adapters(Some(false), Some(true), Some(true));
        assert!(!usual.a_radio_forwards);
        // Many adapters before it do not hide it.
        let mut many: Vec<RawAdapter> = (10..30).map(|i| raw(i, 6, false, "Switch")).collect();
        many.push(adapter(false, Some(true)));
        assert!(summarize(&many, &[]).a_radio_forwards);
    }

    #[test]
    fn only_a_radio_of_the_computer_is_wifi_hardware() {
        let has_wifi = |adapter| summarize(&[adapter], &[]).has_wifi;
        assert!(has_wifi(raw(4, 71, true, "Radio")));
        assert!(!has_wifi(raw(5, 71, false, "Direct")));
        assert!(!has_wifi(raw(3, 6, true, "Cable")));
    }

    #[test]
    fn classes_follow_the_first_match_table() {
        let class = |a: RawAdapter| classify(&a);
        assert_eq!(class(raw(1, 53, false, "TrustTunnel (node)")), Class::Tun);
        assert_eq!(class(raw(1, 24, false, "trusttunnel")), Class::Tun);
        assert_eq!(class(raw(2, 24, false, "Loopback")), Class::Lo);
        assert_eq!(class(raw(3, 6, true, "Cable")), Class::Eth);
        assert_eq!(class(raw(4, 71, true, "Radio")), Class::Wifi);
        assert_eq!(class(raw(5, 71, false, "Direct")), Class::Hs);
        assert_eq!(class(raw(6, 243, false, "Modem")), Class::Wwan);
        assert_eq!(class(raw(6, 244, false, "Modem")), Class::Wwan);
        assert_eq!(class(raw(7, 53, false, "Other tunnel")), Class::Vtun);
        assert_eq!(class(raw(7, 131, false, "Other tunnel")), Class::Vtun);
        assert_eq!(class(raw(8, 6, false, "Virtual")), Class::Veth);
        assert_eq!(class(raw(9, 999, false, "Unknown")), Class::Other);

        // The sharing network without a gateway makes a virtual adapter the hotspot adapter.
        let hs = with_v4(raw(8, 6, false, "Virtual"), [192, 168, 137, 1], 24);
        assert_eq!(classify(&hs), Class::Hs);
        // With a gateway it is only a virtual adapter on the same range.
        let mut routed = hs.clone();
        routed.has_gateway = true;
        assert_eq!(classify(&routed), Class::Veth);
        // The first match wins: hardware ethernet stays eth, the tunnel name beats everything.
        let cable = with_v4(raw(3, 6, true, "Cable"), [192, 168, 137, 2], 24);
        assert_eq!(classify(&cable), Class::Eth);
        let named = with_v4(raw(1, 71, false, "TrustTunnel"), [192, 168, 137, 2], 24);
        assert_eq!(classify(&named), Class::Tun);
        // The hs rule comes before the tunnel-type rule.
        let other_tunnel = with_v4(raw(7, 131, false, "Other tunnel"), [192, 168, 137, 3], 24);
        assert_eq!(classify(&other_tunnel), Class::Hs);
    }

    #[test]
    fn a_hotspot_adapter_that_windows_calls_hardware_is_still_the_hotspot() {
        // Type 71 with the hardware bit set, the sharing range and no gateway: the sharing range
        // decides before the hardware radio rule (RESEARCH O5, assumption A5).
        let hs = with_v4(raw(5, 71, true, "Direct"), [192, 168, 137, 1], 24);
        assert_eq!(classify(&hs), Class::Hs);
        // A real radio has a gateway or another range: it stays wifi.
        let mut routed = hs.clone();
        routed.has_gateway = true;
        assert_eq!(classify(&routed), Class::Wifi);
        let home = with_v4(raw(4, 71, true, "Radio"), [192, 168, 1, 20], 24);
        assert_eq!(classify(&home), Class::Wifi);
        // The rule is for type 71 only: a hardware cable on that range stays eth.
        let cable = with_v4(raw(3, 6, true, "Cable"), [192, 168, 137, 2], 24);
        assert_eq!(classify(&cable), Class::Eth);
    }

    #[test]
    fn overlap_is_computed_on_networks() {
        let net = |a: [u8; 4]| u32::from_be_bytes(a);
        assert!(overlaps(net([10, 0, 0, 0]), 8, net([10, 0, 0, 0]), 8));
        assert!(overlaps(net([10, 0, 0, 0]), 8, net([10, 1, 2, 0]), 24));
        assert!(overlaps(net([10, 1, 2, 0]), 24, net([10, 0, 0, 0]), 8));
        assert!(!overlaps(net([10, 0, 0, 0]), 8, net([11, 0, 0, 0]), 8));
        assert!(!overlaps(
            net([192, 168, 1, 0]),
            24,
            net([192, 168, 137, 0]),
            24
        ));

        let hs = || with_v4(raw(2, 71, false, "Direct"), [192, 168, 137, 1], 24);
        let cable = |a: [u8; 4], p: u8| {
            let mut c = with_v4(raw(3, 6, true, "Cable"), a, p);
            c.has_gateway = true;
            c
        };
        let clashes = |adapters: &[RawAdapter], routes: &[RawRoute]| {
            summarize(adapters, routes).overlaps_sharing_range
        };
        // A cable network equal to the hotspot network, and a disjoint one.
        assert!(clashes(&[hs(), cable([192, 168, 137, 50], 24)], &[]));
        assert!(!clashes(&[hs(), cable([192, 168, 1, 10], 24)], &[]));
        // A route that contains the sharing range counts, a short route does not.
        let home = || cable([192, 168, 1, 10], 24);
        let wide = [v4_route(3, [192, 168, 0, 0], 16)];
        assert!(clashes(&[hs(), home()], &wide));
        let short = [v4_route(3, [0, 0, 0, 0], 0), v4_route(3, [224, 0, 0, 0], 4)];
        assert!(!clashes(&[hs(), home()], &short));
        // The hotspot's own route, the tunnel and the loopback are not "others".
        let own = [
            hs(),
            with_v4(raw(1, 53, false, "TrustTunnel"), [192, 168, 137, 9], 32),
            with_v4(raw(4, 24, false, "Loopback"), [127, 0, 0, 1], 8),
        ];
        let routes = [
            v4_route(2, [192, 168, 137, 0], 24),
            v4_route(1, [192, 168, 137, 0], 24),
        ];
        assert!(!clashes(&own, &routes));
        // The fixed range is looked at without a hotspot too.
        assert!(clashes(&[cable([192, 168, 137, 50], 24)], &[]));
        assert!(!clashes(&[home()], &[]));
    }

    #[test]
    fn only_a_network_in_use_clashes_with_the_hotspot() {
        let hs = || with_v4(raw(2, 71, false, "Direct"), [192, 168, 137, 1], 24);
        let clashes = |adapters: &[RawAdapter]| summarize(adapters, &[]).overlaps_sharing_range;
        // An unplugged card keeps its fixed address.
        let mut card = with_v4(raw(3, 6, true, "Cable"), [192, 168, 137, 50], 24);
        card.has_gateway = true;
        assert!(clashes(&[hs(), card.clone()]));
        card.up = false;
        assert!(!clashes(&[hs(), card.clone()]));
        // The switch of a virtual machine in the range is no hotspot, though it has no gateway.
        let switch = with_v4(raw(4, 6, false, "Switch"), [192, 168, 137, 1], 24);
        assert!(clashes(&[switch]));
        // The adapter of the hotspot itself, whether it looks like a real card or not.
        for hardware in [false, true] {
            let own = with_v4(raw(2, 71, hardware, "Direct"), [192, 168, 137, 1], 24);
            assert!(!clashes(&[own]), "hardware={hardware}");
        }
    }

    #[test]
    fn the_range_of_the_hotspot_is_read() {
        let hs = |a: [u8; 4], p: u8| with_v4(raw(2, 71, false, "Direct"), a, p);
        let cable = |a: [u8; 4]| {
            let mut c = with_v4(raw(3, 6, true, "Cable"), a, 24);
            c.has_gateway = true;
            c
        };
        let facts = |adapters: &[RawAdapter]| summarize(adapters, &[]);
        let inside = facts(&[hs([192, 168, 137, 1], 24), cable([192, 168, 1, 10])]);
        let outside = facts(&[hs([192, 168, 5, 1], 24), cable([192, 168, 1, 10])]);
        let none = facts(&[cable([192, 168, 1, 10])]);
        assert_eq!(inside.hotspot_in_range, Some(true));
        assert_eq!(outside.hotspot_in_range, Some(false));
        assert_eq!(none.hotspot_in_range, None);
        // A range wider than the sharing one is not it.
        let wide = facts(&[hs([192, 168, 137, 1], 16)]);
        assert_eq!(wide.hotspot_in_range, Some(false));
        // The computer's own network in the range; the hotspot's own address does not count.
        assert!(!inside.overlaps_sharing_range);
        assert!(facts(&[cable([192, 168, 137, 50])]).overlaps_sharing_range);
    }

    #[test]
    fn the_uplink_ignores_the_tunnel_and_the_hotspot() {
        let adapters = |tail: &[RawAdapter]| {
            let mut tunnel = raw(1, 53, false, "TrustTunnel");
            tunnel.metric4 = 1;
            let mut all = vec![tunnel, raw(2, 71, false, "Direct")];
            all.extend_from_slice(tail);
            all
        };
        let mut wifi = raw(4, 71, true, "Radio");
        wifi.metric4 = 50;
        let both = adapters(&[raw(3, 6, true, "Cable"), wifi.clone()]);
        let routes = [
            default_route(Family::V4, 1),
            default_route(Family::V4, 2),
            default_route(Family::V4, 3),
            default_route(Family::V4, 4),
        ];
        let ids = summarize(&both, &routes).ids;
        assert_eq!(ids.uplink, Some(3), "the metric of its adapter is lower");
        assert_eq!(ids.tunnel, Some(1));
        assert_eq!(ids.hotspot, Some(2));
        // The metric of the route counts with it.
        let mut costly = routes;
        costly[2].metric = 26;
        assert_eq!(summarize(&both, &costly).ids.uplink, Some(4));

        // Without the cable the radio is the uplink.
        let radio_only = adapters(&[wifi]);
        let routes = [default_route(Family::V4, 1), default_route(Family::V4, 4)];
        assert_eq!(summarize(&radio_only, &routes).ids.uplink, Some(4));

        // Only the tunnel and the hotspot hold default routes: no uplink.
        let routes = [default_route(Family::V4, 1), default_route(Family::V4, 2)];
        assert_eq!(summarize(&radio_only, &routes).ids.uplink, None);

        // IPv6 only: the uplink comes from the IPv6 default routes. IPv4 goes before it.
        let routes = [default_route(Family::V6, 4)];
        assert_eq!(summarize(&radio_only, &routes).ids.uplink, Some(4));
        let routes = [default_route(Family::V6, 4), default_route(Family::V4, 3)];
        assert_eq!(summarize(&both, &routes).ids.uplink, Some(3));
    }

    #[test]
    fn of_two_tunnels_the_one_that_is_up_counts() {
        let mut old = raw(1, 53, false, "TrustTunnel");
        old.up = false;
        let new = raw(7, 53, false, "TrustTunnel");
        let ids = |adapters: &[RawAdapter]| summarize(adapters, &[]).ids.tunnel;
        assert_eq!(ids(&[old.clone(), new.clone()]), Some(7));
        assert_eq!(ids(&[new.clone(), old.clone()]), Some(7));
        // Two alike: the lower index.
        old.up = true;
        assert_eq!(ids(&[new, old]), Some(1));
    }

    #[test]
    fn a_guid_becomes_the_number_the_winrt_side_reads() {
        let sys = windows_sys::core::GUID {
            data1: 0x3F25_04E0,
            data2: 0x4F89,
            data3: 0x11D3,
            data4: [0x9A, 0x0C, 0x03, 0x05, 0xE8, 0x2C, 0x33, 0x01],
        };
        let number = imp::guid_u128(&sys);
        assert_eq!(number, 0x3F25_04E0_4F89_11D3_9A0C_0305_E82C_3301);
        // The WinRT reader gets its number from `windows::core::GUID::to_u128`: the same order.
        let core = windows::core::GUID::from_values(sys.data1, sys.data2, sys.data3, sys.data4);
        assert_eq!(number, core.to_u128());
    }

    #[test]
    fn the_ids_carry_the_guids_and_never_a_zero_one() {
        let mut tunnel = raw(1, 53, false, "TrustTunnel");
        tunnel.guid = 0xAAAA;
        let mut cable = raw(3, 6, true, "Cable");
        cable.guid = 0xBBBB;
        let mut hotspot = raw(5, 71, false, "Local Area Connection");
        hotspot.guid = 0;
        let route = default_route(Family::V4, 3);
        let ids = summarize(&[tunnel, cable, hotspot], &[route]).ids;
        assert_eq!(ids.tunnel_guid, Some(0xAAAA));
        assert_eq!(ids.uplink_guid, Some(0xBBBB));
        assert_eq!(ids.hotspot, Some(5));
        assert_eq!(ids.hotspot_guid, None, "a zero GUID is no GUID");
        assert!(AdapterIds::none().tunnel_guid.is_none());
    }

    #[test]
    fn an_adapter_is_found_by_its_guid() {
        let mut cable = raw(3, 6, true, "Cable");
        cable.guid = 0xBBBB;
        let mut radio = raw(4, 71, true, "Radio");
        radio.guid = 0;
        // An adapter without IPv4 has no index of that family.
        let mut silent = raw(0, 6, true, "Silent");
        silent.guid = 0xCCCC;
        let adapters = [cable, radio, silent];
        assert_eq!(index_of(&adapters, 0xBBBB), Some(3));
        assert_eq!(index_of(&adapters, 0xAAAA), None);
        assert_eq!(index_of(&adapters, 0), None, "a zero GUID is no GUID");
        assert_eq!(index_of(&adapters, 0xCCCC), None);
    }

    /// Reads the live adapters, so it never runs with the others.
    #[test]
    #[ignore = "reads the live adapter and route tables"]
    fn the_live_adapters_are_readable() {
        assert!(imp::read_adapters().is_ok_and(|adapters| !adapters.is_empty()));
        let ids = read().unwrap_or_else(|_| panic!("the adapter list")).ids;
        let readings = octets(&ids);
        // Every adapter the ids name can be counted.
        assert!(ids.tunnel.is_none() || readings.tunnel.is_some());
        assert!(ids.hotspot.is_none() || readings.hotspot.is_some());
        assert!(ids.uplink.is_none() || readings.uplink.is_some());
    }
}
