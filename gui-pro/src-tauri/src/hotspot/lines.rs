//! The `[hotspot-share]` lines (D-22). Every argument is an integer, a flag or a word from a closed
//! list: no name, address, id or error text can reach a line, because none of them is an argument.
//! The archive masks only some shapes, so the lines are written to pass it unchanged.

use super::codes::{vpn_word, TsWord};
use super::engine::{End, Fwd, OpOutcome, Pointed, Source, VpnFacts};
use super::guard::{GuardFacts, GuardWord};
use super::record::Restore;
use crate::commands::vpn::VpnStatus;

/// The tag every line starts with.
pub(crate) const TAG: &str = "[hotspot-share]";

/// The Windows operations that have a line of their own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Call {
    Stop,
    StartTunnel,
    StartPrior,
}

impl Call {
    fn op(self) -> &'static str {
        match self {
            Call::Stop => "stop",
            Call::StartTunnel | Call::StartPrior => "start",
        }
    }

    fn via(self) -> &'static str {
        match self {
            Call::Stop => "none",
            Call::StartTunnel => "tunnel",
            Call::StartPrior => "prior",
        }
    }
}

fn head(n: u32, ev: &str) -> String {
    format!("{TAG} v=1 n={n} ev={ev}")
}

fn flag(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "na",
    }
}

fn count(value: Option<u32>) -> String {
    value.map_or_else(|| "na".to_string(), |n| n.to_string())
}

fn ts_word(ts: TsWord) -> &'static str {
    match ts {
        TsWord::On => "on",
        TsWord::Off => "off",
        TsWord::Trans => "trans",
        TsWord::Unk => "unk",
        TsWord::Na => "na",
        TsWord::Err => "err",
    }
}

fn plan_word(plan: Restore) -> &'static str {
    match plan {
        Restore::Nothing => "nothing",
        Restore::Stop => "stop",
        Restore::StopThenPrior => "stop_prior",
        Restore::StartPrior => "start_prior",
        Restore::Leave => "leave",
        Restore::Retry => "retry",
    }
}

fn result(ok: bool) -> &'static str {
    if ok {
        "ok"
    } else {
        "fail"
    }
}

/// A move begins: what Windows looked like before the first change.
pub(crate) fn start(n: u32, ts: TsWord, devices: Option<u32>, fwd: Fwd) -> String {
    format!(
        "{} ts={} cc={} f_tun={} f_up={} f_hs={}",
        head(n, "start"),
        ts_word(ts),
        count(devices),
        flag(fwd.tunnel),
        flag(fwd.uplink),
        flag(fwd.hotspot),
    )
}

fn code_word(out: &OpOutcome) -> String {
    out.code
        .map_or_else(|| "na".to_string(), |code| code.token())
}

/// One Windows operation and what came back: the word, the status number, the code token.
pub(crate) fn call(n: u32, call: Call, out: &OpOutcome) -> String {
    let status = out
        .status
        .map_or_else(|| "na".to_string(), |s| s.to_string());
    format!(
        "{} op={} via={} res={} st={status} e={} ms={}",
        head(n, "call"),
        call.op(),
        call.via(),
        out.word(),
        code_word(out),
        out.ms,
    )
}

fn end_word(end: End) -> &'static str {
    match end {
        End::Tunnel => "tunnel",
        End::Uplink => "uplink",
        End::Hotspot => "hotspot",
        End::Other => "other",
        End::None => "none",
    }
}

/// The sharing behind a hotspot that stays on was to get another source (D-37). `src` and `dev` are its
/// source and the side of its devices, before the call (`_b`) and after it (`_a`). `refused` without a
/// code: no sharing with this hotspot was found, so Windows was not asked.
pub(crate) fn point(n: u32, to: Source, done: &Pointed) -> String {
    format!(
        "{} to={} res={} e={} src_b={} dev_b={} src_a={} dev_a={} ms={}",
        head(n, "point"),
        match to {
            Source::Tunnel => "tunnel",
            Source::Ordinary(_) => "ordinary",
        },
        done.outcome.word(),
        code_word(&done.outcome),
        end_word(done.before.0),
        end_word(done.before.1),
        end_word(done.after.0),
        end_word(done.after.1),
        done.outcome.ms,
    )
}

/// The packets of the devices are held at the hotspot (`on=0`), or go on.
pub(crate) fn pass(n: u32, on: bool, out: &OpOutcome) -> String {
    format!(
        "{} on={} res={} e={} ms={}",
        head(n, "pass"),
        u8::from(on),
        out.word(),
        code_word(out),
        out.ms,
    )
}

/// The sharing is on: how long the move took, and the devices before and after.
pub(crate) fn on(n: u32, ms: u32, before: Option<u32>, after: Option<u32>) -> String {
    format!(
        "{} ms={ms} cc_b={} cc_a={}",
        head(n, "on"),
        count(before),
        count(after)
    )
}

/// What the core said about the share guard: `armed`, `late`, `failed` or `cleared`.
pub(crate) fn guard(n: u32, word: &str, ms: u32) -> String {
    format!("{} word={word} ms={ms}", head(n, "guard"))
}

/// With Kill Switch on the hotspot shares the cable and no armed guard stands before it: from here on
/// its devices may go past the VPN.
pub(crate) fn open(n: u32, vpn: &VpnFacts, guard: &GuardFacts, fwd: Fwd) -> String {
    let word = match guard.word {
        _ if !guard.core => "nocore",
        GuardWord::None => "none",
        GuardWord::Armed => "armed",
        GuardWord::Released => "released",
        GuardWord::Failed => "failed",
    };
    format!(
        "{} on=1 vpn={} held={} guard={word} {}",
        head(n, "open"),
        vpn_word(vpn.status),
        u8::from(vpn.held),
        flags_fields(fwd)
    )
}

/// That is over: how long it lasted at most, from the last look before it on.
pub(crate) fn open_over(n: u32, ms: u32) -> String {
    format!("{} on=0 ms={ms}", head(n, "open"))
}

/// The attempt or the sharing ended; `why` is a word from the closed list of reasons.
pub(crate) fn end(n: u32, why: &str) -> String {
    format!("{} why={why}", head(n, "end"))
}

/// Windows ended the hotspot: the VPN as it was at that moment, so a run can tell a user's act from a
/// consequence of the tunnel going.
pub(crate) fn windows_end(n: u32, vpn: &VpnFacts) -> String {
    format!(
        "{} vpn={} held={} disc={}",
        end(n, "windows"),
        vpn_word(vpn.status),
        u8::from(vpn.held),
        u8::from(vpn.disconnecting)
    )
}

/// The restore after an end: what the table said, whether it was verified, how long it took.
pub(crate) fn restore(n: u32, plan: Restore, ok: bool, ms: u32) -> String {
    format!(
        "{} plan={} res={} ms={ms}",
        head(n, "restore"),
        plan_word(plan),
        result(ok)
    )
}

/// How a returning VPN found the sharing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum How {
    /// The hotspot still shares the tunnel: nothing was touched.
    Kept,
    /// It did not, and one restart put it right.
    Restart,
    /// It did not, and the restart did not work or was not allowed.
    Failed,
}

/// The hotspot was turned on or off in Windows while the app shares nothing, and the setting. `None`:
/// something points to a hotspot, and Windows gave no clear answer about it.
pub(crate) fn windows(n: u32, on: Option<bool>, wanted: bool) -> String {
    format!(
        "{} on={} share={}",
        head(n, "windows"),
        on.map_or("unk", |on| flag(Some(on))),
        u8::from(wanted)
    )
}

/// The user switched the setting.
pub(crate) fn setting(n: u32, on: bool) -> String {
    format!("{} on={}", head(n, "setting"), u8::from(on))
}

/// The hotspot stays without the VPN that it was to have, which its user is told. `held`: a Kill Switch
/// holds its devices back, so they have no internet.
pub(crate) fn standing(n: u32, why: &str, held: bool) -> String {
    format!("{} why={why} held={}", head(n, "standing"), u8::from(held))
}

/// The VPN went away or the hold went up; the hotspot stays as it is.
pub(crate) fn gap(n: u32, vpn: VpnStatus, held: bool) -> String {
    format!(
        "{} vpn={} held={}",
        head(n, "gap"),
        vpn_word(vpn),
        u8::from(held)
    )
}

/// How a hotspot waits for the next tunnel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rest {
    /// It is off.
    Off,
    /// It did not go off in time.
    Late,
    /// It stays on, and its devices are held.
    Paused,
}

/// The sharing waits for the next tunnel, with the hotspot off (`ok`) or on with its devices held
/// (`pause`). `why`: `ordered` (the core is about to be stopped), `lost` (its core was gone already) or
/// `windows` (Windows was faster).
pub(crate) fn park(n: u32, why: &str, vpn: &VpnFacts, rest: Rest, ms: u32) -> String {
    format!(
        "{} why={why} vpn={} held={} res={} ms={ms}",
        head(n, "park"),
        vpn_word(vpn.status),
        u8::from(vpn.held),
        match rest {
            Rest::Off => "ok",
            Rest::Late => "late",
            Rest::Paused => "pause",
        }
    )
}

/// The hotspot shares the new tunnel: how long its devices waited, and the tries that took.
pub(crate) fn resume(n: u32, ms: u32, tries: u32) -> String {
    format!("{} ms={ms} tries={tries}", head(n, "resume"))
}

/// The three forwarding flags: `1`, `0` or `na`.
fn flags_fields(fwd: Fwd) -> String {
    format!(
        "f_tun={} f_up={} f_hs={}",
        flag(fwd.tunnel),
        flag(fwd.uplink),
        flag(fwd.hotspot)
    )
}

/// The VPN is back: how the hotspot was found.
pub(crate) fn reattach(n: u32, how: How) -> String {
    let how = match how {
        How::Kept => "kept",
        How::Restart => "restart",
        How::Failed => "failed",
    };
    format!("{} how={how}", head(n, "reattach"))
}

/// The sweep of a record left by an earlier run. `plan` is a word of the restore table, or
/// `dropped` for a file that was not ours.
pub(crate) fn sweep(n: u32, plan: Option<Restore>, ok: bool) -> String {
    format!(
        "{} plan={} res={}",
        head(n, "sweep"),
        plan.map_or("dropped", plan_word),
        result(ok)
    )
}

/// The record could not be read: nothing was touched, and it stays.
pub(crate) fn sweep_unread(n: u32) -> String {
    format!("{} plan=unread res=err", head(n, "sweep"))
}

/// The writer of the record outlived the wait for it (D-31): nothing was touched.
pub(crate) fn sweep_left(n: u32) -> String {
    format!("{} plan=owner res=err", head(n, "sweep"))
}

#[cfg(test)]
mod tests {
    use super::super::codes::ErrCode;
    use super::*;

    #[test]
    fn every_line_is_words_and_numbers_and_survives_the_archive() {
        let fwd = Fwd {
            tunnel: Some(true),
            uplink: Some(false),
            hotspot: None,
        };
        let worst = OpOutcome {
            timed_out: true,
            status: Some(i32::MIN),
            code: Some(ErrCode::from_hresult(i32::MIN)),
            ms: u32::MAX,
        };
        let mut lines = vec![
            start(u32::MAX, TsWord::Trans, Some(u32::MAX), fwd),
            on(u32::MAX, u32::MAX, Some(u32::MAX), None),
            end(u32::MAX, "vpn_ended"),
            windows_end(
                u32::MAX,
                &VpnFacts {
                    status: VpnStatus::Recovering,
                    held: true,
                    switching: true,
                    user_disconnect: true,
                    disconnecting: true,
                },
            ),
            sweep(u32::MAX, None, false),
            sweep_left(u32::MAX),
            sweep_unread(u32::MAX),
            gap(u32::MAX, VpnStatus::Reconnecting, true),
            reattach(u32::MAX, How::Kept),
            reattach(u32::MAX, How::Restart),
            reattach(u32::MAX, How::Failed),
            windows(u32::MAX, Some(true), true),
            windows(u32::MAX, Some(false), false),
            windows(u32::MAX, None, true),
            setting(u32::MAX, true),
            standing(u32::MAX, "subnet_overlap", true),
            guard(u32::MAX, "armed", u32::MAX),
            guard(u32::MAX, "late", u32::MAX),
            guard(u32::MAX, "failed", u32::MAX),
            guard(u32::MAX, "cleared", u32::MAX),
            resume(u32::MAX, u32::MAX, u32::MAX),
        ];
        for (why, rest) in [
            ("ordered", Rest::Off),
            ("lost", Rest::Late),
            ("windows", Rest::Off),
            ("ordered", Rest::Paused),
        ] {
            let vpn = VpnFacts {
                status: VpnStatus::Disconnecting,
                held: true,
                switching: true,
                user_disconnect: true,
                disconnecting: true,
            };
            lines.push(park(u32::MAX, why, &vpn, rest, u32::MAX));
        }
        let quiet = OpOutcome {
            timed_out: false,
            status: None,
            code: None,
            ms: 0,
        };
        for to in [Source::Tunnel, Source::Ordinary(u128::MAX)] {
            for (outcome, before, after) in [
                (
                    worst,
                    (End::Uplink, End::Hotspot),
                    (End::Tunnel, End::Other),
                ),
                (quiet, (End::None, End::None), (End::None, End::None)),
            ] {
                let done = Pointed {
                    outcome,
                    before,
                    after,
                };
                lines.push(point(u32::MAX, to, &done));
            }
        }
        for on in [true, false] {
            lines.push(pass(u32::MAX, on, &worst));
            lines.push(pass(u32::MAX, on, &quiet));
        }
        for (core, word) in [
            (false, GuardWord::None),
            (true, GuardWord::None),
            (true, GuardWord::Armed),
            (true, GuardWord::Released),
            (true, GuardWord::Failed),
        ] {
            let guard = GuardFacts {
                core,
                pid: u32::MAX,
                block: true,
                word,
            };
            let vpn = VpnFacts {
                status: VpnStatus::Reconnecting,
                held: true,
                switching: false,
                user_disconnect: false,
                disconnecting: false,
            };
            lines.push(open(u32::MAX, &vpn, &guard, fwd));
        }
        lines.push(open_over(u32::MAX, u32::MAX));
        for call_kind in [Call::Stop, Call::StartTunnel, Call::StartPrior] {
            lines.push(call(u32::MAX, call_kind, &worst));
        }
        for plan in [
            Restore::Nothing,
            Restore::Stop,
            Restore::StopThenPrior,
            Restore::StartPrior,
            Restore::Leave,
            Restore::Retry,
        ] {
            lines.push(restore(u32::MAX, plan, true, u32::MAX));
            lines.push(sweep(u32::MAX, Some(plan), true));
        }
        for line in &lines {
            assert!(
                line.starts_with("[hotspot-share] v=1 n=4294967295 ev="),
                "{line}"
            );
            assert!(line.is_ascii(), "{line}");
            for bad in ['.', ':', '{', '}', '"', '\\', '/'] {
                assert!(!line.contains(bad), "{bad} in {line}");
            }
        }
        let red = crate::incident_report::ArchiveRedaction::plain(vec![]);
        let archived = crate::incident_report::redact_archive_texts(&lines, &red);
        assert_eq!(
            archived, lines,
            "the archive must leave every line unchanged"
        );
    }

    #[test]
    fn a_line_names_no_id_a_person_or_a_path() {
        let out = OpOutcome {
            timed_out: false,
            status: Some(0),
            code: None,
            ms: 5,
        };
        assert_eq!(
            call(1, Call::StartTunnel, &out),
            "[hotspot-share] v=1 n=1 ev=call op=start via=tunnel res=ok st=0 e=na ms=5"
        );
        let done = Pointed {
            outcome: out,
            before: (End::Tunnel, End::Hotspot),
            after: (End::Uplink, End::Hotspot),
        };
        assert_eq!(
            point(3, Source::Ordinary(0xABCD), &done),
            "[hotspot-share] v=1 n=3 ev=point to=ordinary res=ok e=na src_b=tunnel dev_b=hotspot src_a=uplink dev_a=hotspot ms=5"
        );
        assert_eq!(
            pass(4, false, &out),
            "[hotspot-share] v=1 n=4 ev=pass on=0 res=ok e=na ms=5"
        );
        assert_eq!(
            start(
                2,
                TsWord::Off,
                None,
                Fwd {
                    tunnel: None,
                    uplink: Some(false),
                    hotspot: None
                }
            ),
            "[hotspot-share] v=1 n=2 ev=start ts=off cc=na f_tun=na f_up=0 f_hs=na"
        );
    }
}
