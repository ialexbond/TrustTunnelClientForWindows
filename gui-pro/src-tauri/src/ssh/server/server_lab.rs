//! The functions of the server panel against a real server. Their scripts have tests of their own;
//! here systemd, ufw, fail2ban and the endpoint answer. The server is the container of
//! `lab_install_update_and_back` (`scripts/server-lab/up.sh server`), as that test leaves it. The
//! app reaches it through a forwarded port: it dials 2243, and SSH listens on 22.

use super::super::*;
use super::list_user_advanced;
use super::server_camouflage::{
    camouflage_disable, camouflage_disable_inner, camouflage_enable, camouflage_enable_inner,
    camouflage_get_status, CamouflageProgress, CamouflageStatus, STATUS_DONE, STEP_CONNECT_SITE,
};
use super::server_install::{build_uninstall_script, AddonOwnership};
use russh::client;

const DIALLED: u16 = 2243;

/// Runs `script` in the lab server past the app.
pub(super) fn inside(script: &str) -> String {
    let out = std::process::Command::new("docker")
        .args(["exec", "tt-lab-server", "bash", "-c", script])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// An app without a window: the progress events have nobody to go to.
fn app() -> tauri::App {
    let mut context = crate::context();
    context.config_mut().app.windows.clear();
    let builder = tauri::Builder::default().any_thread();
    builder.build(context).unwrap()
}

/// A connection that has not signed in yet.
async fn knock() -> client::Handle<SshHandler> {
    let folder = std::env::temp_dir().join(format!("tt_lab_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&folder).unwrap();
    let pins = folder.join("pins.json");
    std::fs::write(&pins, "{}").unwrap();
    let handler = SshHandler {
        host_key: "lab".into(),
        window: None,
        answer_limit: CONNECT_LIMITS.answer,
        first_use: Arc::default(),
        unknown_key: UnknownKeyPolicy::AcceptForTest,
        known_hosts_file: pins,
        known_hosts_unreadable: Arc::default(),
        host_key_changed: Arc::default(),
        verified_fingerprint: Arc::default(),
    };
    let connect = client::connect(Arc::default(), ("127.0.0.1", DIALLED), handler);
    let handle = tokio::time::timeout(Duration::from_secs(10), connect).await;
    let handle = handle.expect("SSH does not answer").unwrap();
    std::fs::remove_dir_all(folder).ok();
    handle
}

async fn sign_in(user: &str) -> client::Handle<SshHandler> {
    let mut handle = knock().await;
    let answer = handle.authenticate_password(user, "labpass").await.unwrap();
    assert!(matches!(answer, client::AuthResult::Success), "{user}");
    handle
}

/// The process of the endpoint, once it listens.
fn process() -> String {
    inside(
        "sleep 1; for i in $(seq 40); do ss -tlnH 'sport = :443' | grep -q . && break; sleep 0.25; done
         systemctl is-active -q trusttunnel && systemctl show -p MainPID --value trusttunnel",
    )
}

/// The name of the lab server. No authority signs for `main.test`, so a server with a certificate of
/// the lab's authority has another one.
fn domain() -> String {
    std::env::var("TT_LAB_DOMAIN").unwrap_or("main.test".into())
}

/// 200: the endpoint lets the user out, 407: it does not know them.
fn asks_as(name: &str, password: &str) -> String {
    let domain = domain();
    inside(&format!("own=/opt/trusttunnel/certs/cert.pem
        curl -s -p -m 20 -o /dev/null -w '%{{http_connect}}' --proxy https://{domain}:443 --proxy-user {name}:{password} $([ -f $own ] && echo --proxy-cacert $own) http://example.com/"))
}

fn rules() -> String {
    inside("cat /opt/trusttunnel/rules.toml")
}

fn new_user(name: &str, custom_sni: Option<&str>) -> AddUserRequest {
    AddUserRequest {
        vpn_username: name.into(),
        vpn_password: "first-pass".into(),
        anti_dpi: false,
        prefix_length: None,
        prefix_percent: None,
        cidr: None,
        custom_sni: custom_sni.map(Into::into),
        name: None,
        upstream_protocol: None,
        skip_verification: false,
        pin_certificate_der: None,
        dns_upstreams: vec![],
    }
}

async fn users(app: &tauri::AppHandle, ssh: &client::Handle<SshHandler>) {
    let lab = || "lab".to_string();
    let first = process();
    // The rules stay as they are: nobody is cut off.
    let same = server_update_user_config(app, ssh, lab(), None, false, false).await;
    assert_eq!(same, Ok(UserRule::default()));
    assert_eq!(process(), first);

    let range = Some("203.0.113.0/24".to_string());
    let marked = server_update_user_config(app, ssh, lab(), range, true, false).await;
    let marked = marked.unwrap();
    assert!(marked.client_random_prefix.is_some() && marked.cidr.is_some());
    let second = process();
    assert_ne!(second, first);
    let read = server_get_user_config(app, ssh, lab()).await;
    assert_eq!(read, Ok(Some(marked)));
    assert!(rules().contains("203.0.113.0/24"));
    // This client sends no mark.
    assert_eq!(asks_as("lab", "lab-pass"), "200");

    let plain = server_update_user_config(app, ssh, lab(), None, false, false).await;
    assert_eq!(plain, Ok(UserRule::default()));
    assert_ne!(process(), second);
    assert!(!rules().contains("203.0.113.0/24"), "{}", rules());

    let link = server_add_user_advanced(app, ssh, new_user("second", None)).await;
    assert!(
        link.as_ref().is_ok_and(|l| l.starts_with("tt://")),
        "{link:?}"
    );
    process();
    assert_eq!(asks_as("second", "first-pass"), "200");
    // A name that the endpoint does not serve takes the new user back.
    let refused = server_add_user_advanced(app, ssh, new_user("third", Some("other.test"))).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.starts_with("ADD_USER_ROLLED_BACK|")),
        "{refused:?}"
    );
    process();
    assert_eq!(asks_as("third", "first-pass"), "407");

    let changed = server_rotate_user_password(app, ssh, "second".into(), "next-pass".into()).await;
    assert_eq!(changed, Ok(()));
    process();
    assert_eq!(asks_as("second", "first-pass"), "407");
    assert_eq!(asks_as("second", "next-pass"), "200");
    assert_eq!(server_remove_user(app, ssh, "second".into()).await, Ok(()));
    process();
    assert_eq!(asks_as("second", "next-pass"), "407");
    let last = server_remove_user(app, ssh, lab()).await;
    assert_eq!(last, Err("SSH_DELETE_USER_FAILED".into()));
    assert_eq!(asks_as("lab", "lab-pass"), "200");
}

/// The number of the first rule for `to` in the running firewall.
fn number_of(to: &str) -> u32 {
    let line = inside(&format!(
        "ufw status numbered | grep -F '] {to} ' | head -1"
    ));
    let number = line.trim_start_matches('[').split(']').next().unwrap();
    number.trim().parse().unwrap_or_else(|_| panic!("{line}"))
}

async fn firewall(app: &tauri::AppHandle, ssh: &client::Handle<SshHandler>, user: &str) {
    inside("ufw --force reset; systemctl stop lab-tcp lab-udp; systemctl reset-failed
        systemd-run --unit=lab-tcp python3 -m http.server 9000
        systemd-run --unit=lab-udp python3 -c 'import socket, time; s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind((\"0.0.0.0\", 9987)); time.sleep(9999)'
        sleep 1");
    assert_eq!(install_firewall(app, ssh, DIALLED, true).await, Ok(()));
    let status = get_security_status(app, ssh, DIALLED).await.unwrap();
    assert!(status.firewall.active);
    assert_eq!(status.firewall.default_in, "deny");
    assert_eq!(status.firewall.current_ssh_port, 22);
    let rules = status.firewall.rules;
    let kept = rules.iter().filter(|rule| rule.keeps_ssh);
    let kept: Vec<&str> = kept.map(|rule| rule.to.as_str()).collect();
    assert_eq!(kept, ["22/tcp", "2243/tcp"]);
    let open: Vec<String> = rules.into_iter().map(|rule| rule.to).collect();
    for port in [
        "22/tcp", "443/tcp", "443/udp", "80/tcp", "9000/tcp", "9987/udp",
    ] {
        assert!(open.iter().any(|to| to == port), "{port}: {open:?}");
    }
    sign_in(user).await;

    let own = firewall_delete_rule(app, ssh, number_of("22/tcp"), DIALLED).await;
    assert_eq!(own, Err("SECURITY_UFW_REFUSE_DELETE_SSH".into()));
    // The administrator lets his own address in and nobody else: SSH stands on that rule.
    let open_ssh = "for p in 22 2243; do ufw allow $p/tcp comment 'SSH (TrustTunnel)'; done";
    inside("ufw allow from 203.0.113.5; ufw delete allow 22/tcp; ufw delete allow 2243/tcp");
    let own = firewall_delete_rule(app, ssh, number_of("Anywhere"), DIALLED).await;
    assert_eq!(own, Err("SECURITY_UFW_REFUSE_DELETE_SSH".into()));
    inside(open_ssh);
    let deleted = firewall_delete_rule(app, ssh, number_of("Anywhere"), DIALLED).await;
    assert_eq!(deleted, Ok(()));
    let rule = NewFirewallRule {
        port: "8088".into(),
        proto: "tcp".into(),
        action: "deny".into(),
        from: String::new(),
        comment: "lab".into(),
    };
    assert_eq!(firewall_add_rule(app, ssh, rule).await, Ok(()));
    let number = number_of("8088/tcp");
    let deleted = firewall_delete_rule(app, ssh, number, DIALLED).await;
    assert_eq!(deleted, Ok(()));
    assert_eq!(inside("ufw status | grep 8088"), "");

    assert_eq!(stop_firewall(app, ssh).await, Ok(()));
    assert_eq!(inside("ufw status"), "Status: inactive");
    inside("ufw insert 1 deny 22");
    let refused = start_firewall(app, ssh, DIALLED).await;
    assert_eq!(refused, Err("SECURITY_UFW_SSH_REFUSED".into()));
    assert_eq!(inside("ufw status"), "Status: inactive");
    inside("ufw --force delete deny 22");
    assert_eq!(start_firewall(app, ssh, DIALLED).await, Ok(()));
    sign_in(user).await;
}

#[tokio::test]
#[ignore = "needs the lab server"]
async fn lab_panel() {
    let window = app();
    let app = window.handle();
    for user in ["root", "op"] {
        let ssh = sign_in(user).await;
        users(app, &ssh).await;
        println!("{user}: users ok");
        firewall(app, &ssh, user).await;
        println!("{user}: firewall ok");
    }

    let ssh = sign_in("op").await;
    println!(
        "{:?}",
        get_server_geoip(app, &ssh)
            .await
            .map(|geo| geo.country_code)
    );
    println!("{:?}", server_detect_ipv6(app, &ssh).await);
    println!("{:?}", server_get_stats(app, &ssh).await);

    // The kernel of a container has no such setting: nothing may stay for the next start.
    let bbr = enable_bbr(app, &ssh).await;
    println!("{bbr:?}");
    assert!(bbr.is_err());
    assert_eq!(inside("ls /etc/sysctl.d | grep trusttunnel"), "");

    assert_eq!(install_fail2ban(app, &ssh, DIALLED).await, Ok(false));
    assert_eq!(inside("systemctl is-active fail2ban"), "active");
    let status = get_security_status(app, &ssh, DIALLED).await.unwrap();
    assert_eq!(status.fail2ban.jails.len(), 1);
    // It sees a failed login and spares the address of the app.
    let mut stranger = knock().await;
    let answer = stranger.authenticate_password("nobody", "wrong").await;
    assert!(!matches!(answer, Ok(client::AuthResult::Success)));
    let seen = inside("for i in $(seq 40); do grep -m1 'Ignore .* by ip' /var/log/fail2ban.log && break; sleep 1; done");
    assert!(seen.contains("[sshd] Ignore"), "{seen}");
    // A ban must not outlive it.
    inside("fail2ban-client set sshd banip 203.0.113.7");
    assert_eq!(uninstall_fail2ban(app, &ssh).await, Ok(()));
    assert_eq!(inside("iptables -S | grep f2b"), "");

    // An install that still runs ends with the removal, and nothing else does. The number of its
    // group begins with 1: the program `kill` reads `-TERM -19999` as process -1, which is all.
    let stage = format!("{}; sleep 777", deploy::build_pidfile_record("sudo "));
    inside(&format!(
        "echo 5 > /tmp/tt_deploy.pid; printf '%s\\n' '{stage}' > /run/stage
         echo 19998 > /proc/sys/kernel/ns_last_pid
         setsid su -s /bin/sh op /run/stage > /dev/null 2>&1 & sleep 1"
    ));
    let runs = "pgrep -fx 'sleep 777' | wc -l";
    assert_eq!(
        inside(&format!("cut -c1 /tmp/tt_deploy.pid; {runs}")),
        "1\n1"
    );

    // The firewall stays on: the way in must stay too.
    let selection = UninstallSelection {
        ufw: false,
        ..UninstallSelection::restore_all()
    };
    let script = build_uninstall_script(
        "sudo ",
        "/opt/trusttunnel",
        "trusttunnel",
        DIALLED,
        0,
        false,
        false,
        false,
        None,
        &AddonOwnership::default(),
        None,
        &selection,
        None,
    );
    let (out, code) = exec_command(&ssh, app, &script).await.unwrap();
    assert!(
        out.contains("CORE_REMOVED_OK") && code == 0,
        "{code}: {out}"
    );
    println!("{}", inside("ufw status"));
    assert_eq!(inside(runs), "0");
    sign_in("op").await;
    assert_eq!(
        inside("ls -d /opt/trusttunnel /etc/systemd/system/trusttunnel.service"),
        ""
    );
    assert_eq!(inside("systemctl is-active trusttunnel"), "inactive");
}

fn login(user: &str) -> SshParams {
    SshParams {
        host: "127.0.0.1".into(),
        port: DIALLED,
        ssh_user: user.into(),
        ssh_password: "labpass".into(),
        key_path: None,
        key_data: None,
        auth_method: Some("password".into()),
    }
}

/// For the functions that sign in by themselves: nobody is there to answer for an unknown key.
fn trust_the_lab() {
    trust_the_lab_at(DIALLED);
}

fn trust_the_lab_at(port: u16) {
    let key = inside("ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | cut -d' ' -f2");
    change_known_hosts_at(&known_hosts_path().unwrap(), |pins| {
        pins.insert(format!("127.0.0.1:{port}"), key);
        true
    })
    .unwrap();
}

/// One connection through the endpoint to the SSH of the same server, by the address an app dials and
/// not by loopback. When the endpoint is gone it stays open and silent, like a connection inside a
/// VPN that has lost its server.
const TUNNEL: &str = r#"
import base64, os, socket, ssl, sys, threading, time
plain = socket.create_connection(("127.0.0.1", 443), 5)
server = ssl._create_unverified_context().wrap_socket(plain, server_hostname=sys.argv[1])
login = base64.b64encode(b"lab:lab-pass").decode()
ssh = socket.gethostbyname(socket.gethostname()) + ":22"
ask = "CONNECT %s HTTP/1.1\r\nHost: %s\r\nProxy-Authorization: Basic %s\r\n\r\n"
server.sendall((ask % (ssh, ssh, login)).encode())
answer = b""
while not answer.endswith(b"\r\n\r\n"):
    byte = server.recv(1)
    if not byte: sys.exit("closed")
    answer += byte
if b" 200" not in answer.split(b"\r\n")[0]: sys.exit(answer.decode())
server.settimeout(None)
def up():
    while data := os.read(0, 65536):
        try: server.sendall(data)
        except OSError: time.sleep(600)
    os._exit(0)
threading.Thread(target=up, daemon=True).start()
while True:
    try: data = server.recv(65536)
    except OSError: data = b""
    if not data: time.sleep(600)
    os.write(1, data)
"#;

/// A port that leads to the SSH of the lab server through its own endpoint, as it is for an app
/// whose VPN goes over a relay.
async fn port_through_the_endpoint() -> u16 {
    use tokio::io::copy;
    let door = tokio::net::TcpListener::bind(("127.0.0.1", 2244))
        .await
        .unwrap();
    let port = door.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut app, _)) = door.accept().await {
            tokio::spawn(async move {
                let mut tunnel = tokio::process::Command::new("docker")
                    .args(["exec", "-i", "tt-lab-server", "python3", "-c", TUNNEL])
                    .arg(domain())
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let (mut inwards, mut outwards) =
                    (tunnel.stdin.take().unwrap(), tunnel.stdout.take().unwrap());
                let (mut from_app, mut to_app) = app.split();
                tokio::select! {
                    _ = copy(&mut from_app, &mut inwards) => {}
                    _ = copy(&mut outwards, &mut to_app) => {}
                }
            });
        }
    });
    port
}

/// Cancels a change of the site once the settings of the server are written, or never.
struct CancelAfterTheSettings {
    wanted: bool,
    written: std::sync::atomic::AtomicBool,
}

impl CamouflageProgress for CancelAfterTheSettings {
    fn step(&self, key: &str, status: &str) {
        if key == STEP_CONNECT_SITE && status == STATUS_DONE {
            self.written
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn cancelled(&self) -> bool {
        self.wanted && self.written.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Every change that restarts the endpoint, over a connection that the restart cuts: each one
/// reports what happened, and the next look at the server works. Work that stops the endpoint is
/// refused before it changes anything.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the lab server"]
async fn lab_over_its_own_vpn() {
    let window = app();
    let app = window.handle();
    inside("cd /opt/trusttunnel && sed -i 's/^allow_private_network_connections = .*/allow_private_network_connections = true/' vpn.toml && systemctl restart trusttunnel");
    process();
    let port = port_through_the_endpoint().await;
    trust_the_lab_at(port);
    let pool = SshPool::new();
    let params = SshParams {
        port,
        ..login("root")
    };
    let connect = || pool.acquire(&params, Some(app.clone()));
    let timed = |what: &str, since: std::time::Instant| {
        println!("{what}: {:.1} s", since.elapsed().as_secs_f32());
    };

    for round in 1..=2 {
        let since = std::time::Instant::now();
        let ssh = connect().await.unwrap();
        let link = server_add_user_advanced(app, &ssh, new_user("second", None)).await;
        assert!(link.is_ok_and(|l| l.starts_with("tt://")));
        timed("added", since);

        let since = std::time::Instant::now();
        let ssh = connect().await.unwrap();
        let read = server_get_user_config(app, &ssh, "second".into()).await;
        assert!(read.is_ok(), "{read:?}");
        timed("read", since);
        assert_eq!(asks_as("second", "first-pass"), "200", "{round}");

        let since = std::time::Instant::now();
        let ssh = connect().await.unwrap();
        let removed = server_remove_user(app, &ssh, "second".into()).await;
        assert_eq!(removed, Ok(()));
        timed("removed", since);
        let ssh = connect().await.unwrap();
        assert_eq!(server_restart_service(app, &ssh).await, Ok(()));
    }

    for version in ["1.3.1", crate::ssh::endpoint_release::OWN_VERSION] {
        let since = std::time::Instant::now();
        let changed =
            super::server_update::update_sidecar(app, params.clone(), version.into()).await;
        timed(version, since);
        assert_eq!(changed, Ok(()), "{version}");
        // The window takes two minutes without a word for a failure.
        assert!(since.elapsed().as_secs() < 60, "{version}");
        process();
        assert_eq!(asks_as("lab", "lab-pass"), "200", "{version}");
    }

    // The user reads the result first. The connection of the panel looks open all this time.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    for verbose in [true, false] {
        let since = std::time::Instant::now();
        let ssh = connect().await.unwrap();
        let journal = super::server_journal::set_endpoint_loglevel;
        let told = journal(app, &ssh, &params, verbose).await;
        assert_eq!(told, Ok(true), "{verbose}");
        timed("log level", since);
    }
    ipv6(app, &pool, &params).await;
    let ssh = connect().await.unwrap();
    assert!(server_get_stats(app, &ssh).await.is_ok());

    let before = kept_files();
    let refused = Err("SSH_OVER_ITS_OWN_VPN".to_string());
    assert_eq!(server_stop_service(app, &ssh, &params).await, refused);
    assert_eq!(uninstall_server(app, params.clone(), None).await, refused);
    assert_eq!(asks_as("lab", "lab-pass"), "200");

    // The site wants a certificate that others trust, so the server is told to trust its own.
    let own = "/usr/local/share/ca-certificates/lab-own.crt";
    inside(&format!(
        "cp /opt/trusttunnel/certs/cert.pem {own} && update-ca-certificates"
    ));
    let web_server = || inside("dpkg-query -W -f '${Status}' nginx 2>/dev/null; true");
    assert!(!web_server().contains("ok installed"));
    for wanted in [true, false] {
        let progress = CancelAfterTheSettings {
            wanted,
            written: Default::default(),
        };
        let since = std::time::Instant::now();
        let ssh = connect().await.unwrap();
        let on = camouflage_enable_inner(app, &ssh, &params, "", &progress, false).await;
        timed("site on", since);
        if wanted {
            assert_eq!(on.unwrap_err(), "SSH_DEPLOY_CANCELLED|restored");
        } else {
            assert_eq!(on.unwrap().status, "on_builtin");
            let since = std::time::Instant::now();
            let ssh = connect().await.unwrap();
            let off = camouflage_disable_inner(app, &ssh, &params, "", &progress).await;
            timed("site off", since);
            assert_eq!(off.unwrap().status, "off");
        }
        process();
        assert_eq!(kept_files(), before);
        assert_eq!(asks_as("lab", "lab-pass"), "200");
        assert!(!web_server().contains("ok installed"));
        assert_eq!(
            inside("ls -d /opt/trusttunnel/camouflage /var/www/tt-site* 2>/dev/null"),
            ""
        );
    }
    inside(&format!("rm {own} && update-ca-certificates --fresh"));
}

/// The switch to IPv6 over a connection that it cuts: undone when the last look finds something
/// wrong, undone by the server alone when nobody comes back, and kept when all is well.
async fn ipv6(app: &tauri::AppHandle, pool: &SshPool, params: &SshParams) {
    // An address that exists inside the server alone, and no way out over IPv6.
    inside("sysctl -qw net.ipv6.conf.all.disable_ipv6=0 net.ipv6.conf.default.disable_ipv6=0 net.ipv6.conf.lo.disable_ipv6=0; ip link add six type dummy; ip link set six up; ip addr add 2606:4700:4700::1111/64 dev six nodad");
    let listen_at = |address: &str| {
        inside(&format!("cd /opt/trusttunnel && sed -i 's/^listen_address = .*/listen_address = \"{address}\"/' vpn.toml && systemctl restart trusttunnel"));
        process();
    };
    listen_at("0.0.0.0:443");
    let settings = || {
        inside("cd /opt/trusttunnel; grep ^listen_address vpn.toml; ls *.pre-ipv6* 2>/dev/null; systemctl is-active tt-ipv6-guard.timer")
    };
    let before = settings();
    assert!(before.ends_with("inactive"), "{before}");
    let nobody_listens = "printf '#!/bin/sh\\n' > /usr/local/bin/ss && chmod 755 /usr/local/bin/ss";
    let unit = "/etc/systemd/system/trusttunnel.service.d";
    let no_start = format!("mkdir -p {unit} && printf '[Service]\\nExecStartPre=/bin/grep -q 0.0.0.0 /opt/trusttunnel/vpn.toml\\n' > {unit}/lab.conf && systemctl daemon-reload");
    let starts = format!("rm {unit}/lab.conf && systemctl daemon-reload");
    for (what, breaks, repairs) in [
        (
            "a last look that fails",
            nobody_listens,
            "rm /usr/local/bin/ss",
        ),
        ("no way back", &no_start, &starts),
        ("all is well", "true", "true"),
    ] {
        inside(breaks);
        let ssh = pool.acquire(params, Some(app.clone())).await.unwrap();
        let since = std::time::Instant::now();
        let switched = server_enable_ipv6(app, &ssh, params).await;
        println!(
            "IPv6, {what}: {:.1} s, {switched:?}",
            since.elapsed().as_secs_f32()
        );
        while settings().ends_with("\nactive") {
            assert!(since.elapsed().as_secs() < 300, "{what}: {}", settings());
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        println!("settled: {:.1} s", since.elapsed().as_secs_f32());
        inside(repairs);
        process();
        assert_eq!(asks_as("lab", "lab-pass"), "200", "{what}");
        if what == "all is well" {
            assert!(switched.is_ok());
            assert_eq!(settings(), "listen_address = \"[::]:443\"\ninactive");
        } else {
            assert_eq!(switched.unwrap_err(), "IPV6_ENABLE_FAILED|verify");
            assert_eq!(settings(), before, "{what}");
        }
    }
    // As the wizard has set it up.
    listen_at("[::]:443");
    inside("ip link del six");
}

/// The settings a user of the server depends on, without the program.
fn kept_files() -> String {
    inside("cd /opt/trusttunnel; files=$(ls *.toml certs/*); sha256sum $files; stat -c '%a %U %n' $files")
}

/// The cover page behind a real nginx, on a server that already works for its users.
async fn site(app: &tauri::AppHandle, user: &str) {
    let ssh = sign_in(user).await;
    let status = |answer: Result<CamouflageStatus, String>| answer.map(|s| s.status);
    assert_eq!(
        status(camouflage_get_status(app, &ssh).await),
        Ok("off".into())
    );
    let before = kept_files();
    let on = camouflage_enable(app, login(user), Arc::default()).await;
    assert_eq!(status(on), Ok("on_builtin".into()));

    let domain = domain();
    let ask = |options: &str, path: &str| {
        inside(&format!("curl -s -m 10 {options} 'https://{domain}{path}'"))
    };
    let looks_right = |when: &str| {
        process();
        let page = ask("", "/");
        assert!(page.contains("</html>"), "{when}: {page}");
        for http in ["--http1.1", "--http2"] {
            assert_eq!(ask(http, "/"), page, "{when}, {http}");
            // The head alone ends by itself and does not hold the connection.
            let quick = format!("{http} -I -o /dev/null -w '%{{http_code}} %{{time_total}}'");
            let head = ask(&quick, "/");
            let (code, seconds) = head.split_once(' ').unwrap();
            assert_eq!(code, "200", "{when}, {http}");
            assert!(
                seconds.parse::<f32>().unwrap() < 2.0,
                "{when}, {http}: {head}"
            );
        }
        // A folder is asked for again under the same name, without the port of the page server.
        let folder = inside("cd /var/www/tt-site && ls -d */ | head -1");
        let folder = folder.trim_end_matches('/');
        let moved = ask("-o /dev/null -w '%{redirect_url}'", &format!("/{folder}"));
        assert_eq!(moved, format!("https://{domain}/{folder}/"), "{when}");
        assert_eq!(asks_as("lab", "lab-pass"), "200", "{when}");
        assert_eq!(asks_as("nobody", "wrong"), "407", "{when}");
    };
    looks_right("switched on");
    for version in [endpoint_release::OWN_VERSION, "1.3.1"] {
        let updated = update_sidecar(app, login(user), version.into()).await;
        assert_eq!(updated, Ok(()), "{version}");
        looks_right(version);
    }

    let off = camouflage_disable(app, login(user)).await;
    assert_eq!(status(off), Ok("off".into()));
    process();
    assert_eq!(kept_files(), before);
    assert_eq!(asks_as("lab", "lab-pass"), "200");
    let on = camouflage_enable(app, login(user), Arc::default()).await;
    assert_eq!(status(on), Ok("on_builtin".into()));
    println!("site ok");
}

/// A server that the released 3.2.0 set up: its install with a certificate of its own, the users
/// `plain`, `limited` (to 203.0.113.0/24) and `marked`, fail2ban, the firewall and the Telegram
/// proxy on 8443. This version reads it, brings each part up to date and takes everything away.
#[tokio::test]
#[ignore = "needs the lab server, set up by 3.2.0"]
async fn lab_server_of_3_2_0() {
    trust_the_lab();
    let window = app();
    let app = window.handle();
    let user = std::env::var("TT_LAB_USER").unwrap_or("root".into());
    let four = ["lab", "plain", "limited", "marked"];
    let password = |name: &str| match name {
        "lab" => "lab-pass".to_string(),
        name => format!("pw-{name}"),
    };
    let everybody_gets_in = |when: &str| {
        process();
        for name in four {
            assert_eq!(asks_as(name, &password(name)), "200", "{name} {when}");
        }
    };

    // The first look of the panel.
    let seen = check_server_installation(app, login(&user)).await.unwrap();
    println!("{seen}");
    assert_eq!(seen["version"], "1.1.0");
    assert_eq!(seen["users"], serde_json::json!(four));
    for (key, value) in [
        ("installed", true),
        ("serviceActive", true),
        ("unitEnabled", true),
        ("certPresent", true),
        ("partial", false),
        ("mtprotoFixAvailable", true),
    ] {
        assert_eq!(seen[key], value, "{key}");
    }
    assert!(seen["relay"].is_null());
    everybody_gets_in("before anything");

    // The users, with what 3.2.0 noted about them.
    let ssh = sign_in(&user).await;
    let noted = list_user_advanced(app, &ssh).await.unwrap();
    let names: Vec<_> = noted
        .iter()
        .map(|u| (u.username.as_str(), u.display_name.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(
        names,
        [
            ("plain", "Имя plain"),
            ("limited", "Имя limited"),
            ("marked", "Имя marked")
        ]
    );
    let rule = |name: &'static str| server_get_user_config(app, &ssh, name.into());
    let limited = rule("limited").await.unwrap().unwrap();
    let marked = rule("marked").await.unwrap().unwrap();
    assert_eq!(limited.cidr.as_deref(), Some("203.0.113.0/24"));
    assert!(limited.client_random_prefix.is_some() && marked.client_random_prefix.is_some());
    assert_eq!(rule("lab").await, Ok(Some(UserRule::default())));
    let link = export_config_deeplink(app, &ssh, "limited".into()).await;
    let link = link.unwrap();
    println!("a link for 3.2.0: {link}");
    let profile = crate::commands::deeplink::decode_deeplink(link).await;
    let profile = profile.unwrap();
    for line in [
        &format!("hostname = \"{}\"", domain()),
        "username = \"limited\"",
        "password = \"pw-limited\"",
    ] {
        assert!(profile.contains(line), "{line} in\n{profile}");
    }
    println!("users ok");

    // Its fail2ban does not start where the system keeps no auth.log.
    println!("fail2ban: {}", inside("systemctl is-active fail2ban"));
    assert_eq!(start_fail2ban(app, &ssh).await, Ok(()));
    let status = get_security_status(app, &ssh, DIALLED).await.unwrap();
    assert!(status.fail2ban.active && status.firewall.active);
    assert_eq!(status.fail2ban.jails.len(), 1);
    println!("security ok");

    // The Telegram proxy: another program and the same link.
    let old = mtproto_get_status(app, &ssh, "127.0.0.1").await.unwrap();
    println!("{} {:?}", old.proxy_link, old.telemt_version);
    assert!(old.active && old.managed_by_us && old.needs_upgrade);
    assert!(
        old.proxy_link.starts_with(&format!(
            "tg://proxy?server={}&port=8443&secret=ee",
            domain()
        )),
        "{}",
        old.proxy_link
    );
    let new = mtproto_upgrade_alone(app, login(&user)).await;
    let new = new.unwrap_or_else(|e| panic!("{e}"));
    println!(
        "{:?} {} {:?}",
        new.telemt_version, new.fix_state, new.fix_reason
    );
    assert_eq!(new.proxy_link, old.proxy_link);
    assert!(new.active && !new.needs_upgrade);
    println!("proxy ok");

    // The program of the server, up and down, with everything else left alone.
    let files = kept_files();
    for version in [
        "1.3.1",
        endpoint_release::OWN_VERSION,
        "1.3.1",
        "1.1.0",
        "1.3.1",
    ] {
        assert_eq!(
            update_sidecar(app, login(&user), version.into()).await,
            Ok(()),
            "{version}"
        );
        let runs = inside("/opt/trusttunnel/trusttunnel_endpoint --version");
        assert_eq!(runs, version);
        assert_eq!(kept_files(), files, "{version}");
        everybody_gets_in(version);
        println!("{version} ok");
    }

    // A new limit keeps the mark that is in the links of 3.2.0.
    let ssh = sign_in(&user).await;
    let range = Some("198.51.100.0/24".to_string());
    let changed =
        server_update_user_config(app, &ssh, "limited".into(), range.clone(), true, false).await;
    let changed = changed.unwrap();
    assert_eq!(changed.client_random_prefix, limited.client_random_prefix);
    assert_eq!(changed.cidr, range);
    assert!(!rules().contains("203.0.113.0/24"), "{}", rules());
    let link = server_add_user_advanced(app, &ssh, new_user("fifth", None)).await;
    assert!(link.is_ok(), "{link:?}");
    process();
    assert_eq!(asks_as("fifth", "first-pass"), "200");
    for name in ["fifth", "plain"] {
        assert_eq!(server_remove_user(app, &ssh, name.into()).await, Ok(()));
    }
    process();
    assert_eq!(asks_as("plain", "pw-plain"), "407");
    assert_eq!(asks_as("marked", "pw-marked"), "200");
    assert!(!rules().contains("plain"), "{}", rules());
    let noted = list_user_advanced(app, &ssh).await.unwrap();
    assert!(noted.iter().all(|u| u.username != "plain"), "{noted:?}");
    println!("changes ok");

    // Only a certificate that others trust has a renewal and can carry the cover page.
    let signed = domain() != "main.test";
    let certificate = get_cert_info(app, &ssh).await.unwrap();
    println!("{certificate}");
    if signed {
        assert_eq!(certificate["autoRenew"], true);
        let renewed = renew_cert(app, &ssh).await;
        assert!(renewed.is_ok(), "{renewed:?}");
        site(app, &user).await;
    }

    // Away with all of it. The way in stays.
    assert_eq!(uninstall_server(app, login(&user), None).await, Ok(()));
    for gone in [
        "/opt/trusttunnel",
        "/etc/systemd/system/trusttunnel.service",
        "/etc/systemd/system/trusttunnel.service.d",
        "/etc/systemd/system/telemt.service",
        "/etc/telemt",
        "/opt/telemt",
        "/bin/telemt",
        "/var/lib/tt-mtproto",
        "/etc/fail2ban/jail.local",
        "/etc/cron.d/trusttunnel-cert-renew",
        "/usr/local/sbin/trusttunnel-cert-renew.sh",
        "/etc/letsencrypt/live/*",
        "/etc/letsencrypt/renewal/*",
        "/etc/nginx",
        "/var/www/tt-site*",
    ] {
        assert_eq!(inside(&format!("ls -d {gone}")), "", "{gone}");
    }
    assert_eq!(inside("pgrep -l 'trusttunnel|telemt|fail2ban'"), "");
    let firewall = inside("ufw status");
    println!("{firewall}");
    assert!(!firewall.contains("TrustTunnel VPN") && !firewall.contains("8443"));
    sign_in(&user).await;
    let after = check_server_installation(app, login(&user)).await.unwrap();
    assert_eq!(after["installed"], false);
}

/// What the window of the wizard sends. A server with a signed certificate gets a site as well.
fn wizard_settings(signed: bool) -> EndpointSettings {
    serde_json::from_value(serde_json::json!({
        "listenAddress": "0.0.0.0:443", "vpnUsername": "lab", "vpnPassword": "lab-pass",
        "certType": if signed { "letsencrypt" } else { "selfsigned" },
        "domain": if signed { domain() } else { String::new() },
        "email": if signed { "lab@example.org" } else { "" },
        "authFailureStatusCode": 407, "nonConnectAuthFailureStatusCode": 404,
        "enableFirewall": true, "enableFail2ban": true, "camouflageEnabled": signed
    }))
    .unwrap()
}

/// Everything about a server that a program can leave behind, one fact a line.
fn footprint() -> std::collections::BTreeSet<String> {
    let facts = inside(
        r#"exec 2>/dev/null
        find / -xdev \( -path /proc -o -path /sys -o -path /dev -o -path /var/cache -o -path /var/lib/apt -o -path /var/lib/dpkg/info \) -prune -o -printf 'file %y %m %u %p\n'
        find /run /tmp -printf 'file %y %m %u %p\n'
        find /etc /root /home /usr/local -xdev -type f -exec sha256sum {} + | sed 's/^/text /'
        dpkg-query -W -f 'package ${Package} ${db:Status-Abbrev}\n'
        apt-mark showmanual | sed 's/^/asked for /'
        systemctl list-unit-files --no-legend --no-pager | awk '{print "unit", $1, $2}'
        systemctl list-units --all --no-legend --no-pager --plain | awk '{print "state", $1, $2, $3, $4}'
        ps -eo user:20,comm --no-headers | awk '$2 !~ /^(ps|awk|bash|find|sort)$/ {print "process", $1, $2}'
        ss -lntuH | awk '{print "listens", $1, $5}'
        getent passwd | sed 's/^/user /'; getent group | sed 's/^/group /'
        sysctl -a | sed 's/^/kernel /'
        for tool in iptables-save ip6tables-save; do $tool | grep -v '^#' | sed "s/ \[.*//; s/^/$tool /"; done
        nft list ruleset | sed 's/^/nft /'
        sshd -T | sed 's/^/sshd /'"#,
    );
    facts.lines().map(str::to_string).collect()
}

/// A server with everything the panel can put on it, and the removal with every box ticked. It
/// prints what the server has more of than before, and what it has lost.
#[tokio::test]
#[ignore = "needs a bare lab server"]
async fn lab_removal_with_every_box_ticked() {
    trust_the_lab();
    let window = app();
    let app = window.handle();
    let user = std::env::var("TT_LAB_USER").unwrap_or("root".into());
    let sudo = if user == "root" { "" } else { "sudo " };
    let before = footprint();
    let made = deploy_server(app, login(&user), wizard_settings(true), false, 1).await;
    println!("installed: {:?}", made.map(|_| ()));
    let ssh = sign_in(&user).await;
    for version in [
        endpoint_release::OWN_VERSION,
        "1.3.1",
        endpoint_release::OWN_VERSION,
    ] {
        let changed = update_sidecar(app, login(&user), version.into()).await;
        assert_eq!(changed, Ok(()), "{version}");
    }
    let journal = super::server_journal::set_endpoint_loglevel;
    println!(
        "verbose: {:?}",
        journal(app, &ssh, &login(&user), true).await
    );
    if std::env::var("TT_LAB_PROXY").is_ok() {
        let proxy = super::server_mtproto::mtproto_install(app, login(&user), 8443, Arc::default());
        println!("proxy: {:?}", proxy.await.map(|status| status.installed));
    }
    // The kernel of a container has no BBR: another algorithm stands in for it.
    let capture = super::server_bbr::build_bbr_prior_capture(sudo);
    exec_command(&ssh, app, &capture).await.unwrap();
    inside("printf '%s\n' net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr > /etc/sysctl.d/99-trusttunnel-bbr.conf; sysctl -qw net.ipv4.tcp_congestion_control=reno");
    process();
    assert_eq!(asks_as("lab", "lab-pass"), "200");
    drop(ssh);

    if let Ok(meanwhile) = std::env::var("TT_LAB_MEANWHILE") {
        inside(&meanwhile);
    }
    let since = std::time::Instant::now();
    // A server that is busy with its own updates to the end of the wait is left as it was, and the
    // user tries again.
    let removed = loop {
        let selection = Some(UninstallSelection::restore_all());
        let answer = uninstall_server(app, login(&user), selection).await;
        if answer != Err("SSH_DPKG_LOCKED".into()) {
            break answer;
        }
        println!("busy: after {:.0} s", since.elapsed().as_secs_f32());
        assert_eq!(asks_as("lab", "lab-pass"), "200");
    };
    println!("removed: {removed:?}");
    println!("in {:.0} s", since.elapsed().as_secs_f32());
    sign_in(&user).await;
    let after = footprint();
    for left in after.difference(&before) {
        println!("LEFT {left}");
    }
    for lost in before.difference(&after) {
        println!("LOST {lost}");
    }
}

/// The whole wizard on a bare server: what its window sends, and what the window does after it. With a
/// name that the lab's authority signs for, strangers get a site as well. A server without a domain is
/// called `trusttunnel.local`.
#[tokio::test]
#[ignore = "needs a bare lab server"]
async fn lab_wizard_on_a_bare_server() {
    trust_the_lab();
    let window = app();
    let app = window.handle();
    let user = std::env::var("TT_LAB_USER").unwrap_or("root".into());
    let signed = domain() != "trusttunnel.local";
    let seen = check_server_installation(app, login(&user)).await.unwrap();
    assert_eq!(seen["installed"], false);

    let since = std::time::Instant::now();
    let made = deploy_server(app, login(&user), wizard_settings(signed), false, 1).await;
    println!("installed: {:.0} s", since.elapsed().as_secs_f32());
    let ssh = sign_in(&user).await;
    let advanced = serde_json::json!({
        "username": "lab", "display_name": "Lab", "custom_sni": signed.then(domain)
    });
    let advanced = serde_json::from_value(advanced).unwrap();
    let noted = super::upsert_user_advanced(app, &ssh, advanced).await;
    assert_eq!(noted, Ok(()));
    let again = fetch_server_config(app, login(&user), "lab".into(), 1, None, None).await;
    assert_eq!(again, made);
    let profile = std::fs::read_to_string(made.unwrap()).unwrap();
    // A server with a domain is dialled by its name.
    let dialled = if signed { domain() } else { "127.0.0.1".into() };
    for line in [
        &format!("hostname = \"{}\"", domain()),
        &format!("addresses = [\"{dialled}:443\"]"),
        "username = \"lab\"",
    ] {
        assert!(profile.contains(line), "{line}");
    }

    process();
    let seen = check_server_installation(app, login(&user)).await.unwrap();
    println!("{seen}");
    assert_eq!(seen["version"], endpoint_release::OFFICIAL_VERSION);
    assert_eq!(seen["users"], serde_json::json!(["lab"]));
    for (key, value) in [
        ("installed", true),
        ("serviceActive", true),
        ("unitEnabled", true),
        ("certPresent", true),
        ("partial", false),
    ] {
        assert_eq!(seen[key], value, "{key}");
    }
    let status = get_security_status(app, &ssh, DIALLED).await.unwrap();
    assert!(status.firewall.active && status.fail2ban.active);
    let open: Vec<String> = status.firewall.rules.into_iter().map(|r| r.to).collect();
    for port in ["22/tcp", "2243/tcp", "443/tcp", "443/udp"] {
        assert!(open.iter().any(|to| to == port), "{port}: {open:?}");
    }
    let everybody_is_answered = |when: &str| {
        process();
        assert_eq!(asks_as("lab", "lab-pass"), "200", "{when}");
        assert_eq!(asks_as("lab", "other-pass"), "407", "{when}");
        let visit = format!(
            "curl -sk -m 10 -o /dev/null -w '%{{http_code}}' https://{}/",
            domain()
        );
        let told = if signed { "200" } else { "404" };
        assert_eq!(inside(&visit), told, "{when}");
        println!("{when}: ok");
    };
    everybody_is_answered("after the install");
    let reboot = std::process::Command::new("docker")
        .args(["restart", "tt-lab-server"])
        .output();
    assert!(reboot.unwrap().status.success());
    everybody_is_answered("after a reboot of the server");

    // The way back leaves the way in.
    assert_eq!(uninstall_server(app, login(&user), None).await, Ok(()));
    let left = "ls -d /opt/trusttunnel /etc/letsencrypt/live/* /var/www/tt-site* 2>/dev/null";
    assert_eq!(inside(left), "");
    let seen = check_server_installation(app, login(&user)).await.unwrap();
    assert_eq!(seen["installed"], false);
}

/// The wizard over a server that the released 3.2.0 set up: a new program and the same users with
/// their limits, marks and links, also when the wizard writes its own settings.
#[tokio::test]
#[ignore = "needs the lab server, set up by 3.2.0"]
async fn lab_reinstall_over_3_2_0() {
    trust_the_lab();
    let window = app();
    let app = window.handle();
    let user = std::env::var("TT_LAB_USER").unwrap_or("root".into());
    let of_the_users = || {
        inside("cd /opt/trusttunnel && sha256sum credentials.toml rules.toml users-advanced.toml")
    };
    let before = of_the_users();
    let ssh = sign_in(&user).await;
    let link = export_config_deeplink(app, &ssh, "marked".into())
        .await
        .unwrap();
    let certificate = match domain().as_str() {
        "main.test" => "selfsigned",
        _ => "letsencrypt",
    };
    // What a visitor without a login is told. Written only when the wizard may overwrite.
    for (overwrite, choice, told) in [(false, None, "407"), (true, Some(403), "403")] {
        let settings = serde_json::json!({
            "listenAddress": "0.0.0.0:443", "vpnUsername": "lab", "vpnPassword": "lab-pass",
            "certType": certificate, "domain": domain(), "nonConnectAuthFailureStatusCode": choice
        });
        let settings = serde_json::from_value(settings).unwrap();
        let done = deploy_server(app, login(&user), settings, overwrite, 1).await;
        assert!(done.is_ok(), "{overwrite}: {done:?}");
        process();
        let runs = inside("/opt/trusttunnel/trusttunnel_endpoint --version");
        assert_eq!(runs, "1.3.1");
        let visit = format!(
            "curl -sk -m 10 -o /dev/null -w '%{{http_code}}' https://{}/",
            domain()
        );
        assert_eq!(inside(&visit), told, "{overwrite}");
        assert_eq!(of_the_users(), before, "{overwrite}");
        for (name, password) in [("lab", "lab-pass"), ("marked", "pw-marked")] {
            assert_eq!(asks_as(name, password), "200", "{name}, {overwrite}");
        }
        let ssh = sign_in(&user).await;
        let same = export_config_deeplink(app, &ssh, "marked".into()).await;
        assert_eq!(same.as_ref(), Ok(&link), "{overwrite}");
        let proxy = mtproto_get_status(app, &ssh, "127.0.0.1").await.unwrap();
        assert!(proxy.active && proxy.managed_by_us, "{overwrite}");
        println!("overwrite {overwrite} ok");
    }
}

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

/// The Telegram proxy of the lab server, as the panel reads it and as strangers and Telegram meet it.
struct TelegramProxy<'a> {
    app: &'a tauri::AppHandle,
    /// The way the changes go; the looks go straight to the server.
    params: SshParams,
    /// The path of WEB: it stays when WEB is off.
    path: String,
}

impl TelegramProxy<'_> {
    async fn set(&self, kinds: Kinds) -> Result<(), String> {
        let since = std::time::Instant::now();
        let (app, params) = (self.app, self.params.clone());
        let answer = telegram_proxy_set(app, params, kinds, None, None, Arc::default()).await;
        println!(
            "{kinds:?}: {:.0} s, {answer:?}",
            since.elapsed().as_secs_f32()
        );
        answer
    }

    async fn status(&self) -> MtProtoStatus {
        let ssh = sign_in("root").await;
        let status = mtproto_get_status(self.app, &ssh, "127.0.0.1").await;
        status.unwrap()
    }

    /// Each kind works, or is gone as if it had never been there.
    async fn is(&mut self, kinds: Kinds, names: &[&str], when: &str) -> MtProtoStatus {
        process();
        let status = self.status().await;
        println!("{when}: {} {:?}", status.proxy_link, status.web);
        assert!(status.installed && status.active && status.managed_by_us);
        assert_eq!(status.mtproto_on, kinds.mtproto, "{when}");
        assert_eq!(!status.proxy_link.is_empty(), kinds.mtproto, "{when}");
        assert_eq!(
            (status.web.on, status.web.lost),
            (kinds.web, None),
            "{when}"
        );
        if let Some(link) = &status.web.link {
            let path = link.split_once("%2F").unwrap().1;
            self.path = path.split_once('&').unwrap().0.to_string();
        }
        let port = status.port;
        for name in names {
            let proof = super::server_web_proxy::capability(&status.secret, name, &self.path);
            let facts = inside(&format!(
                r#"cd /tmp
                ask() {{ code=$(curl -s -m 10 -o body -w '%{{http_code}}' "$@"); echo "$code $(sha256sum < body | cut -c1-12)"; }}
                nobody=$(ask https://{name}/no-such-page)
                echo "nobody ${{nobody%% *}}"
                for path in '{path}/' '{path}' '{path}/deeper' '{path}/?bridge=wrong' '{path}/api/v1/session'; do
                  for http in --http1.1 --http2; do
                    seen=$(ask $http "https://{name}/$path")
                    [ "$seen" = "$nobody" ] || echo "shows $http $path $seen"
                  done
                done
                echo "page $(ask "https://{name}/{path}/?bridge={proof}" | cut -d' ' -f1)"
                ss -ltnH 'sport = :{port}' | awk '{{print "open", $4}}' | sort
                ufw status | grep -q 'TrustTunnel MTProto' && echo door"#,
                path = self.path,
                proof = proof.unwrap(),
            ));
            let page = if kinds.web { "200" } else { "404" };
            let mut expected = format!("nobody 404\npage {page}\nopen ");
            expected += &if kinds.mtproto {
                format!("0.0.0.0:{port}\ndoor")
            } else {
                format!("127.0.0.1:{port}")
            };
            assert_eq!(facts, expected, "{when}, {name}");
        }
        assert_eq!(asks_as("lab", "lab-pass"), "200", "{when}");
        status
    }
}

/// MTProto, WEB or both on a server the wizard has just set up: a kind comes and goes without a new
/// port, key or link, a WEB that lost a part comes back, and the removals leave nothing.
/// `TT_LAB_OVER_VPN=1` sends the changes through the endpoint that they restart.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a bare lab server and TT_LAB_DOMAIN=main.example.org"]
async fn lab_telegram_proxy() {
    trust_the_lab();
    let window = app();
    let app = window.handle();
    let user = std::env::var("TT_LAB_USER").unwrap_or("root".into());
    let name = domain();
    let seen = check_server_installation(app, login(&user)).await.unwrap();
    if seen["installed"] == false {
        let settings = EndpointSettings {
            camouflage_enabled: false,
            ..wizard_settings(true)
        };
        let made = deploy_server(app, login(&user), settings, false, 1).await;
        assert!(made.is_ok(), "{made:?}");
    }
    let mut params = login(&user);
    if std::env::var("TT_LAB_OVER_VPN").is_ok() {
        inside("cd /opt/trusttunnel && sed -i 's/^allow_private_network_connections = .*/allow_private_network_connections = true/' vpn.toml && systemctl restart trusttunnel");
        process();
        params.port = port_through_the_endpoint().await;
        trust_the_lab_at(params.port);
    }
    let mut proxy = TelegramProxy {
        app,
        params,
        path: String::new(),
    };
    let nothing_left = || {
        let left = "ls -d /etc/telemt /opt/telemt /bin/telemt /etc/systemd/system/telemt.service /var/lib/tt-mtproto /etc/nginx/tt-site.d /etc/nginx/conf.d/tt-web-proxy.conf 2>/dev/null; pgrep -l telemt; ufw status | grep MTProto; true";
        assert_eq!(inside(left), "");
    };

    let first = proxy.status().await;
    println!("{:?}", first.web);
    assert!(!first.installed && first.web.block.is_none());

    // Nobody asked for the proxy once the user has stopped the run that was to bring WEB.
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let stopped = telegram_proxy_set(app, proxy.params.clone(), WEB, None, None, cancel).await;
    assert_eq!(stopped, Err("MTPROTO_INSTALL_CANCELLED".into()));
    nothing_left();
    assert_eq!(asks_as("lab", "lab-pass"), "200");

    assert_eq!(proxy.set(BOTH).await, Ok(()));
    let both = proxy.is(BOTH, &[&name], "new, with both").await;
    let same_links = |status: &MtProtoStatus, kinds: Kinds, when: &str| {
        if kinds.mtproto {
            assert_eq!(status.proxy_link, both.proxy_link, "{when}");
        }
        if kinds.web {
            assert_eq!(status.web.link, both.web.link, "{when}");
        }
    };
    for (kinds, when) in [
        (WEB, "MTProto off"),
        (BOTH, "MTProto on again"),
        (MTPROTO, "WEB off"),
        (WEB, "one for the other"),
        (MTPROTO, "and back"),
        (BOTH, "both again"),
        (BOTH, "nothing to change"),
    ] {
        assert_eq!(proxy.set(kinds).await, Ok(()), "{when}");
        same_links(&proxy.is(kinds, &[&name], when).await, kinds, when);
    }

    // The buttons of the same window.
    let ssh = sign_in(&user).await;
    let stopped = mtproto_stop(app, &ssh, "127.0.0.1").await;
    assert_eq!(stopped.map(|status| status.active), Ok(false));
    let status = proxy.status().await;
    assert!(!status.active && status.web.on && status.web.link.is_none());
    let started = mtproto_start(app, &ssh, "127.0.0.1").await;
    assert_eq!(started.map(|status| status.active), Ok(true));
    same_links(&proxy.is(BOTH, &[&name], "started").await, BOTH, "started");
    let updated = mtproto_upgrade_alone(app, proxy.params.clone()).await;
    println!("updated: {:?}", updated.map(|status| status.telemt_version));
    same_links(&proxy.is(BOTH, &[&name], "updated").await, BOTH, "updated");

    // What WEB stands on goes, and one press brings it back.
    let removed = "rm /etc/nginx/tt-site.d/web-proxy.conf && systemctl reload nginx";
    for lost in ["site", "program", "files"] {
        match lost {
            "site" => {
                let off = camouflage_disable(app, proxy.params.clone()).await;
                assert_eq!(off.map(|s| s.status), Ok("off".into()));
            }
            "program" => {
                let back = update_sidecar(app, proxy.params.clone(), "1.3.1".into()).await;
                assert_eq!(back, Ok(()));
            }
            _ => assert_eq!(inside(removed), ""),
        }
        let status = proxy.status().await;
        println!("without {lost}: {:?}", status.web);
        assert_eq!((status.web.on, status.web.lost), (false, Some(lost)));
        assert_eq!(proxy.set(BOTH).await, Ok(()), "{lost}");
        same_links(&proxy.is(BOTH, &[&name], lost).await, BOTH, lost);
    }
    // Or it is given up.
    let back = update_sidecar(app, proxy.params.clone(), "1.3.1".into()).await;
    assert_eq!(back, Ok(()));
    assert_eq!(proxy.set(MTPROTO).await, Ok(()));
    let given_up = proxy.is(MTPROTO, &[&name], "given up").await;
    same_links(&given_up, MTPROTO, "given up");
    assert_eq!(given_up.web.needs, ["program"]);

    // The name of a relay comes into the link the next time WEB is switched on.
    let relay = "relay.example.org";
    let hosts = inside("cat /opt/trusttunnel/hosts.toml") + "\n";
    let with_relay = super::server_relay::add_relay_host(&hosts, relay).unwrap();
    let state = super::server_relay::render_state(&super::server_relay::RelayState {
        domain: relay.into(),
        address: "203.0.113.7".parse().unwrap(),
        port: 443,
        ready: true,
        cert_issued: false,
    });
    println!(
        "{}",
        inside(&format!(
            r#"set -e
            echo '127.0.0.1 {relay}' >> /etc/hosts
            L=/etc/letsencrypt/live/{relay}; mkdir -p $L /opt/trusttunnel/relay; cd /tmp
            openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout $L/privkey.pem -out r.csr -subj '/CN={relay}' 2>/dev/null
            printf 'subjectAltName=DNS:{relay}\n' > r.ext
            openssl x509 -req -in r.csr -CA /lab/ca.pem -CAkey /lab/ca.key -CAcreateserial -days 90 -extfile r.ext -out r.pem 2>/dev/null
            cat r.pem /lab/ca.pem > $L/fullchain.pem
            printf %s '{hosts}' | base64 -d > /opt/trusttunnel/hosts.toml
            printf %s '{state}' | base64 -d > /opt/trusttunnel/relay/state
            systemctl restart trusttunnel; echo relay"#,
            hosts = super::root_script::b64(&with_relay),
            state = super::root_script::b64(&state),
        ))
    );
    assert_eq!(proxy.set(BOTH).await, Ok(()));
    let over_relay = proxy.is(BOTH, &[&name, relay], "with a relay").await;
    let link = over_relay.web.link.unwrap();
    assert!(
        link.contains(&format!("server={relay}%2F{}&", proxy.path)),
        "{link}"
    );

    // The server alone brings everything back.
    let reboot = std::process::Command::new("docker")
        .args(["restart", "tt-lab-server"])
        .output();
    assert!(reboot.unwrap().status.success());
    inside(&format!("grep -q {relay} /etc/hosts || echo '127.0.0.1 {relay}' >> /etc/hosts; for i in $(seq 60); do ss -ltnH 'sport = :18080' | grep -q . && break; sleep 0.5; done"));
    proxy.is(BOTH, &[&name, relay], "after a reboot").await;

    // The proxy goes alone, then as a part of the protocol.
    assert_eq!(mtproto_uninstall_alone(app, login(&user)).await, Ok(()));
    nothing_left();
    let site = camouflage_get_status(app, &sign_in(&user).await).await;
    assert_eq!(site.map(|s| s.status), Ok("on_builtin".into()));
    assert_eq!(asks_as("lab", "lab-pass"), "200");
    assert_eq!(proxy.set(WEB).await, Ok(()));
    proxy.is(WEB, &[&name, relay], "new, WEB alone").await;
    assert_eq!(uninstall_server(app, login(&user), None).await, Ok(()));
    nothing_left();
    assert_eq!(
        inside("ls -d /opt/trusttunnel /var/www/tt-site* 2>/dev/null; true"),
        ""
    );
}
