//! Exercise the panel's SSH boundary without contacting servers or reading user data.
use super::server::server_ssh_key::generate_ssh_keypair;
use super::{bare_host_key_fingerprint, exec_command_quiet, signing_key};
use russh::keys::ssh_key::{Algorithm, PrivateKey, PublicKey};
use russh::keys::PublicKeyOrCertificate;
use russh::server::Server;
use russh::{client, server, Channel, ChannelId};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub(super) fn generated_key() -> PrivateKey {
    let generated = generate_ssh_keypair("compatibility-test").expect("generate panel key");
    russh::keys::decode_secret_key(&generated.private_pem, None)
        .expect("decode existing key format")
}

struct FixtureClient {
    expected_fingerprint: String,
}

impl client::Handler for FixtureClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(bare_host_key_fingerprint(key).as_deref() == Some(&self.expected_fingerprint))
    }
}

#[derive(Clone)]
struct FixtureServer {
    password: Arc<String>,
    authorized_key: Arc<PublicKey>,
    auth_attempts: Arc<AtomicUsize>,
    no_free_session: Arc<AtomicBool>,
}

impl server::Server for FixtureServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        self.clone()
    }
}

impl server::Handler for FixtureServer {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        self.auth_attempts.fetch_add(1, Ordering::SeqCst);
        Ok(
            if user == "operator" && password == self.password.as_str() {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        self.auth_attempts.fetch_add(1, Ordering::SeqCst);
        Ok(
            if user == "operator" && key.public_key.key_data() == self.authorized_key.key_data() {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.no_free_session.load(Ordering::SeqCst) {
            reply
                .reject(russh::ChannelOpenFailure::ResourceShortage)
                .await;
        } else {
            reply.accept().await;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let command = command
            .strip_prefix(super::SYSTEM_PATH.as_bytes())
            .expect("every command gets the path of the system folders");
        // `noisy-sudo-read` mimics a server whose `sudo` warns on stderr about its own host name
        // before the command's real output (LS-02): the warning comes first, then the answer.
        let noisy = command == b"noisy-sudo-read";
        if command == b"whoami" {
            session.channel_success(channel)?;
            session.extended_data(
                channel,
                1,
                b"sudo: unable to resolve host vps-1: Name or service not known\n".as_slice(),
            )?;
            session.data(channel, b"root\n".as_slice())?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            return Ok(());
        }
        if command != b"read-panel-status" && !noisy {
            session.channel_failure(channel)?;
            return Ok(());
        }
        session.channel_success(channel)?;
        if noisy {
            session.extended_data(
                channel,
                1,
                b"sudo: unable to resolve host vps-1: Name or service not known\n".as_slice(),
            )?;
            session.data(channel, b"active\n".as_slice())?;
            session.exit_status_request(channel, 0)?;
        } else {
            session.data(channel, b"panel-output\n".as_slice())?;
            session.extended_data(channel, 1, b"panel-diagnostic\n".as_slice())?;
            session.exit_status_request(channel, 7)?;
        }
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }
}

pub(super) struct LoopbackServer {
    pub(super) address: SocketAddr,
    pub(super) fingerprint: String,
    pub(super) password: Arc<String>,
    pub(super) auth_attempts: Arc<AtomicUsize>,
    pub(super) no_free_session: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl LoopbackServer {
    pub(super) async fn start(authorized_key: &PrivateKey) -> Self {
        Self::launch(authorized_key, |_| {}).await
    }

    /// A server that hangs up on a client it has heard nothing from for `patience`.
    pub(super) async fn start_with_patience(
        authorized_key: &PrivateKey,
        patience: Duration,
    ) -> Self {
        Self::launch(authorized_key, |config| {
            config.inactivity_timeout = Some(patience);
        })
        .await
    }

    /// A server that says goodbye to a login that comes after `attempts` wrong ones.
    pub(super) async fn start_with_attempts(authorized_key: &PrivateKey, attempts: usize) -> Self {
        Self::launch(authorized_key, |config| config.max_auth_attempts = attempts).await
    }

    async fn launch(authorized_key: &PrivateKey, adjust: impl FnOnce(&mut server::Config)) -> Self {
        let host_key = generated_key();
        let fingerprint = host_key
            .public_key()
            .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
            .to_string();
        let password = Arc::new(uuid::Uuid::new_v4().to_string());
        let auth_attempts = Arc::new(AtomicUsize::new(0));
        let no_free_session = Arc::new(AtomicBool::new(false));
        let mut handler = FixtureServer {
            password: password.clone(),
            authorized_key: Arc::new(authorized_key.public_key().clone()),
            auth_attempts: auth_attempts.clone(),
            no_free_session: no_free_session.clone(),
        };
        let mut config = server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        };
        adjust(&mut config);
        // Modern servers need RSA SHA-2. The panel must negotiate it for existing keys.
        config
            .preferred
            .key
            .to_mut()
            .retain(|algorithm| !matches!(algorithm, Algorithm::Rsa { hash: None }));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback fixture");
        let address = listener.local_addr().expect("read fixture port");
        let task = tokio::spawn(async move {
            let _ = handler.run_on_socket(Arc::new(config), &listener).await;
        });
        Self {
            address,
            fingerprint,
            password,
            auth_attempts,
            no_free_session,
            task,
        }
    }

    async fn connect(&self) -> client::Handle<FixtureClient> {
        timeout(
            Duration::from_secs(10),
            client::connect(
                Arc::new(client::Config::default()),
                self.address,
                FixtureClient {
                    expected_fingerprint: self.fingerprint.clone(),
                },
            ),
        )
        .await
        .expect("SSH handshake timed out")
        .expect("connect to recognized host")
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The way to a server. Once it is cut the connection looks open to both ends, and nothing that is
/// sent arrives.
pub(super) struct WayToServer {
    pub(super) address: SocketAddr,
    is_cut: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl WayToServer {
    pub(super) async fn to(server: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind the way");
        let address = listener.local_addr().expect("read its port");
        let is_cut = Arc::new(AtomicBool::new(false));
        let cut = is_cut.clone();
        let task = tokio::spawn(async move {
            let (near, _) = listener.accept().await.expect("one client");
            let far = TcpStream::connect(server).await.expect("the server");
            let ((from_near, to_near), (from_far, to_far)) = (near.into_split(), far.into_split());
            tokio::join!(
                carry(from_near, to_far, &cut),
                carry(from_far, to_near, &cut)
            );
        });
        Self {
            address,
            is_cut,
            task,
        }
    }

    pub(super) fn cut(&self) {
        self.is_cut.store(true, Ordering::SeqCst);
    }
}

impl Drop for WayToServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn carry(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, is_cut: &AtomicBool) {
    let mut data = [0; 16 * 1024];
    while let Ok(read @ 1..) = from.read(&mut data).await {
        if !is_cut.load(Ordering::SeqCst) && to.write_all(&data[..read]).await.is_err() {
            return;
        }
    }
}

async fn assert_panel_output(handle: &client::Handle<FixtureClient>) {
    let (output, status) = timeout(
        Duration::from_secs(10),
        exec_command_quiet(handle, "read-panel-status"),
    )
    .await
    .expect("panel command timed out")
    .expect("receive panel command result");
    // LS-P2: the quiet exec returns stdout only. A diagnostic on stderr never mixes into the text
    // the callers parse.
    assert_eq!(output, "panel-output\n");
    assert_eq!(status, 7);
}

#[test]
fn stored_host_fingerprints_survive_the_library_upgrade() {
    let generated =
        generate_ssh_keypair("previously-saved-host").expect("generate existing key format");
    let parsed =
        russh::keys::decode_secret_key(&generated.private_pem, None).expect("parse existing key");
    let offered = PublicKeyOrCertificate::from(parsed.public_key().clone());
    assert_eq!(
        bare_host_key_fingerprint(&offered),
        Some(generated.fingerprint)
    );
}

#[test]
fn host_certificates_are_not_silently_trusted_as_saved_keys() {
    let signing =
        ssh_key::PrivateKey::random(&mut ssh_key::rand_core::OsRng, ssh_key::Algorithm::Ed25519)
            .expect("generate fixture certificate signer");
    let mut builder = ssh_key::certificate::Builder::new(
        vec![1; 32],
        signing.public_key().key_data().clone(),
        0,
        2_000_000_000,
    )
    .expect("build synthetic host certificate");
    builder
        .cert_type(ssh_key::certificate::CertType::Host)
        .expect("host certificate type");
    builder
        .valid_principal("localhost")
        .expect("fixture principal");
    let encoded = builder
        .sign(&signing)
        .expect("sign fixture certificate")
        .to_openssh()
        .expect("encode certificate");
    let certificate =
        russh::keys::ssh_key::Certificate::from_openssh(&encoded).expect("parse certificate");
    assert!(bare_host_key_fingerprint(&PublicKeyOrCertificate::Certificate(certificate)).is_none());
}

#[tokio::test]
async fn password_login_preserves_panel_output_and_exit_status() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let mut handle = fixture.connect().await;
    let result = handle
        .authenticate_password("operator", fixture.password.as_str())
        .await
        .expect("password exchange");
    assert!(matches!(result, client::AuthResult::Success));
    assert_panel_output(&handle).await;
}

#[tokio::test]
async fn a_sudo_warning_on_stderr_never_reaches_the_parsed_output() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let mut handle = fixture.connect().await;
    let result = handle
        .authenticate_password("operator", fixture.password.as_str())
        .await
        .expect("password exchange");
    assert!(matches!(result, client::AuthResult::Success));
    let (output, status) = timeout(
        Duration::from_secs(10),
        exec_command_quiet(&handle, "noisy-sudo-read"),
    )
    .await
    .expect("noisy command timed out")
    .expect("receive noisy command result");
    assert_eq!(output, "active\n");
    assert_eq!(status, 0);
}

#[tokio::test]
async fn the_quiet_root_probe_reads_whoami_without_the_sudo_warning() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let mut handle = fixture.connect().await;
    let result = handle
        .authenticate_password("operator", fixture.password.as_str())
        .await
        .expect("password exchange");
    assert!(matches!(result, client::AuthResult::Success));
    let sudo = timeout(Duration::from_secs(10), super::quiet_sudo(&handle))
        .await
        .expect("root probe timed out");
    assert_eq!(sudo, "", "a root session needs no sudo prefix");
}

#[test]
fn every_root_probe_is_quiet() {
    // LS-11 (D-29): `whoami` prints the SSH account name, the user's typed text. The probe must
    // never echo it through `emit_log` (stderr, the `deploy-log` event, app.log).
    let normalise = |text: &str| text.split_whitespace().collect::<String>();
    let body_of = |source: &str, signature: &str| {
        let source = source.replace("\r\n", "\n");
        let rest = source
            .split(signature)
            .nth(1)
            .unwrap_or_else(|| panic!("{signature} missing"))
            .to_string();
        normalise(rest.split("\n}\n").next().unwrap_or_default())
    };
    let module = include_str!("mod.rs");
    let detect = body_of(module, "pub async fn detect_sudo(");
    assert!(detect.contains("quiet_sudo(handle)"), "{detect}");
    assert!(!detect.contains("exec_command(handle"), "{detect}");
    let quiet = body_of(module, "async fn quiet_sudo<");
    assert!(
        quiet.contains("exec_command_quiet(handle,\"whoami\")"),
        "{quiet}"
    );
    let report = normalise(include_str!("../incident_report.rs"));
    assert!(
        !report.contains("asyncfnquiet_sudo("),
        "the report uses the shared probe"
    );
    let journal = normalise(include_str!("server/server_journal.rs"));
    assert!(!journal.contains("detect_sudo("), "server_journal.rs");
}

#[tokio::test]
async fn incorrect_password_is_rejected() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let mut handle = fixture.connect().await;
    let result = handle
        .authenticate_password("operator", uuid::Uuid::new_v4().to_string())
        .await
        .expect("password exchange");
    assert!(!matches!(result, client::AuthResult::Success));
}

#[tokio::test]
async fn existing_generated_key_can_authenticate_and_read_the_panel() {
    let key = generated_key();
    let fixture = LoopbackServer::start(&key).await;
    let mut handle = fixture.connect().await;
    let key = signing_key(&handle, key)
        .await
        .expect("prepare existing key");
    let result = handle
        .authenticate_publickey("operator", key)
        .await
        .expect("public-key exchange");
    assert!(matches!(result, client::AuthResult::Success));
    assert_panel_output(&handle).await;
}

#[tokio::test]
async fn existing_rsa_key_negotiates_sha2_authentication() {
    let key = PrivateKey::random(&mut rand_0_10::rng(), Algorithm::Rsa { hash: None })
        .expect("generate RSA fixture");
    let fixture = LoopbackServer::start(&key).await;
    let mut handle = fixture.connect().await;
    let key = signing_key(&handle, key)
        .await
        .expect("negotiate RSA signature");
    assert!(
        key.hash_alg().is_some(),
        "RSA must use a negotiated SHA-2 signature"
    );
    let result = handle
        .authenticate_publickey("operator", key)
        .await
        .expect("RSA exchange");
    assert!(matches!(result, client::AuthResult::Success));
    assert_panel_output(&handle).await;
}

#[tokio::test]
async fn unrecognized_client_key_is_rejected() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let mut handle = fixture.connect().await;
    let key = signing_key(&handle, generated_key())
        .await
        .expect("prepare unrecognized key");
    let result = handle
        .authenticate_publickey("operator", key)
        .await
        .expect("public-key exchange");
    assert!(!matches!(result, client::AuthResult::Success));
}

#[tokio::test]
async fn changed_host_key_is_rejected_before_sending_credentials() {
    let fixture = LoopbackServer::start(&generated_key()).await;
    let other_host = generate_ssh_keypair("different-host").expect("generate replacement host");
    let result = timeout(
        Duration::from_secs(10),
        client::connect(
            Arc::new(client::Config::default()),
            fixture.address,
            FixtureClient {
                expected_fingerprint: other_host.fingerprint,
            },
        ),
    )
    .await
    .expect("host-key rejection timed out");
    assert!(result.is_err());
    assert_eq!(fixture.auth_attempts.load(Ordering::SeqCst), 0);
}
