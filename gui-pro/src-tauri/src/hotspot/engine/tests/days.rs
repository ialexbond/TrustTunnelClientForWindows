//! Random days: whatever comes in whatever order, the promises of the sharing hold (41-CONTEXT D-14, D-17,
//! D-36, D-37).
//!
//! One day is a row of random events: its user, the setting, the VPN, a Windows that now and then does nothing,
//! is late or does something else, and an app that can be killed in the middle of any call. What its user
//! wants, and what the devices can reach, is counted beside the app and compared with what is there. The same
//! number gives the same day: `TT_DAY` is the first one, `TT_DAYS` how many there are, and a failure prints
//! what happened on it.

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

use super::*;

/// What unwinds the engine when the app is killed.
struct Killed;

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    fn one_in(&mut self, sides: u64) -> bool {
        self.roll(sides) == 0
    }
}

/// What the world knows and the app does not.
struct Day {
    dice: Dice,
    /// Does its user want the hotspot on? `None`: an `off` that nobody can tell from one of Windows or of the
    /// app, so either answer of the app is right.
    wants: Option<bool>,
    /// It was started over the tunnel, so Windows drops it with the tunnel.
    on_the_tunnel: bool,
    /// A stop of the app is under way.
    stopping: bool,
    /// The last change of the app, and the last `off` of the user right after one.
    changed: Duration,
    early_off: Option<Duration>,
    off_at: Duration,
    /// When its user turned it on, and so many lines there were then.
    on_at: Option<Duration>,
    lines: usize,
    /// The devices of a sharing could go past the VPN: since when, and how many lines had told of such a way
    /// until then.
    open: Option<(Duration, usize)>,
    /// The lines read so far, and how many of them told of such a way.
    read: (usize, usize),
    /// Until then Windows does nothing that it is asked for.
    deaf: Duration,
    app_runs: bool,
    /// Nothing goes wrong and nobody touches anything any more.
    quiet: bool,
    said: Vec<String>,
    broken: Vec<String>,
}

impl Day {
    fn new(seed: u64) -> Self {
        Self {
            dice: Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            wants: Some(false),
            on_the_tunnel: false,
            stopping: false,
            changed: Duration::ZERO,
            early_off: None,
            off_at: Duration::ZERO,
            on_at: None,
            lines: 0,
            open: None,
            read: (0, 0),
            deaf: Duration::ZERO,
            app_runs: true,
            quiet: false,
            said: Vec::new(),
            broken: Vec::new(),
        }
    }

    fn note(&mut self, world: &World, what: &str) {
        self.said.push(format!("{:>10?} {what}", world.elapsed));
    }

    fn on_by_hand(&mut self, world: &mut World) {
        self.note(world, "on by hand");
        self.wants = Some(true);
        self.on_at = Some(world.elapsed);
        self.lines = world.lines.len();
        self.on_the_tunnel = false;
        self.stopping = false;
        world.due.clear();
        world.live.ts = TsWord::On;
        world.live.fwd = Fwd {
            tunnel: world.live.ids.tunnel.map(|_| false),
            uplink: Some(true),
            hotspot: world.follows.then_some(true),
        };
    }

    /// Its user, or Windows for a reason of its own, turns the hotspot off.
    fn off_by_hand(&mut self, world: &mut World) {
        if world.live.ts != TsWord::On {
            return;
        }
        let early = world.elapsed.saturating_sub(self.changed) < secs(25);
        let again = self
            .early_off
            .is_some_and(|at| world.elapsed.saturating_sub(at) < OFF_AGAIN + secs(30));
        // The app cannot tell this one from the end of the tunnel, and nobody could while it did not run.
        let tunnel = world.live.ids.tunnel.is_some() && world.core.facts().core;
        let lost = self.on_the_tunnel && !(tunnel && self.app_runs);
        // It was killed in the middle of its own start: that one may never have come.
        let amid = !self.app_runs
            && (world.stored.as_ref()).is_some_and(|record| record.stage() == Stage::Restoring);
        // Nobody saw that it was on.
        let unseen = (self.on_at).is_some_and(|at| world.elapsed.saturating_sub(at) < secs(2));
        let unclear = self.stopping || early && again || lost || amid || unseen;
        if early {
            self.early_off = Some(world.elapsed);
        }
        self.off_at = world.elapsed;
        self.wants = (!unclear).then_some(false);
        self.note(
            world,
            if unclear {
                "off, unclear"
            } else {
                "off by hand"
            },
        );
        world.live.ts = TsWord::Off;
        world.live.fwd = Fwd {
            tunnel: world.live.ids.tunnel.map(|_| false),
            uplink: Some(false),
            hotspot: None,
        };
        world.due.clear();
    }

    fn core_dies(&mut self, world: &mut World) {
        if !world.core.facts().core {
            return;
        }
        self.note(world, "the core dies");
        // Its user was first, but by less than a look of the app.
        let just_off = world.elapsed.saturating_sub(self.off_at) < secs(2);
        if self.on_the_tunnel && just_off && self.wants == Some(false) {
            self.wants = None;
        }
        world.core_ends();
        self.tunnel_goes(world);
    }

    /// Windows drops a hotspot that was started over the tunnel seconds later, also one that is only coming.
    fn tunnel_goes(&mut self, world: &mut World) {
        world.live.ids.tunnel = None;
        world.live.ids.tunnel_guid = None;
        world.live.fwd.tunnel = None;
        let coming = world.due.iter().filter(|due| due.1 == Some(TsWord::On));
        let last = coming.map(|due| due.0).max();
        if self.on_the_tunnel && (world.live.ts == TsWord::On || last.is_some()) {
            let wait = last.map_or(Duration::ZERO, |at| at.saturating_sub(world.elapsed));
            world.goes_off_in(wait + secs(2));
        }
    }

    fn windows_lets_go(&mut self, world: &mut World) {
        if world.live.ts == TsWord::On && world.live.fwd.hotspot == Some(false) {
            self.note(world, "Windows lets the devices go on");
            world.live.fwd.hotspot = Some(true);
        }
    }

    /// Every way past the VPN has its line, also one that is closed again within a second.
    fn watch_the_way(&mut self, fake: &Fake, e: &Engine<Fake>) {
        let world = fake.0.borrow();
        let facts = world.core.facts();
        let closed = facts.core && facts.word == GuardWord::Armed;
        let shares = matches!(
            e.phase,
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked
        );
        let promised = shares && e.protected && e.signal.is_some();
        let passes = world.live.ts == TsWord::On && cable_only(&world.live.fwd);
        let told = |line: &&String| line.contains(" ev=open on=1 ");
        self.read.1 += world.lines[self.read.0..].iter().filter(told).count();
        self.read.0 = world.lines.len();
        let (now, lines) = (world.elapsed, self.read.1);
        if promised && passes && !closed && e.open_since.is_none() {
            self.open.get_or_insert((now, lines));
        }
        if let Some((since, before)) = self.open {
            if lines > before {
                self.open = None;
            } else if now.saturating_sub(since) > secs(3) {
                self.open = None;
                self.note(&world, "past the VPN, and not told");
                self.broken.push("a way past the VPN without a line".into());
            }
        }
    }

    fn at_a_call(&mut self, world: &mut World, what: &str) {
        self.note(world, what);
        self.settles(world, what);
        if what.starts_with("start:") {
            if self.wants == Some(false) {
                self.broken.push(format!("{what} against its user"));
            }
            self.on_the_tunnel = what == "start:tunnel";
            self.stopping = false;
        }
        if what == "stop" {
            self.stopping = true;
        }
        self.changed = world.elapsed;
        if self.quiet {
            return;
        }
        if self.dice.one_in(50) {
            self.note(world, "  the app is killed");
            resume_unwind(Box::new(Killed));
        }
        let refused = || Step::nothing_happens(status(1));
        let step = if what.starts_with("point:") && self.dice.one_in(25) {
            self.off_by_hand(world);
            refused()
        } else if world.elapsed < self.deaf {
            match self.dice.roll(2) {
                0 => Step::nothing_happens(ok(20)),
                _ => refused(),
            }
        } else if self.dice.one_in(6) {
            match self.dice.roll(5) {
                0 => Step::nothing_happens(ok(20)),
                1 => refused(),
                2 => Step::later(ok(20), secs(2)),
                3 => Step::later(timed_out(3000), secs(1)),
                _ => Step::at_once(ok(20)).flags_follow(secs(2)),
            }
        } else {
            return;
        };
        self.note(world, "  goes wrong");
        match what {
            "stop" => world.stops.push_front(step),
            "start:tunnel" => world.starts.push_front(step),
            "start:prior" => world.priors.push_front(step),
            _ => world.points.push_front(step),
        }
    }

    /// Windows does one thing after another: what an earlier call still had to do is over before this one.
    /// Only a start can land behind a stop.
    fn settles(&mut self, world: &mut World, what: &str) {
        if world.live.ts == TsWord::Unk {
            world.live.ts = TsWord::On;
        }
        let starts = |due: &(Duration, Option<TsWord>, Option<Fwd>)| {
            due.1 == Some(TsWord::On) && due.2.is_some()
        };
        if what == "stop" {
            world.due.retain(starts);
        } else if let Some((_, _, Some(fwd))) = world.due.drain(..).find(starts) {
            world.live.ts = TsWord::On;
            world.live.fwd = fwd;
        }
    }

    fn at_a_pause(&mut self, world: &mut World) {
        if self.quiet || !self.dice.one_in(25) {
            return;
        }
        match self.dice.roll(6) {
            0 => self.off_by_hand(world),
            1 | 2 => self.windows_lets_go(world),
            3 => self.core_dies(world),
            4 if self.dice.one_in(3) => {
                self.note(world, "the app is killed");
                resume_unwind(Box::new(Killed));
            }
            _ if world.live.ts == TsWord::On && world.due.is_empty() => {
                self.note(world, "one reading fails");
                world.live.ts = TsWord::Unk;
                let at = world.elapsed + Duration::from_millis(300);
                world.due.push((at, Some(TsWord::On), None));
            }
            _ => {}
        }
    }
}

/// The app beside its world.
struct Life {
    fake: Fake,
    day: Rc<RefCell<Day>>,
    e: Engine<Fake>,
    shared: Arc<Shared>,
    /// The VPN has its Kill Switch on.
    block: bool,
}

impl Life {
    fn new(seed: u64) -> Self {
        let mut day = Day::new(seed);
        let fake = Fake::new();
        // Not every Windows has the call that gives a running sharing another source.
        if !day.dice.one_in(8) {
            fake.follows_in_place();
        }
        fake.0.borrow_mut().core_ends();
        fake.set_vpn(vpn(VpnStatus::Disconnected));
        let block = day.dice.one_in(2);
        let (e, shared) = engine(&fake);
        let life = Self {
            fake,
            day: Rc::new(RefCell::new(day)),
            e,
            shared,
            block,
        };
        life.set_the_hooks();
        life
    }

    /// A kill in the middle of a call takes them away.
    fn set_the_hooks(&self) {
        let (calls, pauses) = (Rc::clone(&self.day), Rc::clone(&self.day));
        let mut world = self.fake.0.borrow_mut();
        world.on_call = Some(Box::new(move |world, what| {
            calls.borrow_mut().at_a_call(world, what);
        }));
        world.on_pause = Some(Box::new(move |world| {
            pauses.borrow_mut().at_a_pause(world);
        }));
    }

    fn roll(&self, sides: u64) -> u64 {
        self.day.borrow_mut().dice.roll(sides)
    }

    fn note(&self, what: &str) {
        self.day.borrow_mut().note(&self.fake.0.borrow(), what);
    }

    fn there(&self, change: fn(&mut Day, &mut World)) {
        change(&mut self.day.borrow_mut(), &mut self.fake.0.borrow_mut());
    }

    /// Something that the app does. It can be killed in the middle of it, and starts again later.
    fn act(&mut self, what: impl FnOnce(&Fake, &mut Engine<Fake>, &Arc<Shared>)) {
        let run = AssertUnwindSafe(|| what(&self.fake, &mut self.e, &self.shared));
        let Err(end) = catch_unwind(run) else {
            return;
        };
        if !end.is::<Killed>() {
            resume_unwind(end);
        }
        self.set_the_hooks();
        self.starts_again();
    }

    /// The app is gone, and its core with it. The next one finds what is left: the record, and a hotspot as
    /// it is.
    fn starts_again(&mut self) {
        self.there(Day::core_dies);
        {
            let mut day = self.day.borrow_mut();
            // One that hangs on the tunnel goes off without the app, and so does one whose stop is late. If it
            // is off already, only the record can say that this was not its user.
            let hangs = day.on_the_tunnel || day.stopping;
            let off = self.fake.hotspot() == TsWord::Off;
            let its_users = self.fake.stored_stage() == Some(Stage::Applied);
            if hangs && (!off || its_users) && day.wants == Some(true) {
                day.wants = None;
            }
            day.app_runs = false;
            day.open = None;
        }
        // Windows is done with what the app of before asked for when the next one is up.
        self.fake.advance(secs(3 + self.roll(20)));
        self.fake.clone().live();
        if !self.day.borrow().quiet && self.roll(4) == 0 {
            self.there(Day::off_by_hand);
        }
        if let Some(record) = self.fake.stored() {
            self.fake.load_next(Loaded::Ours(record));
        }
        self.fake.set_vpn(vpn(VpnStatus::Disconnected));
        self.fake.0.borrow_mut().signal = false;
        let wanted = self.shared.is_wanted();
        (self.e, self.shared) = engine(&self.fake);
        self.shared.wanted.store(wanted, Ordering::SeqCst);
        self.day.borrow_mut().app_runs = true;
        self.note("the app starts");
        self.act(|_, e, _| e.sweep());
    }

    fn connects(&mut self) {
        if !self.fake.0.borrow().core.facts().core {
            self.fake.new_core(self.block);
            if self.block {
                self.fake.core_answers(Duration::from_millis(50), ARMED);
            }
        }
        self.fake.set_vpn(connected());
        self.act(|_, e, _| e.handle(Msg::Wake));
    }

    /// The app stops its core.
    fn goes_down(&mut self, facts: fn(VpnStatus) -> VpnFacts) {
        self.fake.set_vpn(facts(VpnStatus::Disconnecting));
        self.act(stop_the_core);
        self.there(Day::tunnel_goes);
        self.fake.set_vpn(facts(VpnStatus::Disconnected));
    }

    fn switches_the_server(&mut self) {
        self.goes_down(switching);
        self.passes(self.roll(8));
        self.fake.new_core(self.block);
        self.fake.set_vpn(switching(VpnStatus::Connecting));
        self.passes(self.roll(8));
        self.connects();
    }

    fn loses_the_vpn(&mut self) {
        self.there(Day::core_dies);
        self.fake.set_vpn(VpnFacts {
            held: self.block && self.roll(2) == 0,
            ..vpn(VpnStatus::Reconnecting)
        });
        self.act(|_, e, _| e.handle(Msg::Wake));
        self.passes(self.roll(60));
        self.connects();
    }

    /// Time passes, and the devices load all the while, over whatever Windows forwards them to.
    fn passes(&mut self, seconds: u64) {
        let end = self.fake.now() + secs(seconds);
        loop {
            let left = end.saturating_duration_since(self.fake.now());
            let wait = self.e.next_wait().unwrap_or(left).min(left);
            self.fake.advance(wait);
            the_devices_load(&self.fake, wait);
            if !self.day.borrow().quiet && self.roll(40) == 0 {
                self.there(Day::windows_lets_go);
            }
            self.day.borrow_mut().watch_the_way(&self.fake, &self.e);
            if left.is_zero() {
                return;
            }
            if self.e.next_wait().is_some() {
                self.act(|_, e, _| e.on_timer());
            }
            self.day.borrow_mut().watch_the_way(&self.fake, &self.e);
        }
    }

    fn something_happens(&mut self) {
        let what = self.roll(14);
        self.note(&format!("-- {what}"));
        match what {
            0..=3 if self.fake.hotspot() == TsWord::Off => {
                self.there(Day::on_by_hand);
                self.act(|_, e, _| e.handle(Msg::Look));
            }
            4 => {
                self.there(Day::off_by_hand);
                self.act(|_, e, _| e.handle(Msg::Look));
            }
            5 | 6 => {
                let on = !self.shared.is_wanted();
                self.act(|_, e, _| switch(e, on));
            }
            7 | 8 => self.switches_the_server(),
            9 => {
                self.goes_down(user_disconnect);
                self.act(|_, e, _| e.handle(Msg::Wake));
            }
            10 => self.loses_the_vpn(),
            11 => {
                self.act(|_, e, _| closes(e));
                self.starts_again();
            }
            12 => {
                let until = self.fake.0.borrow().elapsed + secs(self.roll(180));
                self.day.borrow_mut().deaf = until;
            }
            _ => self.connects(),
        }
        self.passes(self.roll(40));
        // The app sees at once that its core died.
        let world = self.fake.0.borrow();
        let died = world.vpn.status == VpnStatus::Connected && !world.core.facts().core;
        drop(world);
        if died {
            self.connects();
        }
    }

    /// Nothing goes wrong any more, and the day ends in one of four ways.
    fn ends(mut self) -> Result<(), String> {
        self.day.borrow_mut().quiet = true;
        self.passes(5);
        let end = self.roll(4);
        self.note(&format!("-- end {end}"));
        self.connects();
        match end {
            0 => self.act(|_, e, _| switch(e, true)),
            1 => self.act(|_, e, _| switch(e, false)),
            2 => {
                self.goes_down(user_disconnect);
                self.act(|_, e, _| e.handle(Msg::Wake));
            }
            _ => {
                self.act(|_, e, _| closes(e));
                self.starts_again();
            }
        }
        self.passes(3000);
        let before = self.fake.calls().len();
        self.passes(3000);
        let later = self.fake.calls().len() - before;
        // What Windows still had to do, also where nobody asks any more.
        self.fake.advance(secs(10));
        self.fake.clone().live();
        let mut broken = std::mem::take(&mut self.day.borrow_mut().broken);
        if later > 2 {
            broken.push("calls without an end".into());
        }
        broken.extend(self.what_is_wrong(end == 0).iter().map(ToString::to_string));
        if broken.is_empty() {
            return Ok(());
        }
        let day = self.day.borrow();
        Err(format!(
            "block={}, end={end}: {broken:?}\n{:?} {:?} {:?} {:?} wants={:?}\n{}\n{}",
            self.block,
            self.fake.hotspot(),
            self.fake.fwd(),
            view(&self.shared),
            self.fake.stored_stage(),
            day.wants,
            day.said.join("\n"),
            self.fake.lines().join("\n")
        ))
    }

    /// The promises, one by one. `offered`: the setting is on, and the VPN is connected.
    fn what_is_wrong(&self, offered: bool) -> Vec<&'static str> {
        let mut wrong = Vec::new();
        let mut check = |holds: bool, what| {
            if !holds {
                wrong.push(what);
            }
        };
        let day = self.day.borrow();
        let (phase, reason) = view(&self.shared);
        let (on, fwd) = (self.fake.hotspot() == TsWord::On, self.fake.fwd());
        // The word can be from before the last start of the app.
        let lines = self.fake.lines();
        let mut since = lines[day.lines..].iter();
        let told = since.any(|line| line.ends_with(" ev=end why=stays_off"));
        match day.wants {
            Some(false) => check(!on, "on against its user"),
            Some(true) => check(on || told, "off without a word"),
            None => {}
        }
        if on {
            check(fwd.hotspot != Some(false), "the devices are held");
        }
        if !(offered && on) {
            check(self.fake.stored_stage().is_none(), "a record is left");
            check(phase == Phase::Off, "it is not over");
            check(!self.fake.signal(), "a guard is asked for");
        } else if phase == Phase::On {
            check(tunnel_only(&fwd), "says that it shares, and does not");
        } else {
            let why = phase == Phase::Waiting && reason.is_some();
            check(why, "neither shared nor told");
            check(
                !self.block || self.fake.signal(),
                "past the Kill Switch: no guard is asked for",
            );
        }
        if on && !offered {
            check(fwd.uplink == Some(true), "no ordinary internet");
            check(fwd.tunnel != Some(true), "still through the tunnel");
        }
        wrong
    }
}

fn the_devices_load(fake: &Fake, time: Duration) {
    let mut world = fake.0.borrow_mut();
    let (fwd, facts) = (world.live.fwd, world.core.facts());
    world.tunnel_gone = world.live.ids.tunnel.is_none();
    let asks = Sums {
        hs_in: cable_second().hs_in,
        ..Sums::default()
    };
    let closed = facts.core && facts.word == GuardWord::Armed;
    let second = if world.live.ts != TsWord::On {
        Sums::default()
    } else if fwd.hotspot == Some(false) {
        asks
    } else if tunnel_only(&fwd) && facts.core {
        tunnel_second()
    } else if cable_only(&fwd) && !closed {
        cable_second()
    } else {
        asks
    };
    for _ in 0..time.as_millis() / 250 {
        world.totals.add(Sums {
            hs_in: second.hs_in / 4,
            hs_out: second.hs_out / 4,
            tun_in: second.tun_in / 4,
            tun_out: second.tun_out / 4,
            up_in: second.up_in / 4,
            up_out: second.up_out / 4,
        });
    }
}

fn one_day(seed: u64) -> Result<(), String> {
    let mut life = Life::new(seed);
    life.connects();
    for _ in 0..12 {
        life.something_happens();
    }
    life.ends()
}

#[test]
fn whatever_a_day_brings_the_promises_hold() {
    let number = |name: &str, usual: u64| {
        std::env::var(name).map_or(usual, |text| text.parse().expect("a number"))
    };
    let (first, days) = (number("TT_DAY", 1), number("TT_DAYS", 400));
    let mut bad = Vec::new();
    for seed in first..first + days {
        let day = catch_unwind(|| one_day(seed)).unwrap_or_else(|_| Err("a panic".into()));
        bad.extend(day.err().map(|what| format!("day {seed}, {what}")));
    }
    let shown = bad.first().cloned().unwrap_or_default();
    assert!(bad.is_empty(), "{} of {days} days: {shown}", bad.len());
}
