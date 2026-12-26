//! Which way do the devices' bytes go (D-32, D-17)? The byte counters of the three adapters are the
//! only witness the app has: Windows may set the forwarding flags and still send the devices around
//! the tunnel, and a start call that returned success says nothing about traffic.
//!
//! Reading one window of growth: D is what the hotspot sent to the devices, T what came in through
//! the tunnel, U what came in over the uplink, S = U - T the surplus. Everything a device gets past
//! the tunnel is in U and not in T, so S is at least D. The PC's own traffic through the tunnel adds
//! only its sealing overhead to S, and its own traffic past the tunnel only makes S larger: a busy
//! PC can therefore never turn the cable into the tunnel. The reverse is not true. Devices over the
//! cable beside a PC load through the tunnel look exactly like devices in the tunnel beside direct
//! PC traffic, in one window or in ten. A surplus alone must therefore not stop a sharing. Only a
//! tunnel that holds less than half of the devices' bytes cannot be carrying them.
//!
//! Known limit: bytes a phone loads from this PC itself are in D only. They stop nothing: `Cable` needs
//! a surplus as large as they are.
//!
//! Pure: every time value is an argument, so the tests never sleep.

use std::time::{Duration, Instant};

use super::adapters::{Octets, Readings};

/// Tunnel output from which a silent flood is suspected.
const RUNAWAY_FROM: u64 = 20 * 1024 * 1024;
/// Less than this to the devices proves nothing.
const MIN_TO_DEVICES: u64 = 256 * 1024;
/// A window younger than this proves nothing.
const MIN_AGE: Duration = Duration::from_secs(3);
/// A window that gathered too little traffic is closed after this long, and a new one begins.
const MAX_AGE: Duration = Duration::from_secs(30);

/// The growth of the six counters over some time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Sums {
    pub hs_in: u64,
    pub hs_out: u64,
    pub tun_in: u64,
    pub tun_out: u64,
    pub up_in: u64,
    pub up_out: u64,
}

impl Sums {
    /// The growth of another stretch added to this one.
    pub(crate) fn add(&mut self, other: Sums) {
        self.hs_in = self.hs_in.saturating_add(other.hs_in);
        self.hs_out = self.hs_out.saturating_add(other.hs_out);
        self.tun_in = self.tun_in.saturating_add(other.tun_in);
        self.tun_out = self.tun_out.saturating_add(other.tun_out);
        self.up_in = self.up_in.saturating_add(other.up_in);
        self.up_out = self.up_out.saturating_add(other.up_out);
    }
}

/// One window: the growth since it began and how long ago that was.
struct Window {
    sums: Sums,
    age: Duration,
}

/// What one window says about the way of the devices' bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bytes {
    /// Too little traffic or too young to say.
    Waiting,
    Tunnel,
    Cable,
    Unclear,
    /// The tunnel takes a flood and nothing leaves over the uplink.
    Runaway,
}

/// The verdict on one window, first match wins, integer arithmetic.
fn judge(window: &Window) -> Bytes {
    let sums = &window.sums;
    // Wide enough for every product below, whatever the counters hold.
    let wide = |value: u64| i128::from(value);
    let (d, t, u) = (wide(sums.hs_out), wide(sums.tun_in), wide(sums.up_in));
    if sums.tun_out >= RUNAWAY_FROM && wide(sums.up_out) * 10 < wide(sums.tun_out) {
        return Bytes::Runaway;
    }
    if sums.hs_out < MIN_TO_DEVICES || window.age < MIN_AGE {
        return Bytes::Waiting;
    }
    // Everything that comes in through the tunnel also comes in over the uplink, sealed.
    if u * 10 < t * 9 {
        return Bytes::Unclear;
    }
    let surplus = u - t;
    // A tunnel that holds less than half of the devices' bytes cannot be carrying them, and what
    // is left over, less the tunnel's own overhead, is most of what they got.
    if t * 2 < d && (surplus - t / 10) * 5 >= d * 4 {
        return Bytes::Cable;
    }
    // The tunnel holds nearly all of it, the surplus is small, and the tunnel is small enough for
    // its overhead not to hide the answer.
    if t * 5 >= d * 4 && surplus * 10 <= d * 3 && (t / 10) * 10 <= d * 3 {
        return Bytes::Tunnel;
    }
    Bytes::Unclear
}

#[derive(Clone, Copy)]
struct Base {
    hotspot: Option<Octets>,
    tunnel: Option<Octets>,
    uplink: Option<Octets>,
}

/// Turns readings of the counters into windows and verdicts.
pub(crate) struct PathMeter {
    base: Option<Base>,
    began: Option<Instant>,
    sums: Sums,
}

impl PathMeter {
    pub(crate) fn new() -> Self {
        Self {
            base: None,
            began: None,
            sums: Sums::default(),
        }
    }

    /// Forgets the window and the bases: the next reading begins a new one.
    pub(crate) fn restart(&mut self) {
        *self = Self::new();
    }

    /// One more reading. Returns the verdict when a window closes: any but `Waiting`, or 30 s
    /// without enough traffic.
    pub(crate) fn push(&mut self, now: Instant, readings: Readings) -> Option<Bytes> {
        let (Some(base), Some(began)) = (self.base, self.began) else {
            self.begin(now, readings);
            return None;
        };
        let Some(grown) = grow(&base, &readings) else {
            self.begin(now, readings);
            return None;
        };
        self.sums.add(grown);
        self.base = Some(Base::of(&readings));
        let window = Window {
            sums: self.sums,
            age: now.saturating_duration_since(began),
        };
        let bytes = judge(&window);
        if bytes == Bytes::Waiting && window.age < MAX_AGE {
            return None;
        }
        self.begin(now, readings);
        Some(bytes)
    }

    /// A window begins with this reading as its base.
    fn begin(&mut self, now: Instant, readings: Readings) {
        self.base = Some(Base::of(&readings));
        self.began = Some(now);
        self.sums = Sums::default();
    }
}

impl Base {
    fn of(readings: &Readings) -> Self {
        Self {
            hotspot: readings.hotspot,
            tunnel: readings.tunnel,
            uplink: readings.uplink,
        }
    }
}

/// The growth of one adapter since its base. A new adapter index is another adapter, and a value
/// below its base is a counter that restarted: neither is a growth.
fn one(base: Octets, now: Octets) -> Option<(u64, u64)> {
    if base.index != now.index {
        return None;
    }
    Some((
        now.input.checked_sub(base.input)?,
        now.output.checked_sub(base.output)?,
    ))
}

/// The growth of the three adapters, or `None` when the window cannot go on: the hotspot or the
/// uplink cannot be read (now or at the base), or any adapter is a new one or went backwards. A
/// tunnel that is gone counts as no tunnel traffic, so a gap can be judged; a tunnel that comes
/// back has no base and begins a new window.
fn grow(base: &Base, now: &Readings) -> Option<Sums> {
    let (hs_in, hs_out) = one(base.hotspot?, now.hotspot?)?;
    let (up_in, up_out) = one(base.uplink?, now.uplink?)?;
    let (tun_in, tun_out) = match (base.tunnel, now.tunnel) {
        (_, None) => (0, 0),
        (None, Some(_)) => return None,
        (Some(before), Some(after)) => one(before, after)?,
    };
    Some(Sums {
        hs_in,
        hs_out,
        tun_in,
        tun_out,
        up_in,
        up_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: u64 = 10_000_000;

    fn win(hs_out: u64, tun_in: u64, up_in: u64) -> Window {
        Window {
            sums: Sums {
                hs_out,
                tun_in,
                up_in,
                // The tunnel's sealed output is carried by the uplink, as it always is.
                tun_out: tun_in / 10,
                up_out: tun_in / 10,
                ..Sums::default()
            },
            age: Duration::from_secs(10),
        }
    }

    fn pct(value: u64, percent: u64) -> u64 {
        value * percent / 100
    }

    /// The devices go over the cable; the PC loads `load` bytes through the tunnel meanwhile.
    fn over_the_cable(devices: u64, load: u64, overhead: u64) -> Window {
        win(devices, load, load + pct(load, overhead) + devices)
    }

    /// The devices go through the tunnel, beside a PC load of `load` bytes through it.
    fn in_the_tunnel(devices: u64, load: u64, overhead: u64) -> Window {
        let through = devices + load;
        win(devices, through, through + pct(through, overhead))
    }

    #[test]
    fn the_evidence_numbers_are_the_cable() {
        // Evidence run 2: 11.46 MB to the devices, 2.42 MB in through the tunnel, 13.98 MB in over
        // the uplink.
        let w = win(11_460_000, 2_420_000, 13_980_000);
        assert_eq!(judge(&w), Bytes::Cable);
    }

    #[test]
    fn devices_over_the_cable_with_a_busy_tunnel() {
        for overhead in [3, 5, 8] {
            for (load_pct, want) in [
                (20, Bytes::Cable),
                (100, Bytes::Unclear),
                (200, Bytes::Unclear),
                (500, Bytes::Unclear),
            ] {
                let w = over_the_cable(D, pct(D, load_pct), overhead);
                assert_eq!(judge(&w), want, "load {load_pct} %, overhead {overhead} %");
            }
        }
        // 11.46 MB over the cable beside 30 MB in the tunnel.
        assert_eq!(
            judge(&over_the_cable(11_460_000, 30_000_000, 5)),
            Bytes::Unclear
        );
    }

    #[test]
    fn devices_in_the_tunnel_with_a_busy_tunnel() {
        for overhead in [3, 5, 8] {
            for (load_pct, want) in [
                (20, Bytes::Tunnel),
                (100, Bytes::Tunnel),
                (200, Bytes::Tunnel),
                (500, Bytes::Unclear),
            ] {
                let w = in_the_tunnel(D, pct(D, load_pct), overhead);
                assert_eq!(judge(&w), want, "load {load_pct} %, overhead {overhead} %");
            }
            assert_eq!(judge(&in_the_tunnel(D, 0, overhead)), Bytes::Tunnel);
        }
    }

    #[test]
    fn pc_direct_traffic_never_stops_a_working_sharing() {
        // Devices in the tunnel, the PC loads 1 and 3 times their bytes past it: every window of a
        // long run is unclear, never cable, so nothing counts toward a stop.
        for direct in [D, 3 * D] {
            let mut meter = PathMeter::new();
            let t0 = Instant::now();
            let mut total = Totals::default();
            assert!(meter.push(t0, total.readings()).is_none());
            let mut windows = 0;
            for second in 1..=120u64 {
                // Per second: 1 MB to the devices through the tunnel, plus direct PC traffic.
                total.grow(Sums {
                    hs_out: 1_000_000,
                    tun_in: 1_000_000,
                    tun_out: 100_000,
                    up_in: 1_050_000 + direct / 10,
                    up_out: 150_000,
                    ..Sums::default()
                });
                if let Some(bytes) = meter.push(t0 + Duration::from_secs(second), total.readings())
                {
                    windows += 1;
                    assert_eq!(bytes, Bytes::Unclear, "direct {direct}");
                }
            }
            assert!(windows >= 30, "{windows} windows judged");
        }
    }

    #[test]
    fn no_load_turns_the_cable_into_the_tunnel() {
        // Devices over the cable; the PC loads anything from nothing to 20 times their bytes, through
        // the tunnel, past it, or both. The answer is never `tunnel`.
        for overhead in [0, 3, 8, 15] {
            for through in 0..=40u64 {
                for past in 0..=40u64 {
                    let through = through * D / 2;
                    let past = past * D / 2;
                    let w = win(D, through, through + pct(through, overhead) + D + past);
                    assert_ne!(
                        judge(&w),
                        Bytes::Tunnel,
                        "through {through}, past {past}, overhead {overhead} %"
                    );
                }
            }
        }
    }

    #[test]
    fn the_surplus_is_measured_against_the_devices_not_the_tunnel() {
        // A tunnel three times the devices' bytes with a surplus of half of them: the surplus is far
        // above a tenth of what the devices got, and only a comparison with the tunnel's own volume
        // would let it pass as overhead.
        assert_eq!(judge(&win(D, 3 * D, 3 * D + D / 2)), Bytes::Unclear);
        // The same surplus beside a tunnel that holds all of it is still more than overhead.
        assert_eq!(judge(&win(D, D, D + D / 2)), Bytes::Unclear);
        // Overhead alone, a twentieth of the tunnel, is what a working tunnel shows.
        assert_eq!(judge(&win(D, 3 * D, 3 * D + 3 * D / 20)), Bytes::Tunnel);
    }

    #[test]
    fn an_uplink_that_counts_less_than_the_tunnel_is_unclear() {
        // Everything in the tunnel comes in over the uplink: an uplink below nine tenths of the
        // tunnel means the uplink reading is wrong.
        assert_eq!(judge(&win(D, D, D / 2)), Bytes::Unclear);
        assert_eq!(judge(&win(D, D, 8 * D / 10)), Bytes::Unclear);
        assert_eq!(judge(&win(D, D, 9 * D / 10)), Bytes::Tunnel);
    }

    #[test]
    fn little_traffic_proves_nothing() {
        // Cable-shaped numbers, but under 256 KiB to the devices.
        let mut w = over_the_cable(255 * 1024, 0, 5);
        assert_eq!(judge(&w), Bytes::Waiting);
        w = over_the_cable(256 * 1024, 0, 5);
        assert_eq!(judge(&w), Bytes::Cable);
        // Enough traffic in a window younger than 3 s.
        let mut young = over_the_cable(D, 0, 5);
        young.age = Duration::from_millis(2_999);
        assert_eq!(judge(&young), Bytes::Waiting);
        young.age = Duration::from_secs(3);
        assert_eq!(judge(&young), Bytes::Cable);
    }

    #[test]
    fn a_silent_tunnel_flood_is_runaway() {
        let mut w = win(0, 0, 0);
        w.sums.tun_out = 20 * 1024 * 1024;
        w.sums.up_out = 2 * 1024 * 1024 - 1;
        assert_eq!(judge(&w), Bytes::Runaway);
        // It does not wait for traffic to the devices or for the age of the window.
        w.age = Duration::from_millis(500);
        assert_eq!(judge(&w), Bytes::Runaway);
        w.sums.tun_out = 20 * 1024 * 1024 - 1;
        assert_eq!(judge(&w), Bytes::Waiting);
    }

    #[test]
    fn a_real_upload_is_not_runaway() {
        let mut w = win(0, 0, 0);
        w.sums.tun_out = 50 * 1024 * 1024;
        w.sums.up_out = 52 * 1024 * 1024;
        assert_eq!(judge(&w), Bytes::Waiting);
        w.sums.up_out = 5 * 1024 * 1024;
        assert_eq!(
            judge(&w),
            Bytes::Waiting,
            "exactly a tenth is still carried"
        );
    }

    /// Cumulative counters of three adapters, as the readings show them.
    #[derive(Default)]
    struct Totals {
        sums: Sums,
        /// Which index each adapter shows now.
        indexes: [u32; 3],
        tunnel_gone: bool,
    }

    impl Totals {
        fn grow(&mut self, by: Sums) {
            self.sums.add(by);
        }

        fn readings(&self) -> Readings {
            let octets = |slot: usize, input: u64, output: u64| {
                Some(Octets {
                    index: 10 + slot as u32 + self.indexes[slot],
                    input,
                    output,
                })
            };
            Readings {
                hotspot: octets(0, self.sums.hs_in, self.sums.hs_out),
                tunnel: if self.tunnel_gone {
                    None
                } else {
                    octets(1, self.sums.tun_in, self.sums.tun_out)
                },
                uplink: octets(2, self.sums.up_in, self.sums.up_out),
            }
        }
    }

    fn cable_second() -> Sums {
        Sums {
            hs_out: 500_000,
            hs_in: 40_000,
            up_in: 560_000,
            up_out: 60_000,
            ..Sums::default()
        }
    }

    #[test]
    fn a_new_adapter_index_or_a_smaller_value_restarts_the_window() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut meter = PathMeter::new();
        let mut totals = Totals::default();
        assert!(meter.push(at(0), totals.readings()).is_none());
        totals.grow(cable_second());
        assert!(meter.push(at(1), totals.readings()).is_none());
        assert_eq!(meter.sums, cable_second());

        // The hotspot adapter came back with another index: the window begins again.
        totals.indexes[0] = 1;
        totals.grow(cable_second());
        assert!(meter.push(at(2), totals.readings()).is_none());
        assert_eq!(meter.sums, Sums::default());
        totals.grow(cable_second());
        assert!(meter.push(at(3), totals.readings()).is_none());
        totals.grow(cable_second());
        // 3 s after the window began again (at 2 s) is at 5 s: only now it may close, with two
        // seconds of growth fewer than a window that never broke.
        assert!(meter.push(at(4), totals.readings()).is_none());
        assert_eq!(meter.sums.hs_out, 2 * 500_000);
        totals.grow(cable_second());
        assert_eq!(meter.push(at(5), totals.readings()), Some(Bytes::Cable));

        // A smaller value is the counter of a re-created adapter, never a huge wrapped number.
        totals.grow(cable_second());
        assert!(meter.push(at(6), totals.readings()).is_none());
        assert_eq!(meter.sums, cable_second());
        totals.sums.up_in = 1_000;
        assert!(meter.push(at(7), totals.readings()).is_none());
        assert_eq!(meter.sums, Sums::default());

        // A missing hotspot or uplink reading restarts it too.
        let grows = |meter: &mut PathMeter, totals: &mut Totals, second: u64| {
            totals.grow(cable_second());
            assert!(meter.push(at(second), totals.readings()).is_none());
            assert_eq!(meter.sums, cable_second());
        };
        grows(&mut meter, &mut totals, 8);
        let mut gone = totals.readings();
        gone.uplink = None;
        assert!(meter.push(at(9), gone).is_none());
        assert_eq!(meter.sums, Sums::default());
        totals.grow(cable_second());
        assert!(meter.push(at(10), totals.readings()).is_none());
        assert_eq!(meter.sums, Sums::default(), "no base for the uplink yet");
        grows(&mut meter, &mut totals, 11);
        let mut no_hotspot = totals.readings();
        no_hotspot.hotspot = None;
        assert!(meter.push(at(12), no_hotspot).is_none());
        assert_eq!(meter.sums, Sums::default());
    }

    #[test]
    fn a_gone_tunnel_counts_as_no_tunnel_traffic_so_a_gap_can_be_judged() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut meter = PathMeter::new();
        let mut totals = Totals {
            tunnel_gone: true,
            ..Totals::default()
        };
        assert!(meter.push(at(0), totals.readings()).is_none());
        let mut judged = None;
        for second in 1..=3 {
            totals.grow(cable_second());
            judged = meter.push(at(second), totals.readings());
        }
        let three = "three seconds of cable traffic close the window";
        assert_eq!(judged, Some(Bytes::Cable), "{three}");

        // A tunnel that loses its adapter in the middle of a window does not break it.
        let mut meter = PathMeter::new();
        let mut totals = Totals::default();
        assert!(meter.push(at(0), totals.readings()).is_none());
        totals.grow(cable_second());
        assert!(meter.push(at(1), totals.readings()).is_none());
        totals.tunnel_gone = true;
        totals.grow(cable_second());
        assert!(meter.push(at(2), totals.readings()).is_none());
        assert_eq!(meter.sums.hs_out, 2 * 500_000, "the window went on");
        // A tunnel that appears from nowhere has no base: that is a new window.
        totals.tunnel_gone = false;
        assert!(meter.push(at(3), totals.readings()).is_none());
        assert_eq!(meter.sums, Sums::default());
    }

    #[test]
    fn a_window_that_gathers_too_little_closes_at_30_s() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut meter = PathMeter::new();
        let mut totals = Totals::default();
        assert!(meter.push(at(0), totals.readings()).is_none());
        for second in 1..30 {
            totals.grow(Sums {
                hs_out: 100,
                ..Sums::default()
            });
            assert!(meter.push(at(second), totals.readings()).is_none());
        }
        assert_eq!(meter.sums.hs_out, 2_900);
        totals.grow(Sums {
            hs_out: 100,
            ..Sums::default()
        });
        assert_eq!(meter.push(at(30), totals.readings()), Some(Bytes::Waiting));
        // A new window began there.
        totals.grow(Sums {
            hs_out: 100,
            ..Sums::default()
        });
        assert!(meter.push(at(31), totals.readings()).is_none());
        assert_eq!(meter.sums.hs_out, 100);
    }

    #[test]
    fn a_restart_forgets_the_window() {
        let t0 = Instant::now();
        let mut meter = PathMeter::new();
        let mut totals = Totals::default();
        assert!(meter.push(t0, totals.readings()).is_none());
        totals.grow(cable_second());
        assert!(meter
            .push(t0 + Duration::from_secs(1), totals.readings())
            .is_none());
        meter.restart();
        totals.grow(cable_second());
        assert!(meter
            .push(t0 + Duration::from_secs(2), totals.readings())
            .is_none());
        assert_eq!(
            meter.sums,
            Sums::default(),
            "the first reading after a restart is a base"
        );
    }
}
