//! Phase 47 (TG-01, TG-02, TG-03): install the Telegram proxy with the wanted kinds, or change the
//! kinds of an installed one.
//!
//! The scripts and their readers are in `server_web_proxy.rs`; the server program, the site and the
//! proxy come from the code of their own windows. This file is the order they run in and the way
//! back. The order is the safety argument: the server is only read until every reason against the
//! change is excluded, what is good on its own comes first and stays, and the settings of the
//! proxy come last, in one script that proves them or puts the old ones back. A new proxy does not
//! stay behind when it was only wanted for the WEB that failed.

use super::root_script::wrap;
use super::root_session::{RootSession, SessionCodes};
use super::server_camouflage::{
    acquire_proxy_lock, acquire_site_lock, as_root, build_cert_real_probe, camouflage_enable_inner,
    classify_cert_probe, reported, CamouflageProgress, CancelFlagGuard, CertProbe, PanelCancel,
    WindowSteps,
};
use super::server_mtproto::{
    build_foreign_presence_probe, build_legacy_mtproxy_probe, build_telemt_firewall_open,
    build_ufw_delete_by_number, foreign_install_blocked, mtproto_uninstall, mtproto_upgrade,
    parse_foreign_presence, parse_legacy_mtproxy_probe, run_telemt_install,
    settle_interrupted_change, validate_install_options, InstallOptions, TELEMT_PIN_VERSION,
};
use super::server_mtproto_fix::{
    build_mtproto_upgrade_probe, parse_mtproto_upgrade_probe, validate_mtproto_port,
};
use super::server_relay::main_listen_port;
use super::server_update::put_own_program;
use super::server_web_proxy::*;
use crate::ssh::endpoint_release::ServerVersion;
use crate::ssh::{exec_command_quiet, SshHandler, SshParams};
use futures_util::future::BoxFuture;
use russh::client;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub(crate) const STEP_CHECK: &str = "check";
pub(crate) const STEP_PROGRAM: &str = "program";
pub(crate) const STEP_SITE: &str = "site";
pub(crate) const STEP_PROXY: &str = "proxy";
pub(crate) const STEP_SETTINGS: &str = "settings";

/// The install of the proxy ends a cancelled run with this code, so the chain does the same.
const CANCELLED: &str = "MTPROTO_INSTALL_CANCELLED";
const ROLLBACK_FAILED: &str = "WEB_ROLLBACK_FAILED";

/// Ports for MTProto the app picks from when nobody asked for one: a proxy with WEB alone listens
/// there on loopback only.
const PORT_FIRST: u16 = 8443;
const PORT_LAST: u16 = 8499;

/// What the user chose in the window. The port and the domain are for a new install only.
pub(crate) struct Wanted {
    pub(crate) kinds: Kinds,
    pub(crate) port: Option<u16>,
    /// The site MTProto looks like; `None` is the server's own name.
    pub(crate) tls_domain: Option<String>,
    pub(crate) ssh_host: String,
    pub(crate) ssh_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewProxy {
    pub(crate) port: u16,
    /// Without it the proxy is never open to anybody, not even until WEB is there.
    pub(crate) mtproto: bool,
    pub(crate) tls_domain: Option<String>,
}

/// The work other windows of the panel do as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Part {
    /// Put right what an interrupted update of the proxy left behind.
    Settle,
    /// Our build of the server program.
    Program,
    /// The built-in site.
    Site,
    Install(NewProxy),
    /// The version of telemt this app comes with.
    Update,
    Remove,
}

pub(crate) trait Scripts: Send + Sync {
    /// Runs one script as root and returns its whole answer. Every script may run twice, so an
    /// implementation may repeat one whose answer was cut off.
    fn run<'a>(&'a self, script: String) -> BoxFuture<'a, Result<String, String>>;
}

pub(crate) trait ProxyIo: Scripts {
    fn put<'a>(&'a self, part: Part) -> BoxFuture<'a, Result<(), String>>;
}

/// Runs one step and reports it. A cancel is honoured before the step begins; in its middle only
/// the install listens to one.
async fn step<T>(
    progress: &dyn CamouflageProgress,
    key: &str,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    if progress.cancelled() {
        return Err(CANCELLED.into());
    }
    reported(progress, key, work).await
}

/// The error of a part says which part it was.
async fn named(area: &str, work: BoxFuture<'_, Result<(), String>>) -> Result<(), String> {
    work.await.map_err(|code| format!("{area}|{code}"))
}

/// `<CODE>|restored` says that the proxy is as it was before. The program and the site stay when
/// their own step was finished: the window has seen which one was.
pub(crate) async fn set_kinds(
    io: &dyn ProxyIo,
    progress: &dyn CamouflageProgress,
    wanted: &Wanted,
) -> Result<(), String> {
    if !wanted.kinds.mtproto && !wanted.kinds.web {
        return Err("WEB_NOTHING_LEFT".into());
    }
    validate_install_options(&InstallOptions {
        tls_domain: wanted.tls_domain.clone(),
        ..InstallOptions::default()
    })?;
    let plan = step(progress, STEP_CHECK, check(io, wanted)).await?;
    if plan.program {
        let work = named("WEB_PROGRAM", io.put(Part::Program));
        step(progress, STEP_PROGRAM, work).await?;
    }
    if plan.site {
        let work = named("WEB_SITE", io.put(Part::Site));
        step(progress, STEP_SITE, work).await?;
    }
    let is_new = plan.new.is_some();
    if let Some(proxy) = plan.new {
        step(progress, STEP_PROXY, io.put(Part::Install(proxy))).await?;
        if !wanted.kinds.web {
            return Ok(());
        }
    } else if plan.update {
        step(progress, STEP_PROXY, io.put(Part::Update)).await?;
    }
    match step(progress, STEP_SETTINGS, settings(io, wanted)).await {
        // Nobody asked for the proxy that is there now.
        Err(code) if is_new && (code == CANCELLED || !wanted.kinds.mtproto) => {
            Err(take_back(io, code).await)
        }
        result => result,
    }
}

struct Plan {
    /// There is no proxy yet.
    new: Option<NewProxy>,
    program: bool,
    site: bool,
    update: bool,
}

async fn read(io: &dyn Scripts) -> Result<WebProbe, String> {
    parse_web_probe(&io.run(build_web_probe()).await?)
}

async fn check(io: &dyn ProxyIo, wanted: &Wanted) -> Result<Plan, String> {
    let probe = read(io).await?;
    let mut plan = Plan {
        new: None,
        program: false,
        site: false,
        update: false,
    };
    match &probe.proxy_toml {
        Some(text) if probe.proxy_is_ours => {
            if !kinds_can_change(text) {
                return Err(CONFIG_ERROR.into());
            }
        }
        _ => plan.new = Some(new_proxy(io, &probe, wanted).await?),
    }
    if wanted.kinds.web {
        if !probe.view(CertProbe::Unknown).on {
            let cert = certificate(io, &probe).await?;
            if let Some(reason) = web_block(&probe, cert) {
                return Err(block_code(reason).into());
            }
        } else if !probe.vpn_runs {
            // Nothing is wrong with WEB, but the change could not be proven.
            return Err(block_code("vpn_stopped").into());
        }
        plan.program = probe.needs_program();
        plan.site = probe.needs_site();
    }
    // Nothing speaks against the change any more.
    if plan.new.is_none() {
        io.put(Part::Settle).await?;
        plan.update = wanted.kinds.web && proxy_is_old(io).await?;
    }
    Ok(plan)
}

/// Asks the server for its own page under its own name, when the answer decides anything.
async fn certificate(io: &dyn Scripts, probe: &WebProbe) -> Result<CertProbe, String> {
    let names = probe.names();
    let Some(name) = names.first().filter(|_| probe.cert_matters()) else {
        return Ok(CertProbe::Unknown);
    };
    let script = build_cert_real_probe("", name, WEB_PORT)?;
    Ok(classify_cert_probe(&io.run(script).await?))
}

/// A version somebody put there after this app was built stays.
async fn proxy_is_old(io: &dyn Scripts) -> Result<bool, String> {
    let found = parse_mtproto_upgrade_probe(&io.run(build_mtproto_upgrade_probe("")).await?);
    let installed = found
        .state
        .and_then(|state| ServerVersion::parse(&state.telemt?));
    let pin = ServerVersion::parse(TELEMT_PIN_VERSION);
    Ok(installed.is_none_or(|installed| pin.is_some_and(|pin| pin.is_newer_than(installed))))
}

async fn new_proxy(
    io: &dyn Scripts,
    probe: &WebProbe,
    wanted: &Wanted,
) -> Result<NewProxy, String> {
    let (files, ours) = parse_foreign_presence(&io.run(build_foreign_presence_probe("")).await?);
    let official = parse_legacy_mtproxy_probe(&io.run(build_legacy_mtproxy_probe("")).await?);
    if foreign_install_blocked(files || official.present, ours, false) {
        return Err("MTPROTO_FOREIGN_PRESENT".into());
    }
    let vpn_port = main_listen_port(&probe.vpn_toml).unwrap_or(WEB_PORT);
    let judge = |port: u16| {
        validate_mtproto_port(port, wanted.ssh_port, vpn_port)?;
        if probe.busy_ports.contains(&port) {
            return Err(format!("MTPROTO_PORT_BUSY|{port}"));
        }
        Ok(port)
    };
    let port = judge(wanted.port.unwrap_or(PORT_FIRST)).or_else(|refused| {
        // Without MTProto nobody sees the port, so any free one will do.
        (PORT_FIRST..=PORT_LAST)
            .find(|port| !wanted.kinds.mtproto && judge(*port).is_ok())
            .ok_or(refused)
    })?;
    Ok(NewProxy {
        port,
        mtproto: wanted.kinds.mtproto,
        tls_domain: wanted.tls_domain.clone(),
    })
}

async fn settings(io: &dyn Scripts, wanted: &Wanted) -> Result<(), String> {
    let change = plan_kinds(&read(io).await?, wanted.kinds, &wanted.ssh_host)?;
    let door = if wanted.kinds.mtproto {
        build_telemt_firewall_open("", change.port())
    } else {
        build_ufw_delete_by_number("", change.port(), wanted.ssh_port)
    };
    parse_kinds_change(&io.run(build_kinds_change(&change, &door)).await?)
}

/// The new proxy goes again. What the user gets to read is why, unless the server is not as it was.
async fn take_back(io: &dyn ProxyIo, code: String) -> String {
    let removed = io.put(Part::Remove).await.is_ok();
    let out_of_reach = code == "WEB_CONNECTION_LOST" || code.starts_with("SSH_");
    if code == ROLLBACK_FAILED || (removed && code == CANCELLED) || (!removed && out_of_reach) {
        return code;
    }
    if !removed {
        return ROLLBACK_FAILED.into();
    }
    let head = code.split('|').next().unwrap_or(&code);
    format!("{head}|restored")
}

async fn view(io: &dyn Scripts) -> WebView {
    let Ok(probe) = read(io).await else {
        return WebView::unread();
    };
    probe.view(certificate(io, &probe).await.unwrap_or(CertProbe::Unknown))
}

// ── Over SSH ────────────────────────────────────────────────────────────────────────────

const CODES: SessionCodes = SessionCodes {
    no_root: "WEB_NO_ROOT",
    connection_lost: "WEB_CONNECTION_LOST",
};

struct OneSession<'a> {
    handle: &'a client::Handle<SshHandler>,
    sudo: &'a str,
}

impl Scripts for OneSession<'_> {
    fn run<'a>(&'a self, script: String) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let command = as_root(self.sudo, &wrap(&script));
            Ok(exec_command_quiet(self.handle, &command).await?.0)
        })
    }
}

/// WEB as the window shows it. A server that gives no answer is no error of the whole status.
pub(crate) async fn web_status(handle: &client::Handle<SshHandler>, sudo: &str) -> WebView {
    view(&OneSession { handle, sudo }).await
}

struct SshIo {
    session: RootSession,
    cancel: Arc<AtomicBool>,
}

impl Scripts for SshIo {
    fn run<'a>(&'a self, script: String) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { self.session.run(&script).await })
    }
}

/// The steps inside of a part are not the steps of this window.
struct Unseen;

impl CamouflageProgress for Unseen {
    fn step(&self, _: &str, _: &str) {}
}

impl ProxyIo for SshIo {
    fn put<'a>(&'a self, part: Part) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let session = &self.session;
            let (app, params, sudo) = (&session.app, &session.params, session.sudo);
            match part {
                Part::Settle => settle_interrupted_change(&*session.connected().await?, sudo).await,
                // Both restart the VPN, and this session may run through it.
                Part::Program => {
                    session.hang_up().await;
                    put_own_program(app, params.clone()).await
                }
                Part::Site => {
                    let handle = session.connected().await?;
                    let put =
                        camouflage_enable_inner(app, &handle, params, sudo, &Unseen, false).await;
                    drop(handle);
                    session.hang_up().await;
                    put.map(|_| ())
                }
                Part::Install(proxy) => {
                    let options = InstallOptions {
                        tls_domain: proxy.tls_domain,
                        loopback_only: !proxy.mtproto,
                        in_chain: true,
                        ..InstallOptions::default()
                    };
                    let cancel = self.cancel.clone();
                    run_telemt_install(app, params.clone(), proxy.port, options, cancel)
                        .await
                        .map(|_| ())
                }
                Part::Update => mtproto_upgrade(app, params.clone()).await.map(|_| ()),
                Part::Remove => mtproto_uninstall(app, params.clone()).await,
            }
        })
    }
}

/// Install the proxy with these kinds, or give an installed one these kinds. The window hears the
/// steps as `telegram-proxy-step` events and reads the status when the run is over, however it
/// ended: a step that was finished stays.
pub(crate) async fn telegram_proxy_set(
    app: &tauri::AppHandle,
    params: SshParams,
    kinds: Kinds,
    port: Option<u16>,
    tls_domain: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let _proxy = acquire_proxy_lock(&params.host, params.port)?;
    let _site = acquire_site_lock(&params.host, params.port).map_err(|_| "WEB_BUSY")?;
    let _cancel_flag = CancelFlagGuard::take(cancel.clone());
    let progress = WindowSteps {
        app: app.clone(),
        event: "telegram-proxy-step",
        cancel: PanelCancel::watching(cancel.clone()),
    };
    let wanted = Wanted {
        kinds,
        port,
        tls_domain,
        ssh_host: params.host.clone(),
        ssh_port: params.port,
    };
    let session = RootSession::open(app, params, CODES).await?;
    set_kinds(&SshIo { session, cancel }, &progress, &wanted).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::endpoint_release::OWN_VERSION;
    use crate::ssh::server::root_script::{b64, unb64, END_TOKEN};
    use crate::ssh::server::server_camouflage::{
        render_camouflage_state, render_nginx_conf, Mode, SeenSteps as Steps, SiteConf,
    };
    use crate::ssh::server::server_mtproto::{parse_telemt_toml_minimal, render_telemt_toml};
    use crate::ssh::server::server_mtproto_fix::{render_mtproto_state, FixState};
    use std::sync::Mutex;

    const SECRET: &str = "000102030405060708090a0b0c0d0e0f";
    const MTPROTO: Kinds = Kinds {
        mtproto: true,
        web: false,
    };
    const WEB: Kinds = Kinds {
        mtproto: false,
        web: true,
    };
    const BOTH: Kinds = Kinds {
        mtproto: true,
        web: true,
    };

    #[derive(Clone, Debug, PartialEq)]
    struct State {
        machine: &'static str,
        program: String,
        vpn_runs: bool,
        vpn_port: u16,
        host: &'static str,
        /// How curl ends when it asks the server for its own page.
        cert: u8,
        site: bool,
        proxy: Option<String>,
        ours: bool,
        telemt: &'static str,
        /// The official MTProxy is there.
        official: bool,
        ports: &'static str,
        location: Option<String>,
        decoy: Option<String>,
        open: bool,
    }

    /// A server set up by 3.3.0: a real domain, the official program, neither site nor proxy.
    fn bare() -> State {
        State {
            machine: "x86_64",
            program: "1.3.1".into(),
            vpn_runs: true,
            vpn_port: 443,
            host: "main.example.com",
            cert: 0,
            site: false,
            proxy: None,
            ours: false,
            telemt: TELEMT_PIN_VERSION,
            official: false,
            ports: "22 443",
            location: None,
            decoy: None,
            open: false,
        }
    }

    /// The same server with an MTProto proxy from the app.
    fn with_proxy() -> State {
        State {
            proxy: Some(render_telemt_toml(9443, SECRET, "main.example.com")),
            ours: true,
            open: true,
            ..bare()
        }
    }

    impl State {
        fn kinds(&self) -> Kinds {
            read_kinds(self.proxy.as_deref().unwrap()).0
        }

        /// What the script that looks at the server prints.
        fn seen(&self) -> String {
            let mut out = String::from("STATE_BEGIN\n");
            if self.site {
                out += &render_camouflage_state(Mode::Builtin, 7, true, false);
            }
            out += "STATE_END\n";
            out += &format!("HOSTNAME={}\nVPN_BEGIN\n", self.host);
            let mut vpn = format!("listen_address = \"[::]:{}\"\n", self.vpn_port);
            if self.site {
                vpn +=
                    "\n[reverse_proxy]\nserver_address = \"127.0.0.1:8080\"\npath_mask = \"/\"\n";
            }
            out += &format!("{vpn}VPN_END\nMACHINE={}\n", self.machine);
            out += &format!("PROGRAM=trusttunnel_endpoint {}\n", self.program);
            for (yes, token) in [
                (self.ours, "PROXY_IS_OURS"),
                (self.proxy.is_some(), "PROXY_RUNS"),
                (self.vpn_runs, "VPN_RUNS"),
            ] {
                if yes {
                    out += &format!("{token}\n");
                }
            }
            let hosts = format!("[[main_hosts]]\nhostname = \"{}\"\ncert_chain_path = \"/etc/letsencrypt/live/x/fullchain.pem\"\nprivate_key_path = \"/etc/letsencrypt/live/x/privkey.pem\"\n", self.host);
            let site = render_nginx_conf(&SiteConf::Custom, 8080);
            for (key, text) in [
                ("PROXY", self.proxy.as_deref()),
                ("HOSTS", Some(hosts.as_str())),
                ("VPN", Some(vpn.as_str())),
                ("SITE", self.site.then_some(site.as_str())),
                ("LOCATION", self.location.as_deref()),
                ("DECOY", self.decoy.as_deref()),
            ] {
                if let Some(text) = text {
                    out += &format!("{key}={}\n", b64(text));
                }
            }
            out + &format!("SRC4=10.0.0.5\nPORTS={}", self.ports)
        }
    }

    /// A pretended server: it answers by the kind of script and remembers what was done.
    struct Server {
        now: Mutex<State>,
        log: Mutex<Vec<String>>,
        /// What goes wrong, and how. An answer of a script is a token, everything else an error.
        broken: Vec<(&'static str, &'static str)>,
    }

    impl Server {
        fn new(now: State) -> Self {
            Self {
                now: Mutex::new(now),
                log: Mutex::new(Vec::new()),
                broken: Vec::new(),
            }
        }

        fn breaking(now: State, broken: &[(&'static str, &'static str)]) -> Self {
            Self {
                broken: broken.to_vec(),
                ..Self::new(now)
            }
        }

        fn now(&self) -> State {
            self.now.lock().unwrap().clone()
        }

        /// The log without the scripts that only read.
        fn done(&self) -> Vec<String> {
            const READS: [&str; 5] = ["look", "certificate", "foreign", "official", "version"];
            let log = self.log.lock().unwrap();
            log.iter()
                .filter(|kind| !READS.contains(&kind.as_str()))
                .cloned()
                .collect()
        }

        fn fault(&self, kind: &str) -> Option<&'static str> {
            self.log.lock().unwrap().push(kind.to_string());
            let fault = self.broken.iter().find(|(broken, _)| *broken == kind);
            fault.map(|(_, answer)| *answer)
        }

        fn answer(&self, script: &str) -> Result<String, String> {
            let kind = [
                ("KINDS_APPLIED", "settings"),
                ("MACHINE=", "look"),
                ("CURL_EXIT", "certificate"),
                ("BIN_PRESENT", "foreign"),
                ("LEGACY_BIN", "official"),
                ("FIXUNIT_ENABLED", "version"),
            ]
            .into_iter()
            .find_map(|(word, kind)| script.contains(word).then_some(kind))
            .unwrap_or_else(|| panic!("a script nobody knows: {script}"));
            let fault = self.fault(kind);
            let mut now = self.now.lock().unwrap();
            let body = match (kind, fault) {
                (_, Some(token)) if token.starts_with("KINDS_") => token.to_string(),
                (_, Some(error)) => return Err(error.into()),
                ("look", _) => now.seen(),
                ("certificate", _) => format!("CURL_EXIT={}", now.cert),
                ("foreign", _) => format!(
                    "{}\nMARKER_{}",
                    now.proxy.as_ref().map_or("BIN_ABSENT", |_| "BIN_PRESENT"),
                    if now.ours { "PRESENT" } else { "ABSENT" }
                ),
                ("official", _) => format!("LEGACY_BIN {}", u8::from(now.official)),
                ("version", _) => format!(
                    "MARKER_PRESENT\nSTATE_BEGIN\n{}STATE_END",
                    render_mtproto_state(now.telemt, &FixState::On)
                ),
                ("settings", _) => {
                    let written = |file: &str| {
                        let line = script.lines().find(|l| l.trim().starts_with(file))?;
                        unb64(line.split('\'').nth(1)?)
                    };
                    now.proxy = written("put \"$F\" ");
                    now.location = written("put \"$L\" ");
                    now.decoy = written("put \"$D\" ");
                    now.open = script.contains("ufw allow");
                    assert_ne!(now.open, script.contains("ufw --force delete"));
                    "KINDS_APPLIED".into()
                }
                _ => unreachable!(),
            };
            Ok(format!("{body}\n{END_TOKEN}\n"))
        }
    }

    impl Scripts for Server {
        fn run<'a>(&'a self, script: String) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move { self.answer(&script) })
        }
    }

    impl ProxyIo for Server {
        fn put<'a>(&'a self, part: Part) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let kind = match &part {
                    Part::Settle => "settle".to_string(),
                    Part::Program => "program".into(),
                    Part::Site => "site".into(),
                    Part::Install(proxy) => {
                        format!("install {} {}", proxy.port, proxy.mtproto)
                    }
                    Part::Update => "update".into(),
                    Part::Remove => "remove".into(),
                };
                let fault = self.fault(&kind);
                if let Some(code) = fault {
                    return Err(code.into());
                }
                let mut now = self.now.lock().unwrap();
                match part {
                    Part::Settle => {}
                    Part::Program => now.program = OWN_VERSION.into(),
                    Part::Site => now.site = true,
                    Part::Install(proxy) => {
                        let text = render_telemt_toml(proxy.port, SECRET, "main.example.com");
                        now.proxy = Some(apply_kinds(&text, proxy.mtproto, None).unwrap());
                        now.ours = true;
                        now.open = proxy.mtproto;
                    }
                    Part::Update => now.telemt = TELEMT_PIN_VERSION,
                    Part::Remove => {
                        now.proxy = None;
                        now.ours = false;
                        now.open = false;
                        now.location = None;
                        now.decoy = None;
                    }
                }
                Ok(())
            })
        }
    }

    fn wanted(kinds: Kinds) -> Wanted {
        Wanted {
            kinds,
            port: None,
            tls_domain: None,
            ssh_host: "203.0.113.10".into(),
            ssh_port: 22,
        }
    }

    async fn set(server: &Server, kinds: Kinds) -> Result<(), String> {
        set_kinds(server, &Steps::default(), &wanted(kinds)).await
    }

    fn works(state: &State) -> bool {
        let server = Server::new(state.clone());
        let answer = server.answer("MACHINE=").unwrap();
        parse_web_probe(&answer)
            .unwrap()
            .view(CertProbe::Unknown)
            .on
    }

    #[tokio::test]
    async fn the_window_sees_what_stands_in_the_way_of_web() {
        let asked = |server: &Server| {
            let log = server.log.lock().unwrap();
            log.iter().any(|kind| kind == "certificate")
        };
        let server = Server::new(bare());
        let seen = view(&server).await;
        assert_eq!((seen.on, seen.block), (false, None));
        assert_eq!(seen.needs, ["program", "site"]);
        assert!(asked(&server));

        let server = Server::new(State { cert: 60, ..bare() });
        assert_eq!(view(&server).await.block, Some("no_domain"));

        // The answer about the certificate changes nothing here, so nobody asks for it.
        let stopped = State {
            vpn_runs: false,
            ..bare()
        };
        let works = Server::new(with_proxy());
        assert_eq!(set(&works, BOTH).await, Ok(()));
        for (state, on) in [(stopped, false), (works.now(), true)] {
            let server = Server::new(state);
            assert_eq!(view(&server).await.on, on);
            assert!(!asked(&server));
        }

        for broken in ["look", "certificate"] {
            let server = Server::breaking(bare(), &[(broken, "SSH_CHANNEL_FAILED")]);
            let seen = view(&server).await;
            let expected = (broken == "look").then_some("unread");
            assert_eq!((seen.on, seen.block), (false, expected), "{broken}");
        }
    }

    #[test]
    fn both_locks_are_held_before_anything_begins() {
        let source = include_str!("server_web_proxy_flow.rs").replace("\r\n", "\n");
        let body = source
            .split(concat!("async fn ", "telegram_proxy_set("))
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap();
        let places: Vec<usize> = [
            "acquire_proxy_lock(",
            "acquire_site_lock(",
            "CancelFlagGuard::take(",
            "RootSession::open(",
        ]
        .iter()
        .map(|word| body.find(word).expect(word))
        .collect();
        assert!(places.is_sorted(), "{body}");
    }

    #[tokio::test]
    async fn web_comes_to_a_proxy_that_is_there() {
        let server = Server::new(State {
            telemt: "3.4.9",
            ..with_proxy()
        });
        let steps = Steps::default();
        let result = set_kinds(&server, &steps, &wanted(BOTH)).await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            server.done(),
            ["settle", "program", "site", "update", "settings"]
        );
        assert_eq!(
            steps.seen.lock().unwrap().join(" "),
            "check:running check:done program:running program:done site:running site:done proxy:running proxy:done settings:running settings:done"
        );
        let now = server.now();
        assert_eq!(now.kinds(), BOTH);
        assert!(works(&now) && now.open);
        let old = with_proxy().proxy.unwrap();
        assert_eq!(
            parse_telemt_toml_minimal(now.proxy.as_deref().unwrap()),
            parse_telemt_toml_minimal(&old),
            "the port and the key stay"
        );
    }

    #[tokio::test]
    async fn the_kinds_change_from_every_state_to_every_other() {
        for first in [MTPROTO, WEB, BOTH] {
            for second in [MTPROTO, WEB, BOTH] {
                let server = Server::new(with_proxy());
                assert_eq!(set(&server, first).await, Ok(()));
                let path = read_kinds(server.now().proxy.as_deref().unwrap()).1;
                server.log.lock().unwrap().clear();
                assert_eq!(set(&server, second).await, Ok(()));
                let now = server.now();
                assert_eq!(now.kinds(), second, "{first:?} to {second:?}");
                assert_eq!(works(&now), second.web);
                assert_eq!(now.open, second.mtproto);
                if first.web {
                    // The program and the site are there, and the path is the one people have.
                    assert_eq!(server.done(), ["settle", "settings"]);
                    assert_eq!(read_kinds(now.proxy.as_deref().unwrap()).1, path);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_new_proxy_starts_with_the_kinds_that_were_chosen() {
        for (kinds, install) in [
            (MTPROTO, "install 8443 true"),
            (WEB, "install 8443 false"),
            (BOTH, "install 8443 true"),
        ] {
            let server = Server::new(bare());
            assert_eq!(set(&server, kinds).await, Ok(()));
            let mut done = Vec::new();
            if kinds.web {
                done.extend(["program", "site"]);
            }
            done.push(install);
            if kinds.web {
                done.push("settings");
            }
            assert_eq!(server.done(), done);
            let now = server.now();
            assert_eq!(now.kinds(), kinds);
            assert_eq!((works(&now), now.open), (kinds.web, kinds.mtproto));
        }
    }

    #[tokio::test]
    async fn the_port_of_a_new_proxy_is_checked_before_anything_is_installed() {
        let with = |port: Option<u16>, kinds: Kinds, ports: &'static str| async move {
            let server = Server::new(State {
                ports,
                vpn_port: 443,
                ..bare()
            });
            let wanted = Wanted {
                port,
                ssh_port: 8445,
                ..wanted(kinds)
            };
            let result = set_kinds(&server, &Steps::default(), &wanted).await;
            (result, server.done())
        };
        for (port, ports, code) in [
            (9000, "22 9000", "MTPROTO_PORT_BUSY|9000"),
            (8445, "22", "MTPROTO_PORT_RESERVED|8445"),
            (443, "22", "MTPROTO_PORT_RESERVED|443"),
        ] {
            let refused = with(Some(port), BOTH, ports).await;
            assert_eq!(refused, (Err(code.into()), Vec::new()));
        }
        let (result, done) = with(Some(9000), BOTH, "22").await;
        assert_eq!((result, done[2].as_str()), (Ok(()), "install 9000 true"));
        // Nobody sees the port of a proxy with WEB alone: the next free one will do.
        let (result, done) = with(None, WEB, "22 8443 8444").await;
        assert_eq!((result, done[2].as_str()), (Ok(()), "install 8446 false"));
        let full: String = (PORT_FIRST..=PORT_LAST).map(|p| format!("{p} ")).collect();
        let refused = with(None, WEB, full.leak()).await;
        assert_eq!(refused, (Err("MTPROTO_PORT_BUSY|8443".into()), Vec::new()));
    }

    #[tokio::test]
    async fn what_speaks_against_web_is_said_before_anything_changes() {
        let refused = |change: fn(&mut State)| async move {
            let mut codes = Vec::new();
            for mut state in [bare(), with_proxy()] {
                change(&mut state);
                let server = Server::new(state.clone());
                codes.push(set(&server, BOTH).await.unwrap_err());
                assert_eq!(server.done(), Vec::<String>::new());
                assert_eq!(server.now(), state);
            }
            assert_eq!(codes[0], codes[1]);
            codes.remove(0)
        };
        assert_eq!(
            refused(|s| s.host = "trusttunnel.local").await,
            "WEB_NO_DOMAIN"
        );
        assert_eq!(refused(|s| s.cert = 60).await, "WEB_NO_DOMAIN");
        assert_eq!(refused(|s| s.vpn_runs = false).await, "WEB_VPN_STOPPED");
        assert_eq!(refused(|s| s.vpn_port = 8444).await, "WEB_PORT");
        assert_eq!(refused(|s| s.machine = "aarch64").await, "WEB_PROCESSOR");
        // Without the VPN nothing proves a change, also when WEB is there already and only MTProto
        // is switched. Giving WEB up needs no proof.
        let server = Server::new(with_proxy());
        assert_eq!(set(&server, BOTH).await, Ok(()));
        server.now.lock().unwrap().vpn_runs = false;
        server.log.lock().unwrap().clear();
        assert_eq!(set(&server, WEB).await, Err("WEB_VPN_STOPPED".into()));
        assert_eq!(server.done(), Vec::<String>::new());
        assert_eq!(set(&server, MTPROTO).await, Ok(()));
        // None of it matters for MTProto.
        let server = Server::new(State {
            host: "trusttunnel.local",
            vpn_port: 8444,
            machine: "aarch64",
            ..bare()
        });
        assert_eq!(set(&server, MTPROTO).await, Ok(()));
        // A WEB proxy that lost its domain can still be switched off.
        let server = Server::new(with_proxy());
        assert_eq!(set(&server, BOTH).await, Ok(()));
        server.now.lock().unwrap().host = "trusttunnel.local";
        assert_eq!(set(&server, MTPROTO).await, Ok(()));
        assert_eq!(server.now().kinds(), MTPROTO);
    }

    #[tokio::test]
    async fn a_proxy_of_somebody_else_and_an_empty_choice_are_refused() {
        let foreign = State {
            ours: false,
            ..with_proxy()
        };
        let official = State {
            official: true,
            ..bare()
        };
        for state in [foreign, official] {
            for kinds in [MTPROTO, WEB, BOTH] {
                let server = Server::new(state.clone());
                assert_eq!(
                    set(&server, kinds).await,
                    Err("MTPROTO_FOREIGN_PRESENT".into())
                );
                assert_eq!(server.done(), Vec::<String>::new());
            }
        }
        let server = Server::new(with_proxy());
        let nothing = Kinds {
            mtproto: false,
            web: false,
        };
        assert_eq!(set(&server, nothing).await, Err("WEB_NOTHING_LEFT".into()));
        let unreadable = State {
            proxy: Some("[server".into()),
            ..with_proxy()
        };
        let broken = Server::new(unreadable);
        assert_eq!(set(&broken, BOTH).await, Err(CONFIG_ERROR.into()));
        let bad_domain = Wanted {
            tls_domain: Some("a b; reboot".into()),
            ..wanted(BOTH)
        };
        assert!(set_kinds(&server, &Steps::default(), &bad_domain)
            .await
            .is_err());
        assert!(server.log.lock().unwrap().is_empty());
        assert_eq!(broken.done(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_error_of_a_part_names_the_part_and_ends_the_run() {
        for (part, error, code, last) in [
            ("look", "WEB_NO_ROOT", "WEB_NO_ROOT", None),
            (
                "settle",
                "MTPROTO_SWAP_RESTORE_FAILED|leftover",
                "MTPROTO_SWAP_RESTORE_FAILED|leftover",
                Some("settle"),
            ),
            (
                "program",
                "UPDATE_ROLLED_BACK",
                "WEB_PROGRAM|UPDATE_ROLLED_BACK",
                Some("program"),
            ),
            (
                "site",
                "CAMOUFLAGE_DISK_LOW",
                "WEB_SITE|CAMOUFLAGE_DISK_LOW",
                Some("site"),
            ),
            (
                "update",
                "MTPROTO_UPGRADE_FAILED|download",
                "MTPROTO_UPGRADE_FAILED|download",
                Some("update"),
            ),
            (
                "settings",
                "KINDS_RESTORED=check",
                "WEB_CHECK_FAILED|restored",
                Some("settings"),
            ),
        ] {
            let before = State {
                telemt: "3.4.9",
                ..with_proxy()
            };
            let server = Server::breaking(before.clone(), &[(part, error)]);
            assert_eq!(set(&server, BOTH).await, Err(code.into()), "{part}");
            assert_eq!(server.done().last().map(String::as_str), last, "{part}");
            let now = server.now();
            assert_eq!((now.proxy, now.open), (before.proxy, before.open), "{part}");
        }
    }

    #[tokio::test]
    async fn a_new_proxy_nobody_asked_for_goes_again() {
        for (settings, remove, code) in [
            ("KINDS_RESTORED=check", None, "WEB_CHECK_FAILED|restored"),
            ("KINDS_BUSY", None, "WEB_BUSY|restored"),
            ("KINDS_RESTORE_FAILED", None, "WEB_ROLLBACK_FAILED"),
            (
                "KINDS_RESTORED=start",
                Some("SSH_TIMEOUT"),
                "WEB_ROLLBACK_FAILED",
            ),
            (
                "WEB_CONNECTION_LOST",
                Some("SSH_TIMEOUT"),
                "WEB_CONNECTION_LOST",
            ),
        ] {
            let mut broken = vec![("settings", settings)];
            broken.extend(remove.map(|error| ("remove", error)));
            let server = Server::breaking(bare(), &broken);
            assert_eq!(set(&server, WEB).await, Err(code.into()));
            assert_eq!(server.done().last().unwrap(), "remove");
            assert_eq!(server.now().proxy.is_none(), remove.is_none());
            // The program and the site stay.
            assert!(server.now().site);
        }
        // MTProto was asked for too, and it works.
        let server = Server::breaking(bare(), &[("settings", "KINDS_RESTORED=check")]);
        assert_eq!(
            set(&server, BOTH).await,
            Err("WEB_CHECK_FAILED|restored".into())
        );
        assert_eq!(server.now().kinds(), MTPROTO);
        assert!(server.now().open);
        // An install that failed has cleaned up behind itself.
        let server = Server::breaking(bare(), &[("install 8443 false", "TELEMT_START_FAILED")]);
        assert_eq!(set(&server, WEB).await, Err("TELEMT_START_FAILED".into()));
        assert_eq!(server.done().last().unwrap(), "install 8443 false");
    }

    #[tokio::test]
    async fn a_cancel_is_heard_before_every_step() {
        for (after, last) in [
            (STEP_CHECK, "settle"),
            (STEP_PROGRAM, "program"),
            (STEP_SITE, "site"),
            (STEP_PROXY, "update"),
        ] {
            let before = State {
                telemt: "3.4.9",
                ..with_proxy()
            };
            let server = Server::new(before.clone());
            let steps = Steps {
                cancel_after: Some(after),
                ..Steps::default()
            };
            let result = set_kinds(&server, &steps, &wanted(BOTH)).await;
            assert_eq!(result, Err(CANCELLED.into()), "{after}");
            assert_eq!(server.done().last().unwrap(), last);
            assert_eq!(server.now().proxy, before.proxy);
        }
        // The new proxy goes too, also when MTProto was asked for.
        for kinds in [WEB, BOTH] {
            let server = Server::new(bare());
            let steps = Steps {
                cancel_after: Some(STEP_PROXY),
                ..Steps::default()
            };
            let result = set_kinds(&server, &steps, &wanted(kinds)).await;
            assert_eq!(result, Err(CANCELLED.into()));
            assert_eq!(server.done().last().unwrap(), "remove");
            assert_eq!(server.now().proxy, None);
        }
    }

    #[tokio::test]
    async fn a_proxy_is_updated_only_for_web_and_never_taken_back() {
        for (telemt, kinds, updated) in [
            ("3.4.9", BOTH, true),
            ("unknown", BOTH, true),
            (TELEMT_PIN_VERSION, BOTH, false),
            ("99.0.0", BOTH, false),
            ("3.4.9", MTPROTO, false),
        ] {
            let server = Server::new(State {
                telemt,
                ..with_proxy()
            });
            assert_eq!(set(&server, kinds).await, Ok(()));
            let done = server.done();
            assert_eq!(done.contains(&"update".into()), updated, "{telemt}");
        }
    }
}
