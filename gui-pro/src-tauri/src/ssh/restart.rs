//! A restart of the endpoint that the panel asks for, and the connection it asks over.
//!
//! The panel can reach a server through that server's own VPN: a profile that goes over a relay
//! names only the relay, so the address of the server itself is routed into the tunnel and the SSH
//! connection runs through the endpoint. A restart at once cuts it before the answer of the command
//! is out, and a change that worked is reported as a failure. So the server restarts the endpoint a
//! moment after its answer, and whoever needs the server right after that waits for the way back.

use super::{exec_command_quiet, open_session_with_retry, vpn_change, SshHandler, SshParams};
use russh::client;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// From the answer until the cut is over: the second the server waits, and some room for a busy one.
const CUT_AFTER: Duration = Duration::from_millis(1500);
/// How long the way back may take: the endpoint starts, then the VPN finds it again.
const WAY_BACK: Duration = Duration::from_secs(25);
const NEXT_TRY: Duration = Duration::from_secs(1);
/// A connection that is alive answers within a round trip, or two when a packet is lost.
const SIGN_OF_LIFE: Duration = Duration::from_secs(5);

/// When a server last took a restart.
static TAKEN: Mutex<Option<Instant>> = Mutex::new(None);

/// Restarts the endpoint at once and does not wait for it: a slow stop must not hold the SSH
/// channel. systemd gives up on a unit that starts more than five times within ten seconds and
/// leaves it switched off, so a few changes in a row would cut everybody off. Its count begins anew
/// each time. For a script that works on the server alone; the panel takes `restart_soon`.
pub(crate) fn restart_now(sudo: &str) -> String {
    format!(
        "{{ {sudo}systemctl reset-failed trusttunnel 2>/dev/null; {sudo}systemctl --no-block restart trusttunnel; }}"
    )
}

/// Restarts the endpoint one second after this command has answered. Exit code 0 says that the
/// server will do it: the unit can be loaded, and systemd took the job. The job is a unit of its
/// own, because what belongs to the SSH session may end with it. A systemd that cannot do that
/// restarts the endpoint at once.
pub(crate) fn restart_soon(sudo: &str) -> String {
    let now = restart_now(sudo);
    format!(
        "{{ [ \"$({sudo}systemctl show -p LoadState --value trusttunnel 2>/dev/null)\" = loaded ] && \
{{ {sudo}systemd-run --quiet --collect /bin/sh -c \
'sleep 1; systemctl reset-failed trusttunnel; systemctl restart trusttunnel' >/dev/null 2>&1 || {now}; }}; }}"
    )
}

/// Has the server restart its endpoint, and says whether it will.
pub(crate) async fn restart_endpoint(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<bool, String> {
    let taken = matches!(
        exec_command_quiet(handle, &restart_soon(sudo)).await?,
        (_, 0)
    );
    if taken {
        note_restart();
    }
    Ok(taken)
}

/// A script with `restart_soon` in it has answered.
pub(crate) fn note_restart() {
    *TAKEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// The panel leaves the server. What it signs in to next has not been restarted.
pub(crate) fn forget_restart() {
    *TAKEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// What a restart that is not long ago means for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WayBack {
    /// A connection that was alive before this moment may be gone.
    pub(crate) cut: Instant,
    /// A server that is still out of reach then has another trouble.
    pub(crate) until: Instant,
}

fn way_back(taken: Option<Instant>, now: Instant) -> Option<WayBack> {
    let cut = taken? + CUT_AFTER;
    let until = cut + WAY_BACK;
    (now < until).then_some(WayBack { cut, until })
}

/// After a restart that is not long ago: waits until the endpoint has gone down. Anything sent
/// before that moment could be lost on the way.
pub(crate) async fn after_the_cut() -> Option<WayBack> {
    let taken = *TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let way_back = way_back(taken, Instant::now())?;
    tokio::time::sleep_until(way_back.cut).await;
    Some(way_back)
}

/// The moment of the last cut, however long ago. SSH itself needs two minutes to find out that a
/// connection fell silent, so one that was not heard since then is asked before it is used.
pub(crate) fn last_cut() -> Option<Instant> {
    let taken = *TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    Some(taken? + CUT_AFTER)
}

/// How long after the cut a loss of the VPN is put down to it.
const CUT_IS_FRESH: Duration = Duration::from_secs(5);

/// Is the endpoint going down right now because the panel asked for it? Not asked is whether the VPN
/// runs through that server: a profile that goes over a relay names only the relay.
pub(crate) fn is_cutting() -> bool {
    explains_a_loss(last_cut(), Instant::now())
}

fn explains_a_loss(cut: Option<Instant>, now: Instant) -> bool {
    cut.is_some_and(|cut| now < cut + CUT_IS_FRESH)
}

/// The endpoint opens the connections of its users from the server it runs on, so over the server's
/// own VPN the SSH client has an address of the server. Behind a NAT that can be the address the
/// app dials, which the server itself does not know. Another tunnel on that server looks the same,
/// so only a running endpoint counts, and a port forwarded inside the server comes from loopback.
fn comes_out_of_the_server(dialled: &str) -> String {
    let dialled = dialled
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .map(|address| address.to_string())
        .unwrap_or_default();
    format!(
        r#"set -- $SSH_CONNECTION
case "$1" in
  ''|127.*|::1) ;;
  *) systemctl is-active --quiet trusttunnel && {{ [ "$1" = "$3" ] || [ "$1" = "{dialled}" ] || ip -o addr show 2>/dev/null | grep -qF " $1/"; }} && echo OVER_ITS_OWN_VPN ;;
esac"#
    )
}

/// For work that stops the endpoint: over the server's own VPN it would cut the connection it runs
/// over and leave the server halfway. To be asked before anything is changed.
pub(crate) async fn refuse_over_its_own_vpn(
    handle: &client::Handle<SshHandler>,
    dialled: &str,
) -> Result<(), String> {
    let (out, _) = exec_command_quiet(handle, &comes_out_of_the_server(dialled)).await?;
    if out.lines().any(|line| line.trim() == "OVER_ITS_OWN_VPN") {
        return Err("SSH_OVER_ITS_OWN_VPN".into());
    }
    Ok(())
}

/// A tunnel that is gone sends no goodbye, so a connection that was cut can look open.
pub(crate) async fn still_answers(handle: &client::Handle<SshHandler>) -> bool {
    if handle.is_closed() {
        return false;
    }
    match tokio::time::timeout(SIGN_OF_LIFE, open_session_with_retry(handle)).await {
        Ok(Ok(channel)) => {
            channel.close().await.ok();
            true
        }
        // No session was free, and that is an answer too.
        Ok(Err(russh::Error::ChannelOpenFailure(_))) => true,
        _ => false,
    }
}

/// The server was not reached at all. A refused login or a server key in doubt is an answer, and
/// asking again would not change it.
fn out_of_reach(error: &str) -> bool {
    [
        "SSH_TIMEOUT|",
        "SSH_CONNECTION_REFUSED|",
        "SSH_NETWORK_UNREACHABLE|",
        "SSH_DNS_FAILED|",
        "SSH_TLS_HANDSHAKE_FAILED|",
        "SSH_CONNECT_FAILED|",
    ]
    .iter()
    .any(|code| error.starts_with(code))
}

/// Connects. After a restart it tries again until the server is back, and while the VPN of this
/// computer changes until there is a way again.
pub(crate) async fn reach<T, F>(connect: impl FnMut() -> F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let until = after_the_cut().await.map(|way_back| way_back.until);
    reach_until(until, vpn_change::met, connect).await
}

async fn reach_until<T, F>(
    until: Option<Instant>,
    vpn_changed: impl Fn(Instant) -> bool,
    mut connect: impl FnMut() -> F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    loop {
        let started = Instant::now();
        match connect().await {
            Err(e)
                if out_of_reach(&e)
                    && (until.is_some_and(|until| Instant::now() + NEXT_TRY < until)
                        || vpn_changed(started)) =>
            {
                tokio::time::sleep(NEXT_TRY).await;
            }
            answer => return answer,
        }
    }
}

/// For work that goes on after a restart: a new connection when the restart has cut the old one.
pub(crate) async fn connection_after_restart(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
) -> Result<Option<client::Handle<SshHandler>>, String> {
    if after_the_cut().await.is_none() || still_answers(handle).await {
        return Ok(None);
    }
    params.connect_with_app(app.clone()).await.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::script_harness::ScriptHarness;
    use std::cell::Cell;

    #[test]
    fn the_answer_comes_before_the_restart() {
        for sudo in ["", "sudo "] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            h.set_unit("trusttunnel", true, true);
            let run = h.run(&restart_soon(sudo));
            assert_eq!(run.status, 0, "{run:?}");
            assert!(
                run.called("systemd-run --quiet --collect sh -c sleep 1; systemctl reset-failed trusttunnel; systemctl restart trusttunnel"),
                "{run:?}"
            );
            assert!(!run.called("systemctl --no-block restart"), "{run:?}");
            assert!(!run.called("systemctl restart"), "{run:?}");
        }
    }

    #[test]
    fn only_a_loss_right_after_a_restart_is_put_down_to_it() {
        let taken = Instant::now();
        let cut = taken + CUT_AFTER;
        assert!(explains_a_loss(Some(cut), taken));
        assert!(explains_a_loss(Some(cut), cut + Duration::from_secs(4)));
        assert!(!explains_a_loss(Some(cut), cut + CUT_IS_FRESH));
        assert!(!explains_a_loss(None, taken));
    }

    #[test]
    fn a_connection_over_the_servers_own_vpn_is_told_by_its_address() {
        for (dialled, connection, own) in [
            ("203.0.113.7", "203.0.113.7 40000 203.0.113.7 22", true),
            ("vpn.example.com", "2001:db8::7 40000 2001:db8::7 22", true),
            ("203.0.113.7", "198.51.100.9 40000 203.0.113.7 22", false),
            // Behind a NAT the server has another address than the one that is dialled.
            ("203.0.113.7", "203.0.113.7 40000 10.0.0.6 22", true),
            ("[2001:db8::7]", "2001:db8::7 40000 fd00::6 22", true),
            ("vpn.example.com", "10.0.0.5 40000 10.0.0.6 22", true),
            ("vpn.example.com", "0.0.0.5 40000 10.0.0.6 22", false),
            ("vpn.example.com", "", false),
            // A port that something on the server forwards to its own SSH.
            ("203.0.113.7", "127.0.0.1 40000 127.0.0.1 22", false),
            ("203.0.113.7", "::1 40000 ::1 22", false),
            (
                "\" ] || true; #",
                "198.51.100.9 40000 203.0.113.7 22",
                false,
            ),
        ] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            let script = format!(
                "SSH_CONNECTION='{connection}'\nip() {{ echo '2: eth0    inet 10.0.0.5/24 brd 10.0.0.255 scope global eth0'; }}\n{}",
                comes_out_of_the_server(dialled)
            );
            h.set_unit("trusttunnel", true, true);
            let run = h.run(&script);
            assert_eq!(
                run.printed("OVER_ITS_OWN_VPN"),
                own,
                "{dialled}, {connection}: {run:?}"
            );
            // The tunnel is another program's then, and stopping the endpoint does not cut it.
            h.set_unit("trusttunnel", false, true);
            assert!(!h.run(&script).printed("OVER_ITS_OWN_VPN"), "{connection}");
        }
    }

    #[test]
    fn a_systemd_without_such_jobs_restarts_the_endpoint_at_once() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_unit("trusttunnel", true, true);
        h.fail("systemd-run", "");
        let run = h.run(&restart_soon("sudo "));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(
            run.called("systemctl --no-block restart trusttunnel"),
            "{run:?}"
        );

        h.fail("systemctl", "restart trusttunnel");
        assert_ne!(h.run(&restart_soon("sudo ")).status, 0, "nobody took it");
    }

    #[test]
    fn a_unit_that_cannot_be_loaded_is_refused_at_once() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_load_state("trusttunnel", "bad-setting");
        let run = h.run(&restart_soon("sudo "));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.called("systemd-run"), "{run:?}");
        assert!(!run.called("systemctl --no-block restart"), "{run:?}");

        h.set_load_state("trusttunnel", "loaded");
        h.fail("systemctl", "show");
        let run = h.run(&restart_soon("sudo "));
        assert_ne!(run.status, 0, "sudo refused: {run:?}");
        assert!(!run.called("systemd-run"), "{run:?}");
    }

    #[test]
    fn a_restart_matters_until_the_server_had_time_to_come_back() {
        let taken = Instant::now();
        assert_eq!(way_back(None, taken), None);
        let expected = WayBack {
            cut: taken + CUT_AFTER,
            until: taken + CUT_AFTER + WAY_BACK,
        };
        assert_eq!(way_back(Some(taken), taken), Some(expected));
        let last = expected.until - Duration::from_millis(1);
        assert_eq!(way_back(Some(taken), last), Some(expected));
        assert_eq!(way_back(Some(taken), expected.until), None);
    }

    #[tokio::test]
    async fn only_a_server_out_of_reach_is_asked_again() {
        let soon = Some(Instant::now() + Duration::from_secs(20));
        let tries = Cell::new(0);
        let connect = |answers: &'static [&'static str]| {
            let tries = &tries;
            tries.set(0);
            move || {
                let answer = answers.get(tries.get()).copied();
                tries.set(tries.get() + 1);
                async move { answer.map_or(Ok(()), |e| Err(e.to_string())) }
            }
        };
        let at_rest = |_: Instant| false;
        let back = reach_until(soon, at_rest, connect(&["SSH_CONNECT_FAILED|cut"])).await;
        assert_eq!((back, tries.get()), (Ok(()), 2));
        // The same without a restart, as long as the VPN changes.
        let changes = |_: Instant| tries.get() < 3;
        let cut = connect(&["SSH_CONNECT_FAILED|cut", "SSH_NETWORK_UNREACHABLE|host"]);
        let back = reach_until(None, changes, cut).await;
        assert_eq!((back, tries.get()), (Ok(()), 3));
        let gone = connect(&["SSH_TIMEOUT|host:22"; 9]);
        let back = reach_until(None, changes, gone).await;
        assert_eq!(
            (back, tries.get()),
            (Err("SSH_TIMEOUT|host:22".to_string()), 3)
        );

        for answer in [
            "SSH_PASSWORD_REJECTED",
            "SSH_HOST_KEY_CHANGED",
            "SSH_HOST_KEY_NOT_ACCEPTED",
        ] {
            let refused = [answer];
            let refused: &'static [&'static str] = Box::leak(Box::new(refused));
            let told = reach_until(soon, |_| true, connect(refused)).await;
            assert_eq!((told, tries.get()), (Err(answer.to_string()), 1));
        }

        // Without a restart, or when its time is over, the first answer stands.
        for until in [None, Some(Instant::now())] {
            let told = reach_until(until, at_rest, connect(&["SSH_TIMEOUT|host:22"])).await;
            assert_eq!(
                (told, tries.get()),
                (Err("SSH_TIMEOUT|host:22".to_string()), 1)
            );
        }
    }

    /// The panel's own restarts all go through this module, or their answer could be cut off again.
    #[test]
    fn the_panel_restarts_the_endpoint_only_from_here() {
        for (file, source) in [
            ("server_config", include_str!("server/server_config.rs")),
            ("server_hosts", include_str!("server/server_hosts.rs")),
            ("server_install", include_str!("server/server_install.rs")),
            (
                "server_lifecycle",
                include_str!("server/server_lifecycle.rs"),
            ),
        ] {
            let production = source.split("#[cfg(test)]").next().unwrap_or(source);
            for line in production
                .lines()
                .filter(|line| !line.trim().starts_with("//"))
            {
                assert!(!line.contains("restart trusttunnel"), "{file}: {line}");
                assert!(!line.contains("restart_now("), "{file}: {line}");
            }
        }
        // These two arm a guard, which is alone on the server and restarts the endpoint at once.
        for (file, source) in [
            (
                "server_camouflage",
                include_str!("server/server_camouflage.rs"),
            ),
            ("server_ipv6", include_str!("server/server_ipv6.rs")),
        ] {
            let production = source.split("#[cfg(test)]").next().unwrap_or(source);
            assert!(!production.contains("restart trusttunnel"), "{file}");
            assert_eq!(production.matches("restart_now(").count(), 1, "{file}");
        }
    }

    #[test]
    fn work_that_stops_the_endpoint_asks_first_whether_it_would_cut_itself_off() {
        for (source, function, first_change) in [
            (
                include_str!("server/server_lifecycle.rs"),
                "pub async fn server_stop_service(",
                "systemctl stop trusttunnel",
            ),
            (
                include_str!("server/server_install.rs"),
                "pub async fn uninstall_server(",
                "build_uninstall_script(",
            ),
            (
                include_str!("deploy.rs"),
                "pub async fn deploy_server(",
                "pre-install snapshot",
            ),
        ] {
            let body = source.split(function).nth(1).unwrap().to_lowercase();
            let asked = body.find("refuse_over_its_own_vpn(").unwrap();
            let changed = body.find(first_change).unwrap();
            assert!(asked < changed, "{function}");
        }
    }
}
