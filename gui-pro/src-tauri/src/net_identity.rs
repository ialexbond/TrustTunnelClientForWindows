//! Which network is this? A salted hash of the physical default gateway, for the HTTP/3 record.
//!
//! HTTP/3 being throttled is a fact about a NETWORK (a mobile operator, a café, a home line), not
//! about the machine: the same laptop on another network may run HTTP/3 fine (D-02). So the record
//! of «HTTP/3 was slow here» is keyed by the network, and the network is told apart by the MAC of
//! the physical default gateway (fallback: the adapter's non-zero `NetworkGuid`, which Windows
//! keeps per network profile).
//!
//! # Why it is hashed, and the honest limit
//!
//! Nothing raw is stored or logged (D-29): the key is a SHA-256 over a per-install random salt, a
//! domain tag and the identifier bytes. A 48-bit MAC with a known vendor prefix is guessable by
//! brute force with the salt that sits in the same file, so the hash keeps the value from casual
//! reading only; the file stays in the user's own data root and is never exported or sent anywhere.
//!
//! # No identifier means no memory
//!
//! When the OS gives no usable identifier (no physical default route, no ARP entry and a zero
//! GUID), `network_key` returns `None` and the record store reads and writes nothing: today's
//! behaviour, never a wrong HTTP/2. A hotspot whose gateway MAC is randomised on every tether
//! costs one more slow minute per tether and nothing else (assumption A6).

use sha2::{Digest, Sha256};

/// Domain tag of a key made from a gateway MAC.
const TAG_GATEWAY_MAC: &[u8] = b"gw-mac";
/// Domain tag of a key made from the adapter's network GUID. A different tag keeps the two kinds
/// of key apart even when the identifier bytes happen to coincide.
const TAG_NETWORK_GUID: &[u8] = b"net-guid";

/// Raw facts about the network, as sampled from the OS.
///
/// No `Debug` derive on purpose: a raw MAC or GUID must have no format path at all (D-29), so no
/// `{:?}` anywhere can print one by accident.
pub(crate) struct GatewaySample {
    pub(crate) mac: Option<[u8; 6]>,
    pub(crate) network_guid: Option<[u8; 16]>,
}

/// All-zero and broadcast addresses name no device.
fn usable_mac(mac: &[u8; 6]) -> bool {
    *mac != [0u8; 6] && *mac != [0xffu8; 6]
}

fn usable_guid(guid: &[u8; 16]) -> bool {
    *guid != [0u8; 16]
}

/// `SHA-256(len(salt) | salt | len(tag) | tag | bytes)` as 64 lowercase hex characters. The length
/// prefixes make the three inputs unambiguous, so no salt/tag/value split can collide with another.
pub(crate) fn salted_hash(salt: &[u8], tag: &[u8], bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((salt.len() as u64).to_le_bytes());
    hasher.update(salt);
    hasher.update([tag.len() as u8]);
    hasher.update(tag);
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The network key for `sample` under `salt`: the gateway MAC when it is usable, else the network
/// GUID, else `None` (no memory, see the module doc).
pub(crate) fn network_key(salt: &[u8], sample: &GatewaySample) -> Option<String> {
    if let Some(mac) = sample.mac.as_ref().filter(|m| usable_mac(m)) {
        return Some(salted_hash(salt, TAG_GATEWAY_MAC, mac));
    }
    if let Some(guid) = sample.network_guid.as_ref().filter(|g| usable_guid(g)) {
        return Some(salted_hash(salt, TAG_NETWORK_GUID, guid));
    }
    None
}

// --- Choosing the gateway ---------------------------------------------------------------------
//
// The rule is a pure function over plain facts, so it is unit-testable without a live network
// stack; the Windows half below only fills those facts from IP Helper. Interface indexes are
// resolved fresh on every call and never stored: they are not persistent across reboots or
// re-plugs.

/// `NL_NEIGHBOR_STATE` values that carry a trustworthy link-layer address: probe, delay, stale,
/// reachable, permanent. Unreachable (0) and incomplete (1) do not.
const NEIGHBOUR_USABLE_STATES: [i32; 5] = [2, 3, 4, 5, 6];

/// One adapter, reduced to what the gateway choice needs.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct AdapterFact {
    /// IPv4 interface index.
    pub(crate) index: u32,
    pub(crate) physical: bool,
    /// Matches the known virtual / VPN adapter patterns (Radmin, Hamachi, Hyper-V, ...).
    pub(crate) virtual_like: bool,
    /// Our own tunnel (`TrustTunnel (x)`): once up it holds the default route, and a network key
    /// made from it would describe the tunnel, not the user's network.
    pub(crate) own_tunnel: bool,
    pub(crate) network_guid: [u8; 16],
}

/// One IPv4 default route (prefix length 0).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct RouteFact {
    pub(crate) if_index: u32,
    pub(crate) route_metric: u32,
    pub(crate) interface_metric: u32,
    pub(crate) next_hop: [u8; 4],
}

/// One entry of the IPv4 neighbour (ARP) table.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct NeighbourFact {
    pub(crate) if_index: u32,
    pub(crate) ip: [u8; 4],
    /// `NL_NEIGHBOR_STATE`.
    pub(crate) state: i32,
    /// `None` unless the entry carries a 6-byte address.
    pub(crate) mac: Option<[u8; 6]>,
}

/// The chosen physical default gateway. No `Debug`, for the same reason as `GatewaySample`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct GatewayChoice {
    pub(crate) if_index: u32,
    pub(crate) next_hop: [u8; 4],
    pub(crate) mac: Option<[u8; 6]>,
    pub(crate) network_guid: Option<[u8; 16]>,
}

/// The physical default gateway: the IPv4 /0 route with the lowest route metric plus interface
/// metric (what Windows routing itself sums) among physical, non-virtual, non-own-tunnel
/// adapters, with the MAC of its next hop taken from a usable neighbour entry on the same
/// interface. A missing or unusable entry gives `mac: None`; the adapter's own non-zero network
/// GUID is returned as the fallback identifier either way.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn choose_gateway(
    adapters: &[AdapterFact],
    routes: &[RouteFact],
    neighbours: &[NeighbourFact],
) -> Option<GatewayChoice> {
    let eligible = |if_index: u32| {
        adapters
            .iter()
            .find(|a| a.index == if_index)
            .filter(|a| a.physical && !a.virtual_like && !a.own_tunnel)
    };
    // Ties go to the lowest interface index, so the answer does not depend on table order.
    let best = routes
        .iter()
        .filter(|r| eligible(r.if_index).is_some())
        .min_by_key(|r| {
            (
                r.route_metric.saturating_add(r.interface_metric),
                r.if_index,
            )
        })?;
    let adapter = eligible(best.if_index)?;
    let mac = neighbours
        .iter()
        .filter(|n| {
            n.if_index == best.if_index
                && n.ip == best.next_hop
                && NEIGHBOUR_USABLE_STATES.contains(&n.state)
        })
        .find_map(|n| n.mac.filter(usable_mac));
    Some(GatewayChoice {
        if_index: best.if_index,
        next_hop: best.next_hop,
        mac,
        network_guid: Some(adapter.network_guid).filter(usable_guid),
    })
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpForwardTable2, GetIpInterfaceEntry, GetIpNetTable2,
        InitializeIpInterfaceEntry, ResolveIpNetEntry2, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
        MIB_IPINTERFACE_ROW, MIB_IPNET_ROW2, MIB_IPNET_TABLE2,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    fn adapters() -> Vec<AdapterFact> {
        crate::net_egress::enumerate_adapters()
            .iter()
            .filter(|a| a.index != 0)
            .map(|a| AdapterFact {
                index: a.index,
                physical: a.is_physical(),
                virtual_like: a.looks_virtual(),
                own_tunnel: a.is_own_tunnel(),
                network_guid: a.network_guid,
            })
            .collect()
    }

    /// The interface metric Windows adds to the route metric, `None` when the interface is gone.
    fn interface_metric(index: u32) -> Option<u32> {
        // SAFETY: a zeroed MIB_IPINTERFACE_ROW is a valid plain C struct; the documented
        // Initialize -> set keys -> Get pattern fills it, and we read it only on success.
        unsafe {
            let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
            InitializeIpInterfaceEntry(&mut row);
            row.Family = AF_INET;
            row.InterfaceIndex = index;
            if GetIpInterfaceEntry(&mut row) != 0 {
                return None;
            }
            Some(row.Metric)
        }
    }

    fn routes() -> Vec<RouteFact> {
        let mut out = Vec::new();
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIpForwardTable2 allocates; we read NumEntries rows and call FreeMibTable
        // exactly once. `Table` is a flexible array member declared as `[T; 1]`, so we take its
        // address rather than a reference to the 1-element array (whose provenance would not
        // cover row 1 and beyond).
        unsafe {
            if GetIpForwardTable2(AF_INET, &mut table) != 0 || table.is_null() {
                return out;
            }
            let n = (*table).NumEntries as usize;
            let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IPFORWARD_ROW2;
            for i in 0..n {
                let row = &*rows.add(i);
                if row.DestinationPrefix.PrefixLength != 0 {
                    continue;
                }
                out.push(RouteFact {
                    if_index: row.InterfaceIndex,
                    route_metric: row.Metric,
                    // An interface Windows no longer knows gets the largest metric, so its
                    // route can never win over a live one.
                    interface_metric: interface_metric(row.InterfaceIndex).unwrap_or(u32::MAX),
                    next_hop: row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                });
            }
            FreeMibTable(table as *const c_void);
        }
        out
    }

    fn mac_of(row: &MIB_IPNET_ROW2) -> Option<[u8; 6]> {
        if row.PhysicalAddressLength != 6 {
            return None;
        }
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&row.PhysicalAddress[..6]);
        Some(mac)
    }

    fn neighbours() -> Vec<NeighbourFact> {
        let mut out = Vec::new();
        let mut table: *mut MIB_IPNET_TABLE2 = std::ptr::null_mut();
        // SAFETY: same allocate / read NumEntries rows / FreeMibTable-once pattern as `routes`.
        unsafe {
            if GetIpNetTable2(AF_INET, &mut table) != 0 || table.is_null() {
                return out;
            }
            let n = (*table).NumEntries as usize;
            let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IPNET_ROW2;
            for i in 0..n {
                let row = &*rows.add(i);
                out.push(NeighbourFact {
                    if_index: row.InterfaceIndex,
                    ip: row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                    state: row.State,
                    mac: mac_of(row),
                });
            }
            FreeMibTable(table as *const c_void);
        }
        out
    }

    /// One `ResolveIpNetEntry2` for the chosen next hop (assumption A5): it sends a local ARP
    /// request only, nothing leaves the local link, and a failure simply means no MAC.
    fn resolve(if_index: u32, ip: [u8; 4]) -> Option<[u8; 6]> {
        // SAFETY: a zeroed MIB_IPNET_ROW2 is a valid plain C struct; we set the documented key
        // fields (address family, address, interface index) and read the result only on success.
        unsafe {
            let mut row: MIB_IPNET_ROW2 = std::mem::zeroed();
            row.Address.Ipv4.sin_family = AF_INET;
            row.Address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip);
            row.InterfaceIndex = if_index;
            if ResolveIpNetEntry2(&mut row, std::ptr::null()) != 0 {
                return None;
            }
            mac_of(&row)
        }
    }

    pub(super) fn sample() -> GatewaySample {
        let Some(mut choice) = choose_gateway(&adapters(), &routes(), &neighbours()) else {
            return GatewaySample {
                mac: None,
                network_guid: None,
            };
        };
        if choice.mac.is_none() && choice.next_hop != [0u8; 4] {
            choice.mac = resolve(choice.if_index, choice.next_hop).filter(usable_mac);
        }
        GatewaySample {
            mac: choice.mac,
            network_guid: choice.network_guid,
        }
    }
}

/// Run `f` in place, handing the async worker it runs on back to the runtime first when it runs on
/// one (LC-09). The sample is reached from async connect paths (`prepare_spawn_config` on the
/// window, tray and walk doors), and `ResolveIpNetEntry2` waits for an ARP answer: after a router
/// failure the gateway entry reads Unreachable and each respawn would otherwise block a runtime
/// worker for the ARP timeout. A current-thread runtime and a plain thread run `f` directly
/// (`block_in_place` would panic on the former).
pub(crate) fn off_the_async_worker<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Sample the physical default gateway now. Nothing here logs a MAC, GUID, index or address.
#[cfg(windows)]
pub(crate) fn read_gateway_sample() -> GatewaySample {
    off_the_async_worker(win::sample)
}

/// Off Windows there is no sample: no identifier, so no memory.
#[cfg(not(windows))]
pub(crate) fn read_gateway_sample() -> GatewaySample {
    GatewaySample {
        mac: None,
        network_guid: None,
    }
}

/// The key of the network this machine is on right now, `None` when it cannot be told.
#[allow(dead_code)] // the record store samples once and keys through `network_key`
pub(crate) fn current_network_key(salt: &[u8]) -> Option<String> {
    network_key(salt, &read_gateway_sample())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x00, 0x15, 0x5d, 0x00, 0x00, 0x01];

    /// LC-09: a sample that waits on an ARP answer must not hold the only async worker. With one
    /// worker, a task spawned before the wait runs during it only when the wait was handed off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_blocking_sample_leaves_the_async_worker_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        // The sampling task runs on the only worker (the test body itself runs on the test
        // thread), and the task it spawns waits for that worker.
        let seen_during_wait = tokio::spawn(async {
            let ran = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&ran);
            let other = tokio::spawn(async move { flag.store(true, Ordering::SeqCst) });
            let seen = off_the_async_worker(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                ran.load(Ordering::SeqCst)
            });
            other.await.unwrap();
            seen
        })
        .await
        .unwrap();
        assert!(
            seen_during_wait,
            "the other task ran while the sample waited"
        );
    }

    /// The same call outside a runtime and on a current-thread runtime runs in place and never
    /// panics (`block_in_place` would panic on a current-thread runtime).
    #[tokio::test]
    async fn the_hand_off_runs_in_place_on_a_current_thread_runtime() {
        assert_eq!(off_the_async_worker(|| 7), 7);
    }

    /// `block_on` threads (the test body here, the app's exit path) and blocking-pool threads are
    /// not async workers: the call runs there without a panic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_hand_off_is_safe_off_the_workers_of_a_multi_thread_runtime() {
        assert_eq!(off_the_async_worker(|| 5), 5);
        let pooled = tokio::task::spawn_blocking(|| off_the_async_worker(|| 6))
            .await
            .unwrap();
        assert_eq!(pooled, 6);
    }

    #[test]
    fn the_hand_off_runs_in_place_outside_a_runtime() {
        assert_eq!(off_the_async_worker(|| 8), 8);
    }

    #[test]
    fn the_windows_sample_goes_through_the_hand_off() {
        let source: String = include_str!("./net_identity.rs")
            .replace("\r\n", "\n")
            .split_whitespace()
            .collect();
        let head = format!(
            "{}{}",
            "#[cfg(windows)]pub(crate)fn", "read_gateway_sample()->GatewaySample{"
        );
        let body = source
            .split(head.as_str())
            .nth(1)
            .expect("the Windows sampler");
        let body = &body[..body.find('}').unwrap_or(body.len())];
        assert_eq!(body, "off_the_async_worker(win::sample)");
    }

    fn mac_sample() -> GatewaySample {
        GatewaySample {
            mac: Some(MAC),
            network_guid: None,
        }
    }

    #[test]
    fn network_key_is_64_lowercase_hex_and_stable() {
        let a = network_key(b"salt-1", &mac_sample()).expect("a MAC gives a key");
        assert_eq!(a.len(), 64);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert_eq!(Some(a), network_key(b"salt-1", &mac_sample()));
    }

    #[test]
    fn another_salt_gives_another_key() {
        assert_ne!(
            network_key(b"salt-1", &mac_sample()),
            network_key(b"salt-2", &mac_sample())
        );
    }

    #[test]
    fn another_mac_gives_another_key() {
        let other = GatewaySample {
            mac: Some([0x00, 0x15, 0x5d, 0x00, 0x00, 0x02]),
            network_guid: None,
        };
        assert_ne!(network_key(b"s", &mac_sample()), network_key(b"s", &other));
    }

    #[test]
    fn no_identifier_means_no_key() {
        let zero_mac = GatewaySample {
            mac: Some([0; 6]),
            network_guid: Some([0; 16]),
        };
        assert!(network_key(b"s", &zero_mac).is_none());
        let none = GatewaySample {
            mac: None,
            network_guid: None,
        };
        assert!(network_key(b"s", &none).is_none());
        let broadcast = GatewaySample {
            mac: Some([0xff; 6]),
            network_guid: None,
        };
        assert!(network_key(b"s", &broadcast).is_none());
    }

    #[test]
    fn guid_fallback_uses_its_own_domain_tag() {
        let mut guid = [0u8; 16];
        guid[..6].copy_from_slice(&MAC);
        let by_guid = GatewaySample {
            mac: None,
            network_guid: Some(guid),
        };
        let key = network_key(b"s", &by_guid).expect("a non-zero GUID gives a key");
        assert_ne!(Some(key), network_key(b"s", &mac_sample()));
    }

    #[test]
    fn a_mac_wins_over_the_guid() {
        let both = GatewaySample {
            mac: Some(MAC),
            network_guid: Some([7; 16]),
        };
        assert_eq!(network_key(b"s", &both), network_key(b"s", &mac_sample()));
    }

    // --- choose_gateway ---

    fn adapter(index: u32) -> AdapterFact {
        AdapterFact {
            index,
            physical: true,
            virtual_like: false,
            own_tunnel: false,
            network_guid: [index as u8; 16],
        }
    }

    fn route(if_index: u32, route_metric: u32, interface_metric: u32, hop: [u8; 4]) -> RouteFact {
        RouteFact {
            if_index,
            route_metric,
            interface_metric,
            next_hop: hop,
        }
    }

    fn neighbour(if_index: u32, ip: [u8; 4], state: i32, mac: Option<[u8; 6]>) -> NeighbourFact {
        NeighbourFact {
            if_index,
            ip,
            state,
            mac,
        }
    }

    const HOP_A: [u8; 4] = [192, 168, 1, 1];
    const HOP_B: [u8; 4] = [10, 0, 0, 1];
    const MAC_A: [u8; 6] = [0xaa, 0xbb, 0xcc, 0x00, 0x00, 0x01];
    const MAC_B: [u8; 6] = [0xaa, 0xbb, 0xcc, 0x00, 0x00, 0x02];

    #[test]
    fn the_lowest_route_plus_interface_metric_wins() {
        let adapters = [adapter(3), adapter(4)];
        // Interface 3 has the lower route metric, but 4 wins on the sum, as in Windows routing.
        let routes = [route(3, 0, 50, HOP_A), route(4, 10, 5, HOP_B)];
        let neighbours = [
            neighbour(3, HOP_A, 5, Some(MAC_A)),
            neighbour(4, HOP_B, 5, Some(MAC_B)),
        ];
        let choice = choose_gateway(&adapters, &routes, &neighbours).expect("a gateway");
        assert_eq!(choice.if_index, 4);
        assert_eq!(choice.mac, Some(MAC_B));
    }

    #[test]
    fn the_own_tunnel_and_virtual_adapters_are_ignored_even_with_a_lower_metric() {
        let mut tunnel = adapter(9);
        tunnel.own_tunnel = true;
        let mut radmin = adapter(8);
        radmin.virtual_like = true;
        let adapters = [adapter(3), tunnel, radmin];
        let routes = [
            route(9, 0, 1, [10, 8, 0, 1]),
            route(8, 0, 1, [26, 0, 0, 1]),
            route(3, 25, 25, HOP_A),
        ];
        let neighbours = [
            neighbour(9, [10, 8, 0, 1], 6, Some(MAC_B)),
            neighbour(3, HOP_A, 4, Some(MAC_A)),
        ];
        let choice = choose_gateway(&adapters, &routes, &neighbours).expect("a gateway");
        assert_eq!(choice.if_index, 3);
        assert_eq!(choice.mac, Some(MAC_A));
    }

    #[test]
    fn a_route_on_a_non_physical_adapter_is_not_a_gateway() {
        let mut wwan_down = adapter(5);
        wwan_down.physical = false;
        assert!(choose_gateway(&[wwan_down], &[route(5, 0, 1, HOP_A)], &[]).is_none());
        assert!(choose_gateway(&[], &[route(5, 0, 1, HOP_A)], &[]).is_none());
    }

    #[test]
    fn no_usable_neighbour_gives_no_mac_but_keeps_the_adapter_guid() {
        let adapters = [adapter(3)];
        let routes = [route(3, 0, 25, HOP_A)];
        // Incomplete (1) and unreachable (0) carry no trustworthy address; another next hop and
        // another interface do not count either.
        let neighbours = [
            neighbour(3, HOP_A, 1, Some(MAC_A)),
            neighbour(3, HOP_A, 0, Some(MAC_A)),
            neighbour(3, HOP_B, 5, Some(MAC_B)),
            neighbour(4, HOP_A, 5, Some(MAC_B)),
        ];
        let choice = choose_gateway(&adapters, &routes, &neighbours).expect("a gateway");
        assert_eq!(choice.mac, None);
        assert_eq!(choice.network_guid, Some([3u8; 16]));
        assert_eq!(choice.next_hop, HOP_A);
    }

    #[test]
    fn every_trustworthy_neighbour_state_is_accepted() {
        for state in [2, 3, 4, 5, 6] {
            let choice = choose_gateway(
                &[adapter(3)],
                &[route(3, 0, 25, HOP_A)],
                &[neighbour(3, HOP_A, state, Some(MAC_A))],
            )
            .expect("a gateway");
            assert_eq!(choice.mac, Some(MAC_A), "state {state}");
        }
    }

    #[test]
    fn an_all_zero_or_broadcast_mac_counts_as_absent() {
        for bad in [[0u8; 6], [0xffu8; 6]] {
            let choice = choose_gateway(
                &[adapter(3)],
                &[route(3, 0, 25, HOP_A)],
                &[neighbour(3, HOP_A, 5, Some(bad))],
            )
            .expect("a gateway");
            assert_eq!(choice.mac, None);
        }
    }

    #[test]
    fn a_zero_adapter_guid_is_not_a_fallback_identifier() {
        let mut a = adapter(3);
        a.network_guid = [0; 16];
        let choice = choose_gateway(&[a], &[route(3, 0, 25, HOP_A)], &[]).expect("a gateway");
        assert!(choice.network_guid.is_none());
    }

    /// Reads the real routing and ARP tables of the machine it runs on, so it is not part of the
    /// normal run: `run-rust-lib-tests.ps1 net_identity::tests::live_sample --ignored` for a manual
    /// look. It asserts only that the Win32 calls return without a crash.
    #[cfg(windows)]
    #[test]
    #[ignore = "reads this machine's real network tables"]
    fn live_sample_does_not_panic() {
        let sample = read_gateway_sample();
        let _ = network_key(b"s", &sample);
    }
}
