//! Phase 42 (RELAY-02): set up, check, repair and remove a relay over two SSH sessions.
//!
//! The scripts and their readers are in `server_relay.rs`; this file is the order they run in
//! and the way back. The order is the safety argument: both servers are only read until every
//! reason against the relay is excluded, the relay is changed before the main server, and the
//! main server's names change last, when the certificate is there. A first setup that fails
//! takes back everything it did. A run on a relay that exists is its repair and takes nothing
//! away.

use super::root_script::{is_complete, wrap};
use super::server_camouflage::{
    acquire_site_lock, as_root, is_connection_error, CamouflageProgress, CancelFlagGuard,
    PanelCancel, STATUS_DONE, STATUS_FAILED, STATUS_RUNNING,
};
use super::server_relay::*;
use crate::ssh::deploy::connect_auth_failure_code;
use crate::ssh::{exec_command_quiet, quiet_sudo, SshHandler, SshParams};
use futures_util::future::BoxFuture;
use russh::client;
use serde::Serialize;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tauri::Emitter;

pub(crate) const STEP_CHECK: &str = "check";
pub(crate) const STEP_INSTALL: &str = "install";
pub(crate) const STEP_CERTIFICATE: &str = "certificate";
pub(crate) const STEP_CONNECT: &str = "connect";
pub(crate) const STEP_VERIFY: &str = "verify";
pub(crate) const STEP_CLEAN_RELAY: &str = "clean_relay";
pub(crate) const STEP_CLEAN_MAIN: &str = "clean_main";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Main,
    Relay,
}

/// Runs one script as root on one of the two servers and returns its whole answer. Every script
/// may run twice, so an implementation may repeat one whose answer was cut off.
pub(crate) trait RelayIo: Send + Sync {
    fn run<'a>(&'a self, side: Side, script: String) -> BoxFuture<'a, Result<String, String>>;
}

/// What the window shows. The address and the domain are the user's own input and stay out of
/// every log (D-29).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatus {
    pub state: &'static str,
    pub domain: Option<String>,
    pub address: Option<String>,
    pub port: Option<u16>,
}

impl RelayStatus {
    fn bare(state: &'static str) -> Self {
        Self {
            state,
            domain: None,
            address: None,
            port: None,
        }
    }

    fn of(state: &'static str, relay: &RelayState) -> Self {
        Self {
            state,
            domain: Some(relay.domain.clone()),
            address: Some(relay.address.to_string()),
            port: Some(relay.port),
        }
    }
}

/// What the user typed, checked, and what the app knows about the main server.
#[derive(Debug, Clone)]
pub(crate) struct RelayPlan {
    pub(crate) domain: String,
    pub(crate) relay_port: u16,
    pub(crate) main_ssh_host: String,
    pub(crate) relay_ssh_host: String,
    /// The main server's IPv6 address when its endpoint answers there.
    pub(crate) main_v6: Option<Ipv6Addr>,
}

/// How often the way through the relay is tried before it counts as broken: some networks drop
/// a part of the new connections, up to a half of them on one real way.
const VERIFY_TRIES: u32 = 8;
const STATUS_TRIES: u32 = 6;

async fn read_main(io: &dyn RelayIo, domain: Option<&str>) -> Result<MainProbe, String> {
    let out = io.run(Side::Main, build_main_probe(domain)).await?;
    Ok(parse_main_probe(&out)?)
}

fn token(out: &str, expected: &str) -> bool {
    out.lines().any(|line| line.trim() == expected)
}

async fn change_hosts(
    io: &dyn RelayIo,
    old: &str,
    new: &str,
    certificate_of: Option<&str>,
) -> Result<(), String> {
    let out = io
        .run(Side::Main, build_hosts_change(old, new, certificate_of))
        .await?;
    Ok(parse_hosts_change(&out)?)
}

async fn save_state(io: &dyn RelayIo, state: &RelayState) -> Result<(), String> {
    let out = io.run(Side::Main, build_state_write(state)).await?;
    if token(&out, "STATE_SAVED") {
        Ok(())
    } else {
        Err("RELAY_CONNECT_FAILED".into())
    }
}

/// What this run has changed so far, for the way back.
#[derive(Default)]
struct Done {
    relay_touched: bool,
    main_touched: bool,
    cert_issued: bool,
}

/// Runs one step and reports it. A cancel is honoured before the step begins.
async fn step<T>(
    progress: &dyn CamouflageProgress,
    key: &str,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    if progress.cancelled() {
        return Err("RELAY_CANCELLED".into());
    }
    progress.step(key, STATUS_RUNNING);
    let result = work.await;
    progress.step(
        key,
        if result.is_ok() {
            STATUS_DONE
        } else {
            STATUS_FAILED
        },
    );
    result
}

struct Checked {
    main: MainProbe,
    forward: Forward,
    state: RelayState,
}

async fn check_both(io: &dyn RelayIo, plan: &RelayPlan) -> Result<Checked, String> {
    let main = read_main(io, Some(&plan.domain)).await?;
    if !main.active {
        return Err("RELAY_MAIN_STOPPED".into());
    }
    let own_name = main_name(&main.hosts_toml)?;
    if own_name.hostname.eq_ignore_ascii_case(&plan.domain) {
        return Err("RELAY_DOMAIN_IS_MAIN".into());
    }
    if name_is_taken(&main.hosts_toml, &plan.domain) {
        return Err("RELAY_DOMAIN_TAKEN".into());
    }
    if main
        .state
        .as_ref()
        .is_some_and(|state| state.domain != plan.domain)
    {
        return Err("RELAY_EXISTS".into());
    }
    let main_port = main_listen_port(&main.vpn_toml)?;

    let out = io
        .run(Side::Relay, build_relay_probe(plan.relay_port))
        .await?;
    let relay = parse_relay_probe(&out)?;
    judge_relay(&relay, &plan.domain, plan.relay_port)?;
    let address = relay_address(&plan.relay_ssh_host, &plan.domain, &main, &relay)?;

    let v4 = main_address_v4(&plan.main_ssh_host, &main);
    if v4 == Some(address) {
        return Err("RELAY_IS_MAIN".into());
    }
    let candidates: Vec<IpAddr> = v4
        .map(IpAddr::V4)
        .into_iter()
        .chain(plan.main_v6.map(IpAddr::V6))
        .collect();
    if candidates.is_empty() {
        return Err("RELAY_MAIN_UNREACHABLE".into());
    }
    let out = io
        .run(Side::Relay, build_reach_probe(&candidates, main_port))
        .await?;
    let forward = Forward {
        addresses: parse_reach(&out, &candidates)?,
        main_port,
        relay_port: plan.relay_port,
        dual_stack: relay.v6_stack,
    };
    let state = RelayState {
        domain: plan.domain.clone(),
        address,
        port: plan.relay_port,
        // A relay that worked before stays "ready": a repair that fails is no unfinished setup.
        ready: main.state.as_ref().is_some_and(|state| state.ready),
        cert_issued: main.state.as_ref().is_some_and(|state| state.cert_issued),
    };
    Ok(Checked {
        main,
        forward,
        state,
    })
}

async fn install_relay(io: &dyn RelayIo, checked: &Checked) -> Result<(), String> {
    let out = io.run(Side::Relay, build_haproxy_install()).await?;
    if !token(&out, "HAPROXY_READY") {
        return Err("RELAY_INSTALL_FAILED".into());
    }
    let out = io
        .run(
            Side::Relay,
            build_relay_start(&checked.forward, &checked.state.domain),
        )
        .await?;
    if !token(&out, "RELAY_RUNNING") {
        return Err("RELAY_START_FAILED".into());
    }
    let port = checked.state.port;
    let out = io
        .run(Side::Main, build_ports_probe(checked.state.address, port))
        .await?;
    parse_ports_probe(&out, port)
}

async fn look_through(
    io: &dyn RelayIo,
    state: &RelayState,
    vpn_toml: &str,
    tries: u32,
) -> Result<RouteView, String> {
    let own = own_doors(vpn_toml)?;
    let script = build_route_check(&state.domain, state.address, state.port, &own, tries);
    let out = io.run(Side::Main, script).await?;
    Ok(parse_route_check(
        &out,
        connect_auth_failure_code(vpn_toml),
    )?)
}

/// Set the relay up, or repair the one that is there.
pub(crate) async fn setup(
    io: &dyn RelayIo,
    progress: &dyn CamouflageProgress,
    plan: &RelayPlan,
) -> Result<RelayStatus, String> {
    let mut checked = step(progress, STEP_CHECK, check_both(io, plan)).await?;
    let first_time = checked.main.state.is_none();
    let mut done = Done::default();
    match apply(io, progress, &mut checked, &mut done).await {
        Ok(status) => Ok(status),
        Err(code) if !first_time => Err(code),
        Err(code) => {
            let restored = take_back(io, &checked.state.domain, &done).await;
            let base = code.as_str();
            Err(if restored {
                format!("{base}|restored")
            } else {
                "RELAY_ROLLBACK_FAILED".to_string()
            })
        }
    }
}

async fn apply(
    io: &dyn RelayIo,
    progress: &dyn CamouflageProgress,
    checked: &mut Checked,
    done: &mut Done,
) -> Result<RelayStatus, String> {
    if progress.cancelled() {
        return Err("RELAY_CANCELLED".into());
    }
    done.relay_touched = true;
    step(progress, STEP_INSTALL, install_relay(io, checked)).await?;

    let domain = checked.state.domain.clone();
    let issued = step(progress, STEP_CERTIFICATE, async {
        done.main_touched = true;
        save_state(io, &checked.state).await?;
        let out = io.run(Side::Main, build_certificate(&domain)).await?;
        parse_certificate(&out)
    })
    .await?;
    done.cert_issued = issued;
    checked.state.cert_issued |= issued;

    step(progress, STEP_CONNECT, async {
        save_state(io, &checked.state).await?;
        // Read again: getting the certificate took a while.
        let now = read_main(io, None).await?;
        let new = add_relay_host(&now.hosts_toml, &domain)?;
        change_hosts(io, &now.hosts_toml, &new, Some(&domain)).await
    })
    .await?;

    step(progress, STEP_VERIFY, async {
        match look_through(io, &checked.state, &checked.main.vpn_toml, VERIFY_TRIES).await? {
            RouteView::Works => {}
            RouteView::RelaySilent => return Err("RELAY_VERIFY_FAILED|relay".into()),
            RouteView::MainSilent => return Err("RELAY_VERIFY_FAILED|main".into()),
            RouteView::BadCertificate => return Err("RELAY_VERIFY_FAILED|certificate".into()),
            RouteView::ForeignCertificate => return Err("RELAY_VERIFY_FAILED|foreign".into()),
            RouteView::NoTunnel => return Err("RELAY_VERIFY_FAILED|tunnel".into()),
        }
        checked.state.ready = true;
        save_state(io, &checked.state).await
    })
    .await?;
    Ok(RelayStatus::of("on", &checked.state))
}

/// Undo a first setup in reverse order. `true` only when every part confirmed itself.
async fn take_back(io: &dyn RelayIo, domain: &str, done: &Done) -> bool {
    let main = if done.main_touched {
        clean_main(io, domain, done.cert_issued).await.is_ok()
    } else {
        true
    };
    let relay = if done.relay_touched {
        clean_relay(io, domain).await.is_ok()
    } else {
        true
    };
    main && relay
}

async fn clean_relay(io: &dyn RelayIo, domain: &str) -> Result<(), String> {
    let out = io.run(Side::Relay, build_relay_removal(domain)).await?;
    if token(&out, "RELAY_REMOVED") {
        Ok(())
    } else if token(&out, "RELAY_OF_ANOTHER") {
        Err("RELAY_WRONG_SERVER".into())
    } else {
        Err("RELAY_REMOVE_FAILED".into())
    }
}

async fn clean_main(io: &dyn RelayIo, domain: &str, cert_issued: bool) -> Result<(), String> {
    let now = read_main(io, None).await?;
    let without = remove_relay_host(&now.hosts_toml, domain)?;
    if without != now.hosts_toml {
        if now.active {
            change_hosts(io, &now.hosts_toml, &without, None).await?;
        } else {
            return Err("RELAY_MAIN_STOPPED".into());
        }
    }
    let lets_encrypt = main_name(&now.hosts_toml)?.lets_encrypt;
    let out = io
        .run(
            Side::Main,
            build_main_cleanup(domain, cert_issued, lets_encrypt),
        )
        .await?;
    if token(&out, "MAIN_CLEAN") {
        Ok(())
    } else {
        Err("RELAY_REMOVE_FAILED".into())
    }
}

/// Remove the relay: first on its own server, then what the main server keeps for it. With
/// `main_only` the relay's server is left alone, because it is gone or lost. A main server that
/// knows no relay has nothing to remove, and no name to tell which relay would be the right one.
pub(crate) async fn remove(
    io: &dyn RelayIo,
    progress: &dyn CamouflageProgress,
    main_only: bool,
) -> Result<RelayStatus, String> {
    let main = read_main(io, None).await?;
    let known = main
        .state
        .as_ref()
        .map(|state| (state.domain.clone(), state.cert_issued));
    if let Some((domain, cert_issued)) = known {
        if !main_only {
            step(progress, STEP_CLEAN_RELAY, clean_relay(io, &domain)).await?;
        }
        step(
            progress,
            STEP_CLEAN_MAIN,
            clean_main(io, &domain, cert_issued),
        )
        .await?;
    }
    Ok(RelayStatus::bare("off"))
}

/// The relay as the main server knows it. With `look` the way through the relay is tried, so the
/// answer says which of the two servers is silent (D-05).
pub(crate) async fn status(io: &dyn RelayIo, look: bool) -> Result<RelayStatus, String> {
    let main = match read_main(io, None).await {
        Ok(main) => main,
        Err(code) if code == "RELAY_MAIN_UNREADABLE" => {
            return Ok(RelayStatus::bare("unavailable"));
        }
        Err(code) => return Err(code),
    };
    let Some(state) = &main.state else {
        return Ok(RelayStatus::bare("off"));
    };
    if !state.ready || !has_relay_host(&main.hosts_toml, &state.domain) {
        return Ok(RelayStatus::of("unfinished", state));
    }
    if !look {
        return Ok(RelayStatus::of("on", state));
    }
    let view = look_through(io, state, &main.vpn_toml, STATUS_TRIES).await;
    Ok(RelayStatus::of(
        match view {
            Ok(RouteView::Works) => "on",
            Ok(RouteView::RelaySilent) => "relay_silent",
            Ok(RouteView::MainSilent) => "main_silent",
            Ok(RouteView::BadCertificate) => "bad_certificate",
            Ok(RouteView::ForeignCertificate) => "foreign_certificate",
            Ok(RouteView::NoTunnel) => "no_tunnel",
            Err(_) => "unknown",
        },
        state,
    ))
}

// ── Over SSH ────────────────────────────────────────────────────────────────────────────

/// Is this server a relay, and how is it? Quiet: the answer holds the main server's addresses.
pub(crate) async fn relay_self(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<Option<RelaySelf>, String> {
    let (out, _) = exec_command_quiet(handle, &as_root(sudo, &wrap(&build_self_probe()))).await?;
    Ok(parse_self_probe(&out)?)
}

/// Far more than the slowest package mirror needs: a server that only keeps the app waiting must
/// not hold the setup for good.
const LONGEST_SCRIPT: Duration = Duration::from_secs(20 * 60);

struct Session {
    app: tauri::AppHandle,
    params: SshParams,
    sudo: &'static str,
    handle: tokio::sync::Mutex<Option<client::Handle<SshHandler>>>,
}

impl Session {
    async fn open(app: &tauri::AppHandle, params: SshParams) -> Result<Self, String> {
        let handle = params.connect_with_app(app.clone()).await?;
        let sudo = quiet_sudo(&handle).await;
        Ok(Self {
            app: app.clone(),
            params,
            sudo,
            handle: tokio::sync::Mutex::new(Some(handle)),
        })
    }

    /// One script, and once more over a fresh session when the answer was cut off.
    async fn run(&self, script: &str) -> Result<String, String> {
        let command = as_root(self.sudo, &wrap(script));
        let mut slot = self.handle.lock().await;
        for attempt in 0..2 {
            if slot.is_none() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                *slot = Some(self.params.connect_with_app(self.app.clone()).await?);
            }
            let Some(handle) = slot.as_ref() else {
                break;
            };
            let answer = tokio::time::timeout(LONGEST_SCRIPT, exec_command_quiet(handle, &command))
                .await
                .unwrap_or_else(|_| Err("RELAY_CONNECTION_LOST".into()));
            match answer {
                Ok((out, _)) if is_complete(&out) => return Ok(out),
                // A server that lets this user do nothing as root answers with nothing.
                Ok((out, code)) if code > 0 && out.trim().is_empty() && !self.sudo.is_empty() => {
                    return Err("RELAY_NO_ROOT".into());
                }
                Ok(_) => {}
                Err(error) if is_connection_error(&error) => {}
                Err(error) => return Err(error),
            }
            if attempt == 0 {
                *slot = None;
            }
        }
        Err("RELAY_CONNECTION_LOST".into())
    }
}

/// The two sessions of one run. The relay's session may be missing: a removal on the main server
/// only, or the status, needs none.
struct SshIo {
    main: Session,
    relay: Option<Session>,
}

impl RelayIo for SshIo {
    fn run<'a>(&'a self, side: Side, script: String) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            match (side, &self.relay) {
                (Side::Main, _) => self.main.run(&script).await,
                (Side::Relay, Some(relay)) => relay
                    .run(&script)
                    .await
                    .map_err(|code| relay_ssh_code(&code)),
                (Side::Relay, None) => Err("RELAY_SSH|SSH_CONNECT_FAILED".into()),
            }
        })
    }
}

/// An SSH error of the relay's own session says so: the window shows two servers, and
/// "the password was refused" has to name the right one.
fn relay_ssh_code(code: &str) -> String {
    if code.starts_with("RELAY_") {
        code.to_string()
    } else {
        format!("RELAY_SSH|{code}")
    }
}

/// The status over one pooled session, without a second connection to the main server.
struct PooledMain<'a> {
    handle: &'a client::Handle<SshHandler>,
}

impl RelayIo for PooledMain<'_> {
    fn run<'a>(&'a self, side: Side, script: String) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            if side == Side::Relay {
                return Err("RELAY_CHECK_FAILED".into());
            }
            let sudo = quiet_sudo(self.handle).await;
            let (out, _) = exec_command_quiet(self.handle, &as_root(sudo, &wrap(&script))).await?;
            if is_complete(&out) {
                Ok(out)
            } else {
                Err("RELAY_CHECK_FAILED".into())
            }
        })
    }
}

#[derive(Clone, Serialize)]
struct RelayStepPayload {
    step: String,
    status: String,
}

/// The panel's reporter: one `relay-step` event per call, with the step and its status only.
struct RelayProgress {
    app: tauri::AppHandle,
    cancel: PanelCancel,
}

impl CamouflageProgress for RelayProgress {
    fn step(&self, key: &str, status: &str) {
        let _ = self.app.emit(
            "relay-step",
            RelayStepPayload {
                step: key.to_string(),
                status: status.to_string(),
            },
        );
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_set()
    }
}

/// What the window sends for a setup.
#[derive(Clone)]
pub struct RelaySetupInput {
    pub relay: SshParams,
    pub domain: String,
    pub port: u16,
}

pub async fn relay_enable(
    app: &tauri::AppHandle,
    main: SshParams,
    input: RelaySetupInput,
    cancel: Arc<AtomicBool>,
) -> Result<RelayStatus, String> {
    let domain = normalize_relay_domain(&input.domain)?;
    if input.port == 0 || input.port == 80 {
        return Err("RELAY_PORT_INVALID".into());
    }
    let _lock = acquire_site_lock(&main.host, main.port).map_err(|_| "RELAY_BUSY")?;
    let _cancel_flag = CancelFlagGuard::take(cancel.clone());
    let progress = RelayProgress {
        app: app.clone(),
        cancel: PanelCancel::watching(cancel),
    };
    let main_session = Session::open(app, main.clone()).await?;
    let relay_session = Session::open(app, input.relay.clone())
        .await
        .map_err(|code| relay_ssh_code(&code))?;
    let main_v6 = {
        let slot = main_session.handle.lock().await;
        match slot.as_ref() {
            Some(handle) => super::server_ipv6::probe_ipv6(app, handle)
                .await
                .ok()
                .and_then(|probe| super::server_ipv6::export_ipv6_for(&probe)),
            None => None,
        }
    };
    let plan = RelayPlan {
        domain,
        relay_port: input.port,
        main_ssh_host: main.host.clone(),
        relay_ssh_host: input.relay.host.clone(),
        main_v6,
    };
    let io = SshIo {
        main: main_session,
        relay: Some(relay_session),
    };
    setup(&io, &progress, &plan).await
}

pub async fn relay_disable(
    app: &tauri::AppHandle,
    main: SshParams,
    relay: Option<SshParams>,
) -> Result<RelayStatus, String> {
    let _lock = acquire_site_lock(&main.host, main.port).map_err(|_| "RELAY_BUSY")?;
    let progress = RelayProgress {
        app: app.clone(),
        cancel: PanelCancel::none(),
    };
    let main_only = relay.is_none();
    let relay = match relay {
        Some(params) => Some(
            Session::open(app, params)
                .await
                .map_err(|code| relay_ssh_code(&code))?,
        ),
        None => None,
    };
    let io = SshIo {
        main: Session::open(app, main).await?,
        relay,
    };
    remove(&io, &progress, main_only).await
}

pub async fn relay_get_status(
    handle: &client::Handle<SshHandler>,
    look: bool,
) -> Result<RelayStatus, String> {
    status(&PooledMain { handle }, look).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::root_script::END_TOKEN;
    use std::sync::Mutex;

    /// Steps in the order the window saw them; cancels when a named step has finished.
    #[derive(Default)]
    struct Steps {
        seen: Mutex<Vec<String>>,
        cancel_after: Option<&'static str>,
    }

    impl CamouflageProgress for Steps {
        fn step(&self, key: &str, status: &str) {
            self.seen.lock().unwrap().push(format!("{key}:{status}"));
        }

        fn cancelled(&self) -> bool {
            self.cancel_after.is_some_and(|key| {
                self.seen
                    .lock()
                    .unwrap()
                    .contains(&format!("{key}:{STATUS_DONE}"))
            })
        }
    }

    const DOMAIN: &str = "relay.example.net";
    const HOSTS: &str = "[[main_hosts]]\nhostname = \"main.example.com\"\ncert_chain_path = \"/etc/letsencrypt/live/main.example.com/fullchain.pem\"\nprivate_key_path = \"/etc/letsencrypt/live/main.example.com/privkey.pem\"\n";

    /// Two servers that answer by the kind of script. `broken` names the answer that goes wrong.
    struct Servers {
        hosts: Mutex<String>,
        state: Mutex<Option<String>>,
        log: Mutex<Vec<&'static str>>,
        broken: Option<(&'static str, &'static str)>,
    }

    impl Servers {
        fn new() -> Self {
            Self {
                hosts: Mutex::new(HOSTS.into()),
                state: Mutex::new(None),
                log: Mutex::new(Vec::new()),
                broken: None,
            }
        }

        fn breaking(kind: &'static str, answer: &'static str) -> Self {
            Self {
                broken: Some((kind, answer)),
                ..Self::new()
            }
        }

        fn embedded(script: &str, after: &str) -> String {
            let rest = &script[script.find(after).unwrap()..];
            let start = rest.find("printf '%s' '").unwrap() + 13;
            let text = &rest[start..start + rest[start..].find('\'').unwrap()];
            use base64::Engine;
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(text)
                    .unwrap(),
            )
            .unwrap()
        }

        fn answer(&self, side: Side, script: &str) -> String {
            use base64::Engine;
            let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
            let kind = match side {
                Side::Main if script.contains("HOSTS_APPLIED") => "hosts",
                Side::Main if script.contains("CERT_READY") => "certificate",
                Side::Main if script.contains("STATE_SAVED") => "state",
                Side::Main if script.contains("MAIN_CLEAN") => "main_cleanup",
                Side::Main if script.contains("TLS_RC") => "route",
                Side::Main if script.contains("TLS_OPEN") => "ports",
                Side::Main => "main_probe",
                Side::Relay if script.contains("REACH_0") => "reach",
                Side::Relay if script.contains("HAPROXY_READY") => "install",
                Side::Relay if script.contains("RELAY_RUNNING") => "start",
                Side::Relay if script.contains("RELAY_REMOVED") => "relay_cleanup",
                Side::Relay => "relay_probe",
            };
            self.log.lock().unwrap().push(kind);
            if let Some((_, answer)) = self.broken.filter(|(broken, _)| *broken == kind) {
                return format!("{answer}\n{END_TOKEN}\n");
            }
            let body = match kind {
                "main_probe" => {
                    let state = self.state.lock().unwrap().clone();
                    format!(
                        "ACTIVE=active\nHOSTS={}\nVPN={}\n{}SRC4=8.8.8.8\nDNS4=8.8.4.4\nDNS6=",
                        b64(&self.hosts.lock().unwrap()),
                        b64("listen_address = \"[::]:443\"\n"),
                        state
                            .map(|text| format!("STATE={}\n", b64(&text)))
                            .unwrap_or_default(),
                    )
                }
                "relay_probe" => "UID0=0\nSYSTEMD\nPKG=apt-get\nPORT_TLS=free\nPORT_WEB=free\nADDR4=8.8.4.4\nADDR6=\nV6_STACK\nDISK=9000".into(),
                "reach" => "REACH_0=5\nREACH_1=10".into(),
                "install" => "HAPROXY_READY".into(),
                "start" => "RELAY_RUNNING".into(),
                "ports" => "TLS_OPEN\nWEB_OPEN".into(),
                "certificate" => "CERT_READY".into(),
                "state" => {
                    *self.state.lock().unwrap() = Some(Self::embedded(script, "umask"));
                    "STATE_SAVED".into()
                }
                "hosts" => {
                    *self.hosts.lock().unwrap() = Self::embedded(script, "mktemp");
                    "HOSTS_APPLIED".into()
                }
                "route" => "KEY_COMPARED\nTLS_RC=0\nCONNECT=407".into(),
                "relay_cleanup" => "RELAY_REMOVED".into(),
                "main_cleanup" => {
                    *self.state.lock().unwrap() = None;
                    "MAIN_CLEAN".into()
                }
                _ => String::new(),
            };
            format!("{body}\n{END_TOKEN}\n")
        }
    }

    impl RelayIo for Servers {
        fn run<'a>(&'a self, side: Side, script: String) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move { Ok(self.answer(side, &script)) })
        }
    }

    fn plan() -> RelayPlan {
        RelayPlan {
            domain: DOMAIN.into(),
            relay_port: 443,
            main_ssh_host: "8.8.8.8".into(),
            relay_ssh_host: "8.8.4.4".into(),
            main_v6: Some("2001:4860::1".parse().unwrap()),
        }
    }

    #[tokio::test]
    async fn a_setup_ends_with_the_name_the_state_and_a_proof() {
        let servers = Servers::new();
        let steps = Steps::default();
        let result = setup(&servers, &steps, &plan()).await.unwrap();
        assert_eq!(result.state, "on");
        assert_eq!(result.address.as_deref(), Some("8.8.4.4"));
        assert!(has_relay_host(&servers.hosts.lock().unwrap(), DOMAIN));
        let state = parse_state(servers.state.lock().unwrap().as_deref().unwrap()).unwrap();
        assert!(state.ready && state.cert_issued);
        let seen = steps.seen.lock().unwrap().join(" ");
        assert_eq!(
            seen,
            "check:running check:done install:running install:done certificate:running certificate:done connect:running connect:done verify:running verify:done"
        );
        // The proof comes before "ready" is written down.
        let log = servers.log.lock().unwrap().clone();
        let proof = log.iter().position(|kind| *kind == "route").unwrap();
        assert_eq!(
            log.iter().rposition(|kind| *kind == "state"),
            Some(proof + 1)
        );
        assert_eq!(status(&servers, true).await.unwrap().state, "on");
    }

    #[tokio::test]
    async fn a_failure_at_any_step_leaves_both_servers_as_they_were() {
        for (kind, answer, code) in [
            ("install", "HAPROXY_FAILED", "RELAY_INSTALL_FAILED"),
            ("start", "RELAY_NOT_RUNNING", "RELAY_START_FAILED"),
            ("ports", "TLS_OPEN", "RELAY_PORT_CLOSED|80"),
            ("certificate", "CERT_FAILED=dns", "RELAY_CERT_FAILED|dns"),
            ("route", "TLS_RC=35\nRELAY_OPEN", "RELAY_VERIFY_FAILED|main"),
            (
                "route",
                "KEY_COMPARED\nTLS_RC=90",
                "RELAY_VERIFY_FAILED|foreign",
            ),
            (
                "route",
                "TLS_RC=60\nRELAY_OPEN",
                "RELAY_VERIFY_FAILED|certificate",
            ),
        ] {
            let servers = Servers::breaking(kind, answer);
            let result = setup(&servers, &Steps::default(), &plan()).await;
            assert_eq!(result, Err(format!("{code}|restored")), "{kind}");
            assert_eq!(*servers.hosts.lock().unwrap(), HOSTS, "{kind}");
            assert!(servers.state.lock().unwrap().is_none(), "{kind}");
            assert!(servers.log.lock().unwrap().contains(&"relay_cleanup"));
        }
    }

    #[tokio::test]
    async fn an_incomplete_way_back_is_never_called_restored() {
        let servers = Servers::breaking("relay_cleanup", "");
        // The certificate step fails too: its answer is unknown to the fake below.
        struct Both<'a>(&'a Servers);
        impl RelayIo for Both<'_> {
            fn run<'a>(
                &'a self,
                side: Side,
                script: String,
            ) -> BoxFuture<'a, Result<String, String>> {
                Box::pin(async move {
                    if script.contains("CERT_READY") {
                        return Ok(format!("CERT_FAILED=other\n{END_TOKEN}\n"));
                    }
                    Ok(self.0.answer(side, &script))
                })
            }
        }
        assert_eq!(
            setup(&Both(&servers), &Steps::default(), &plan()).await,
            Err("RELAY_ROLLBACK_FAILED".into())
        );
    }

    #[tokio::test]
    async fn a_refused_relay_changes_nothing() {
        let servers = Servers::breaking(
            "relay_probe",
            "UID0=0\nSYSTEMD\nPKG=apt-get\nPORT_TLS=busy nginx\nPORT_WEB=free\nADDR4=8.8.4.4\nDISK=9000",
        );
        assert_eq!(
            setup(&servers, &Steps::default(), &plan()).await,
            Err("RELAY_PORT_BUSY|443|nginx".into())
        );
        assert_eq!(*servers.log.lock().unwrap(), ["main_probe", "relay_probe"]);
    }

    #[tokio::test]
    async fn the_main_domain_and_a_second_relay_are_refused() {
        let servers = Servers::new();
        let own = RelayPlan {
            domain: "main.example.com".into(),
            ..plan()
        };
        assert_eq!(
            setup(&servers, &Steps::default(), &own).await,
            Err("RELAY_DOMAIN_IS_MAIN".into())
        );
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        let other = RelayPlan {
            domain: "second.example.net".into(),
            ..plan()
        };
        assert_eq!(
            setup(&servers, &Steps::default(), &other).await,
            Err("RELAY_EXISTS".into())
        );
    }

    #[tokio::test]
    async fn a_cancel_before_the_main_server_is_changed_takes_the_relay_back() {
        let servers = Servers::new();
        let steps = Steps {
            cancel_after: Some(STEP_INSTALL),
            ..Steps::default()
        };
        assert_eq!(
            setup(&servers, &steps, &plan()).await,
            Err("RELAY_CANCELLED|restored".into())
        );
        let log = servers.log.lock().unwrap();
        assert!(!log.contains(&"certificate") && log.contains(&"relay_cleanup"));
    }

    #[tokio::test]
    async fn a_repair_that_fails_takes_nothing_away() {
        let mut servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        servers.broken = Some(("start", "RELAY_NOT_RUNNING"));
        servers.log.lock().unwrap().clear();
        assert_eq!(
            setup(&servers, &Steps::default(), &plan()).await,
            Err("RELAY_START_FAILED".into())
        );
        assert!(has_relay_host(&servers.hosts.lock().unwrap(), DOMAIN));
        assert!(!servers.log.lock().unwrap().contains(&"relay_cleanup"));
    }

    #[tokio::test]
    async fn a_repair_keeps_the_knowledge_that_the_certificate_is_the_apps() {
        let mut servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        servers.broken = Some(("certificate", "CERT_WAS_THERE\nCERT_READY"));
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        let state = parse_state(servers.state.lock().unwrap().as_deref().unwrap()).unwrap();
        assert!(state.cert_issued && state.ready);
    }

    #[tokio::test]
    async fn a_removal_cleans_the_relay_first_and_then_the_main_server() {
        let servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        servers.log.lock().unwrap().clear();
        let result = remove(&servers, &Steps::default(), false).await.unwrap();
        assert_eq!(result.state, "off");
        assert_eq!(*servers.hosts.lock().unwrap(), HOSTS);
        assert_eq!(
            *servers.log.lock().unwrap(),
            [
                "main_probe",
                "relay_cleanup",
                "main_probe",
                "hosts",
                "main_cleanup"
            ]
        );
        assert_eq!(status(&servers, true).await.unwrap().state, "off");
    }

    /// The access was typed for a server that is the relay of another main server.
    #[tokio::test]
    async fn a_removal_never_touches_the_relay_of_another_server() {
        let mut servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        servers.broken = Some(("relay_cleanup", "RELAY_OF_ANOTHER"));
        servers.log.lock().unwrap().clear();
        assert_eq!(
            remove(&servers, &Steps::default(), false).await,
            Err("RELAY_WRONG_SERVER".into())
        );
        // The main server keeps its relay, so the right one can still be removed.
        assert!(has_relay_host(&servers.hosts.lock().unwrap(), DOMAIN));
        assert_eq!(
            *servers.log.lock().unwrap(),
            ["main_probe", "relay_cleanup"]
        );
        // A main server without a relay has nothing to take away anywhere.
        let bare = Servers::new();
        remove(&bare, &Steps::default(), false).await.unwrap();
        assert_eq!(*bare.log.lock().unwrap(), ["main_probe"]);
    }

    #[tokio::test]
    async fn a_lost_relay_is_removed_on_the_main_server_only() {
        let servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        servers.log.lock().unwrap().clear();
        remove(&servers, &Steps::default(), true).await.unwrap();
        assert!(!servers.log.lock().unwrap().contains(&"relay_cleanup"));
        assert_eq!(*servers.hosts.lock().unwrap(), HOSTS);
    }

    #[tokio::test]
    async fn the_status_names_the_silent_server() {
        let mut servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        for (answer, state) in [
            ("TLS_RC=7\nCONNECT=000", "relay_silent"),
            ("TLS_RC=35\nRELAY_OPEN\nCONNECT=000", "main_silent"),
            ("TLS_RC=60\nRELAY_OPEN\nCONNECT=000", "bad_certificate"),
            (
                "KEY_COMPARED\nTLS_RC=90\nRELAY_OPEN\nCONNECT=000",
                "foreign_certificate",
            ),
            ("KEY_COMPARED\nTLS_RC=0\nCONNECT=000", "no_tunnel"),
            ("TLS_RC=0\nCONNECT=407", "unknown"),
            ("NO_CURL", "unknown"),
        ] {
            servers.broken = Some(("route", answer));
            assert_eq!(status(&servers, true).await.unwrap().state, state);
        }
        // Without the look nothing is asked.
        assert_eq!(status(&servers, false).await.unwrap().state, "on");
    }

    #[tokio::test]
    async fn a_name_lost_from_the_settings_reads_as_unfinished() {
        let servers = Servers::new();
        setup(&servers, &Steps::default(), &plan()).await.unwrap();
        *servers.hosts.lock().unwrap() = HOSTS.into();
        assert_eq!(status(&servers, true).await.unwrap().state, "unfinished");
        let unreadable = Servers::breaking("main_probe", "ACTIVE=active");
        assert_eq!(
            status(&unreadable, true).await.unwrap().state,
            "unavailable"
        );
    }

    #[test]
    fn an_ssh_error_of_the_relay_says_whose_it_is() {
        assert_eq!(
            relay_ssh_code("SSH_AUTH_FAILED|x"),
            "RELAY_SSH|SSH_AUTH_FAILED|x"
        );
        assert_eq!(relay_ssh_code("RELAY_NO_ROOT"), "RELAY_NO_ROOT");
    }

    // ── The real scripts on two containers (42-02, task 3) ──────────────────────────────

    /// Two containers with systemd (`scripts/server-lab/up.sh relay`), named by
    /// `TT_RELAY_LAB_MAIN` and `TT_RELAY_LAB_RELAY`.
    struct Lab {
        main: String,
        relay: String,
    }

    impl Lab {
        fn exec(&self, side: Side, script: &str) -> String {
            use std::io::Write;
            let name = if side == Side::Main {
                &self.main
            } else {
                &self.relay
            };
            let mut child = std::process::Command::new("docker")
                .args(["exec", "-i", name, "bash"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            let errors = String::from_utf8_lossy(&out.stderr);
            if !errors.trim().is_empty() {
                println!("[{side:?} stderr] {}", errors.trim());
            }
            String::from_utf8_lossy(&out.stdout).to_string()
        }

        /// Files, rules and units of both servers, without what the package manager keeps for
        /// itself.
        fn picture(&self) -> String {
            let script = "find /etc /opt/trusttunnel /usr/local -type f -not -path '/etc/ssl/certs/*' -not -name '*-' -not -name '*.lock' -print0 | sort -z | xargs -0 sha256sum; iptables-save | grep '^-A'; ip6tables-save | grep '^-A'; systemctl list-unit-files --no-legend | awk '{print $1,$2}'; ls -la /opt/trusttunnel | awk '{print $1,$3,$9}'";
            format!(
                "{}\n----\n{}",
                self.exec(Side::Main, script),
                self.exec(Side::Relay, script)
            )
        }
    }

    impl RelayIo for Lab {
        fn run<'a>(&'a self, side: Side, script: String) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move {
                let out = self.exec(side, &wrap(&script));
                if is_complete(&out) {
                    Ok(out)
                } else {
                    Err("RELAY_CONNECTION_LOST".into())
                }
            })
        }
    }

    fn differences(before: &str, after: &str) -> Vec<String> {
        let (old, new): (Vec<&str>, Vec<&str>) =
            (before.lines().collect(), after.lines().collect());
        old.iter()
            .filter(|line| !new.contains(line))
            .map(|line| format!("- {line}"))
            .chain(
                new.iter()
                    .filter(|line| !old.contains(line))
                    .map(|line| format!("+ {line}")),
            )
            .collect()
    }

    #[tokio::test]
    #[ignore = "needs the two lab containers"]
    async fn lab_setup_repair_failures_and_removal() {
        let lab = Lab {
            main: std::env::var("TT_RELAY_LAB_MAIN").unwrap(),
            relay: std::env::var("TT_RELAY_LAB_RELAY").unwrap(),
        };
        let plan = RelayPlan {
            domain: "relay.test".into(),
            relay_port: 443,
            main_ssh_host: "172.43.0.10".into(), // pii-gate-allow: the lab's own docker network
            relay_ssh_host: "172.43.0.20".into(), // pii-gate-allow: the lab's own docker network
            main_v6: Some("fd43:43::10".parse().unwrap()),
        };
        let steps = Steps::default();
        // What a run that was cut off left behind.
        remove(&lab, &steps, false).await.unwrap();
        let before = lab.picture();

        // A certificate that is refused.
        lab.exec(
            Side::Main,
            "echo 'too many certificates already issued' > /lab/certbot-fail",
        );
        let refused = setup(&lab, &steps, &plan).await;
        println!("certificate refused: {refused:?}");
        lab.exec(Side::Main, "rm /lab/certbot-fail");
        println!("left over: {:#?}", differences(&before, &lab.picture()));
        assert_eq!(refused, Err("RELAY_CERT_FAILED|limit|restored".into()));

        // An endpoint that ends itself on the new file.
        lab.exec(Side::Main, "mkdir -p /run/systemd/system/trusttunnel.service.d; printf '[Service]\\nExecReload=/bin/kill -KILL $MAINPID\\n' > /run/systemd/system/trusttunnel.service.d/90-lab.conf; systemctl daemon-reload");
        let killed = setup(&lab, &steps, &plan).await;
        println!("endpoint ended itself: {killed:?}");
        lab.exec(Side::Main, "rm /run/systemd/system/trusttunnel.service.d/90-lab.conf; systemctl daemon-reload; systemctl reset-failed trusttunnel; systemctl restart trusttunnel; sleep 2");
        println!("left over: {:#?}", differences(&before, &lab.picture()));

        let result = setup(&lab, &steps, &plan).await;
        println!("setup: {result:?}");
        assert_eq!(result.unwrap().state, "on");
        println!(
            "changed by the setup: {:#?}",
            differences(&before, &lab.picture())
        );
        println!(
            "{}",
            lab.exec(
                Side::Main,
                "cat /opt/trusttunnel/hosts.toml /opt/trusttunnel/relay/state"
            )
        );
        println!("{}", lab.exec(Side::Relay, "cat /etc/tt-relay/haproxy.cfg; systemctl show tt-relay -p User,DynamicUser,ActiveState; ps -o user,args -C haproxy; curl -sI http://127.0.0.1/ -H 'Host: relay.test' | head -5"));

        println!("repair: {:?}", setup(&lab, &steps, &plan).await);
        lab.exec(Side::Main, "systemctl stop trusttunnel");
        let main_silent = status(&lab, true).await.unwrap().state;
        lab.exec(Side::Main, "systemctl start trusttunnel; sleep 1");
        lab.exec(Side::Relay, "systemctl stop tt-relay");
        let relay_silent = status(&lab, true).await.unwrap().state;
        lab.exec(Side::Relay, "systemctl start tt-relay; sleep 1");
        println!(
            "silent: {main_silent} {relay_silent}, then {}",
            status(&lab, true).await.unwrap().state
        );
        assert_eq!((main_silent, relay_silent), ("main_silent", "relay_silent"));

        // Somebody on the relay has a certificate of his own for the name, and a valid one.
        let pem = lab.exec(
            Side::Main,
            "cd /tmp && openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout f.key -out f.csr -subj /CN=relay.test 2>/dev/null; printf 'subjectAltName=DNS:relay.test\n' > f.ext; openssl x509 -req -in f.csr -CA /lab/ca.pem -CAkey /lab/ca.key -CAcreateserial -days 90 -extfile f.ext -out f.pem 2>/dev/null; cat f.key f.pem; rm -f f.key f.csr f.ext f.pem",
        );
        lab.exec(Side::Relay, &format!("systemctl stop tt-relay; cat > /tmp/f.pem <<'EOF_LAB'\n{pem}EOF_LAB\n(setsid openssl s_server -accept 443 -cert /tmp/f.pem -key /tmp/f.pem -www >/dev/null 2>&1 </dev/null &); sleep 1"));
        let foreign = status(&lab, true).await.unwrap().state;
        lab.exec(
            Side::Relay,
            "pkill -x openssl; rm -f /tmp/f.pem; systemctl start tt-relay; sleep 1",
        );
        println!(
            "foreign: {foreign}, then {}",
            status(&lab, true).await.unwrap().state
        );
        assert_eq!(foreign, "foreign_certificate");
        // What a stranger sees on port 80 when nobody waits for Let's Encrypt.
        println!("{}", lab.exec(Side::Main, "exec 3<>/dev/tcp/relay.test/80; printf 'GET /.well-known/acme-challenge/x HTTP/1.1\r\nHost: relay.test\r\n\r\n' >&3; timeout 5 cat <&3; exec 3<>/dev/tcp/relay.test/80; printf 'nonsense\r\n\r\n' >&3; timeout 5 cat <&3"));

        println!("removal: {:?}", remove(&lab, &steps, false).await);
        let left = differences(&before, &lab.picture());
        println!("left over: {left:#?}");
    }
}
