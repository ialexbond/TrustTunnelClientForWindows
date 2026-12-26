//! Does a report of Windows about an interface mean anything to the session?
//!
//! Windows reports every change of every interface, also of a parameter that no connection notices,
//! and on some computers something makes one every four seconds for many minutes. Each report used
//! to end the pause between two questions to the internet ([`crate::probe_pause`]), so the even pace
//! which that pause exists to break was back. A report counts only when the adapters, the ways out
//! or the network behind them are not the ones of before.

use crate::net_egress::{default_route_ifs, enumerate_adapters, AdapterRow};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What a session stands on. No `Debug` on purpose: it holds addresses (D-29).
pub(crate) struct Links {
    /// The adapters that are up: both indices, has an address, has a router, the network's own ID.
    up: BTreeSet<(u32, u32, bool, bool, [u8; 16])>,
    /// The interfaces with a default route, IPv4 and IPv6.
    default_routes: (HashSet<u32>, HashSet<u32>),
    /// The addresses of the PC and its router.
    network: Option<Vec<IpAddr>>,
}

impl Links {
    pub(crate) fn now() -> Self {
        Self {
            up: enumerate_adapters()
                .iter()
                .filter(|a| a.is_up())
                .map(|a| {
                    (
                        a.index,
                        a.ipv6_index,
                        a.has_unicast,
                        a.has_gateway,
                        a.network_guid,
                    )
                })
                .collect(),
            default_routes: default_route_ifs(),
            network: crate::connectivity::physical_network(),
        }
    }

    /// The parts that are not as before, by name only: what they hold stays out of the log (D-29).
    fn parts_other_than(&self, before: &Self) -> Vec<&'static str> {
        [
            (self.up != before.up, "adapters"),
            (
                self.default_routes != before.default_routes,
                "default routes",
            ),
            (self.network != before.network, "own address or router"),
        ]
        .into_iter()
        .filter_map(|(differs, part)| differs.then_some(part))
        .collect()
    }
}

/// How long Windows may still be at work after a report.
const SETTLED_AFTER: Duration = Duration::from_secs(3);

/// Compares the links after a report: at every look until Windows has settled, and once more then.
#[derive(Default)]
pub(crate) struct LinkWatch {
    seen: Option<Links>,
    /// The last report whose links have not settled yet.
    reported_at: Option<Instant>,
    changed_parts: Vec<&'static str>,
}

impl LinkWatch {
    /// A report that gets no look of its own.
    pub(crate) fn note(&mut self) {
        self.reported_at = Some(Instant::now());
    }

    /// One look of the monitor: are the links not the ones of before?
    pub(crate) fn changed(&mut self, reported: bool, read: impl FnOnce() -> Links) -> bool {
        self.changed_at(Instant::now(), reported, read)
    }

    fn changed_at(&mut self, at: Instant, reported: bool, read: impl FnOnce() -> Links) -> bool {
        if reported {
            self.reported_at = Some(at);
        }
        if self.reported_at.is_none() && self.seen.is_some() {
            return false;
        }
        self.reported_at = self
            .reported_at
            .filter(|report| at.saturating_duration_since(*report) < SETTLED_AFTER);
        let now = read();
        self.changed_parts = match &self.seen {
            Some(seen) => now.parts_other_than(seen),
            // Nothing to compare with: only a report says that something changed.
            None if reported => vec!["not seen before"],
            None => Vec::new(),
        };
        self.seen = Some(now);
        !self.changed_parts.is_empty()
    }

    /// What the last change was about, in fixed words.
    pub(crate) fn changed_parts(&self) -> String {
        self.changed_parts.join(", ")
    }
}

/// How often Windows reported each interface since the last summary, by index and type.
static REPORTED: Mutex<BTreeMap<(u32, u32), u32>> = Mutex::new(BTreeMap::new());

/// Runs on a thread of Windows and never waits: a report that finds the lock taken is not counted.
pub(crate) fn count_report(index: u32, if_type: u32) {
    if let Ok(mut reported) = REPORTED.try_lock() {
        *reported.entry((index, if_type)).or_default() += 1;
    }
}

/// Which kinds of adapters were reported since the last call, the most frequent one first. Fixed
/// words and numbers only (D-29): `virtual 298, Wi-Fi 3`.
pub(crate) fn take_reported() -> String {
    let reported = std::mem::take(&mut *REPORTED.lock().unwrap_or_else(|e| e.into_inner()));
    if reported.is_empty() {
        return String::new();
    }
    let adapters = enumerate_adapters();
    let kinds = reported.into_iter().map(|((index, if_type), times)| {
        let adapter = adapters.iter().find(|a| a.owns(index));
        // Hidden ones are not listed, and neither is one that has gone since, our own tunnel too.
        let kind = adapter.map_or_else(|| format!("unlisted {}", type_word(if_type)).into(), kind);
        (kind, times)
    });
    in_words(kinds)
}

fn kind(adapter: &AdapterRow) -> Cow<'static, str> {
    if adapter.is_own_tunnel() {
        "own tunnel".into()
    } else if adapter.is_of_another_vpn() {
        "another VPN".into()
    } else if adapter.looks_virtual() {
        "virtual".into()
    } else {
        type_word(adapter.if_type)
    }
}

/// The interface type as IANA numbers it.
fn type_word(if_type: u32) -> Cow<'static, str> {
    match if_type {
        6 => "cable".into(),
        24 => "loopback".into(),
        53 => "software".into(),
        71 => "Wi-Fi".into(),
        131 => "IPv6 tunnel".into(),
        243 | 244 => "mobile".into(),
        other => format!("type {other}").into(),
    }
}

fn in_words(kinds: impl Iterator<Item = (Cow<'static, str>, u32)>) -> String {
    let mut sums: BTreeMap<Cow<'static, str>, u32> = BTreeMap::new();
    for (kind, times) in kinds {
        *sums.entry(kind).or_default() += times;
    }
    let mut sums: Vec<_> = sums.into_iter().collect();
    sums.sort_by_key(|(_, times)| std::cmp::Reverse(*times));
    let words: Vec<String> = sums
        .iter()
        .map(|(kind, times)| format!("{kind} {times}"))
        .collect();
    words.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Links that go out over the interface with this index.
    fn links(index: u32) -> Links {
        Links {
            up: BTreeSet::new(),
            default_routes: (HashSet::from([index]), HashSet::new()),
            network: None,
        }
    }

    /// Looks of the monitor, 4 s apart, as `(was there a report, what the links are)`.
    fn looks(looks: &[(bool, u32)]) -> Vec<bool> {
        let start = Instant::now();
        let mut watch = LinkWatch::default();
        (0..)
            .zip(looks)
            .map(|(step, (reported, index))| {
                let at = start + Duration::from_secs(4) * step;
                watch.changed_at(at, *reported, || links(*index))
            })
            .collect()
    }

    #[test]
    fn a_report_without_a_change_is_an_ordinary_look() {
        assert_eq!(
            looks(&[(false, 1), (true, 1), (true, 1), (false, 1)]),
            [false; 4]
        );
    }

    #[test]
    fn a_change_counts_once() {
        assert_eq!(
            looks(&[(false, 1), (true, 2), (true, 2), (true, 1)]),
            [false, true, false, true]
        );
    }

    #[test]
    fn a_change_that_comes_a_moment_after_its_report_is_seen_at_the_next_look() {
        assert_eq!(
            looks(&[(false, 1), (true, 1), (false, 2), (false, 2)]),
            [false, false, true, false]
        );
    }

    #[test]
    fn a_report_that_got_no_look_of_its_own_is_made_good_at_the_next_one() {
        let mut watch = LinkWatch::default();
        assert!(!watch.changed(false, || links(1)));
        watch.note();
        let later = Instant::now() + SETTLED_AFTER;
        assert!(watch.changed_at(later, false, || links(2)));
        assert!(!watch.changed_at(later, false, || unreachable!("nothing was reported")));
    }

    #[test]
    fn a_look_right_after_a_report_is_not_the_last_one_that_compares() {
        let reported = Instant::now();
        let mut watch = LinkWatch::default();
        assert!(!watch.changed_at(reported, false, || links(1)));
        assert!(!watch.changed_at(reported, true, || links(1)));
        let soon = reported + Duration::from_millis(200);
        assert!(!watch.changed_at(soon, false, || links(1)));
        assert!(watch.changed_at(soon + SETTLED_AFTER, false, || links(2)));
    }

    #[test]
    fn a_report_before_the_first_look_counts() {
        assert_eq!(looks(&[(true, 1), (true, 1)]), [true, false]);
    }

    #[test]
    fn the_links_of_this_computer_compare_equal_to_themselves() {
        // Windows gives the adapters in no fixed order, and the list must not look like a change.
        let (first, second, third) = (Links::now(), Links::now(), Links::now());
        assert!(
            first.parts_other_than(&second).is_empty()
                || second.parts_other_than(&third).is_empty()
        );
    }

    #[test]
    fn a_change_is_named_by_its_part_and_never_by_an_address() {
        let mut watch = LinkWatch::default();
        watch.changed(true, || links(1));
        assert_eq!(watch.changed_parts(), "not seen before");
        watch.changed(true, || Links {
            network: Some(vec!["192.0.2.7".parse().unwrap()]),
            ..links(2)
        });
        assert_eq!(
            watch.changed_parts(),
            "default routes, own address or router"
        );
    }

    #[test]
    fn the_reports_are_named_by_the_kind_of_the_adapter() {
        let kinds = [("Wi-Fi", 3), ("virtual", 290), ("virtual", 8)];
        let kinds = kinds.map(|(kind, times)| (Cow::from(kind), times));
        assert_eq!(in_words(kinds.into_iter()), "virtual 298, Wi-Fi 3");
        assert_eq!(in_words(std::iter::empty()), "");
        assert_eq!(type_word(9), "type 9");
    }
}
