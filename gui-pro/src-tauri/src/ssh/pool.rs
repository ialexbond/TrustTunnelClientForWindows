use super::{
    open_session_with_retry, pinned_fingerprint, restart, ssh_connect_verified, vpn_change,
    ConnectLimits, SshHandler, SshParams, PANEL_LIMITS,
};
use russh::client;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex as TokioMutex};
use tokio::time::Instant;

/// The app closed the connection itself: the panel let go of its server. Never to be tried again,
/// because that would log in to a server the user has just left.
const CLOSED: &str = "SSH_CONNECTION_CLOSED";

struct CachedSsh<C> {
    key: String,
    /// The fingerprint the connection's server key was verified with (G-38-14). `None` never
    /// matches a pin, so such an entry is not reused.
    verified_fingerprint: Option<String>,
    /// When the server was last known to be at the other end.
    alive: Instant,
    conn: C,
}

/// The last attempt that came to nothing.
struct Failed {
    key: String,
    at: Instant,
    error: String,
}

/// What the pin store says for one host right now: `Ok(None)` = no pin, `Err` = unreadable.
type PinState = Result<Option<String>, &'static str>;

/// Outcome of a cache lookup. `Miss` carries the entry that was dropped (if any) so the caller can
/// close its connection.
#[derive(Debug, PartialEq, Eq)]
enum Reuse<C> {
    Hit(C),
    Miss(Option<C>),
}

/// The single slot, generic over the connection type so the reuse rules are unit-testable without
/// a live SSH session (a russh handle cannot be faked).
struct Cache<C> {
    slot: Option<CachedSsh<C>>,
    failed: Option<Failed>,
}

impl<C> Default for Cache<C> {
    fn default() -> Self {
        Self {
            slot: None,
            failed: None,
        }
    }
}

impl<C: Clone> Cache<C> {
    fn store(&mut self, key: String, verified_fingerprint: Option<String>, conn: C) {
        self.slot = Some(CachedSsh {
            key,
            verified_fingerprint,
            alive: Instant::now(),
            conn,
        });
    }

    fn fail(&mut self, key: String, error: &str) {
        self.failed = Some(Failed {
            key,
            at: Instant::now(),
            error: error.to_string(),
        });
    }

    /// The commands of a panel queue for one connection. What the attempt before them came to is
    /// the answer to everybody who has waited for it: with an attempt of its own for each, ten
    /// cards waited minutes for a server that is silent, and offered it a wrong password ten times.
    fn failure_since(&self, key: &str, asked: Instant) -> Option<String> {
        self.failed
            .as_ref()
            .filter(|failed| failed.key == key && asked <= failed.at)
            .map(|failed| failed.error.clone())
    }

    /// Nobody has heard from the server since `moment`.
    fn silent_since(&self, moment: Instant) -> bool {
        self.slot
            .as_ref()
            .is_some_and(|cached| cached.alive < moment)
    }

    fn heard(&mut self) {
        if let Some(cached) = self.slot.as_mut() {
            cached.alive = Instant::now();
        }
    }

    /// Drops the cached entry and hands its connection back to close.
    fn clear(&mut self) -> Option<C> {
        self.slot.take().map(|cached| cached.conn)
    }

    /// Reuse the entry only when it is for the same server and credentials, still open, and its
    /// verified fingerprint still equals the pin (G-38-14, T-38-70). A changed or removed pin, an
    /// unreadable pin store or a missing verified fingerprint drops the entry, so the next connect
    /// runs a fresh handshake and the normal key check. `pin` is read only for an otherwise
    /// reusable entry.
    fn lookup(
        &mut self,
        key: &str,
        is_closed: impl Fn(&C) -> bool,
        pin: impl FnOnce() -> PinState,
    ) -> Reuse<C> {
        let Some(cached) = self.slot.as_ref() else {
            return Reuse::Miss(None);
        };
        if cached.key == key && !is_closed(&cached.conn) {
            let still_pinned = matches!(
                (cached.verified_fingerprint.as_deref(), pin()),
                (Some(verified), Ok(Some(current))) if verified == current
            );
            if still_pinned {
                return Reuse::Hit(cached.conn.clone());
            }
        }
        Reuse::Miss(self.clear())
    }
}

/// One-way, NON-secret digest of the auth-determining material (WR-02 / D-11).
///
/// The pool cache key was `host:port:ssh_user` only, so a changed
/// password / key / auth method on the SAME host:port:user would silently
/// reuse a connection opened with the OLD credential. Folding this fingerprint
/// into the key means any credential change produces a DIFFERENT key, forcing a
/// fresh connection — the stale-credential socket is never handed back.
///
/// It digests the password (and key material), so it is effectively a secret
/// derivative: D-29 forbids it from ever reaching a log sink. There is no
/// `eprintln!` / `println!` / `emit_log` of `key` or this fingerprint anywhere
/// in this module, and a static-grep test below enforces that invariant.
///
/// `DefaultHasher` is intentional: this is a cache DISCRIMINATOR, not a security
/// primitive. Collision resistance against an attacker is irrelevant — we only
/// need "different credential ⇒ different string". No new crate is pulled in.
fn auth_fingerprint(params: &SshParams) -> String {
    let mut h = DefaultHasher::new();
    // Hash each field with its own write so e.g. ("a", "bc") and ("ab", "c")
    // do not collide — the per-field Hash impl length-prefixes the bytes.
    params.auth_method.as_deref().unwrap_or("").hash(&mut h);
    params.ssh_password.hash(&mut h);
    params.key_path.as_deref().unwrap_or("").hash(&mut h);
    params.key_data.as_deref().unwrap_or("").hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Single-slot SSH connection pool for server management commands.
///
/// Reuses one persistent SSH connection per server, eliminating 200-500ms
/// TCP+auth overhead per request. Keepalive packets prevent SSH timeout.
pub struct SshPool {
    inner: Arc<TokioMutex<Cache<Arc<client::Handle<SshHandler>>>>>,
    /// Told when the panel lets go of its server.
    closed: watch::Sender<()>,
    limits: ConnectLimits,
}

impl Default for SshPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Says goodbye. A connection that is cut on the way may take no message any more, and nobody has to
/// wait for that.
pub(crate) async fn close(handle: &client::Handle<SshHandler>) {
    let goodbye = handle.disconnect(russh::Disconnect::ByApplication, "", "en");
    tokio::time::timeout(Duration::from_secs(1), goodbye)
        .await
        .ok();
}

async fn unless_closed<T>(
    mut closed: watch::Receiver<()>,
    connection: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = closed.changed() => Err(CLOSED.to_string()),
        answer = connection => answer,
    }
}

impl SshPool {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TokioMutex::new(Cache::default())),
            closed: watch::Sender::new(()),
            limits: PANEL_LIMITS,
        }
    }

    /// Get or create a connection for the given SSH params.
    /// Reuses existing connection if same server and still alive.
    /// Disconnects old connection when switching to a different server.
    pub async fn acquire(
        &self,
        params: &SshParams,
        app: Option<tauri::AppHandle>,
    ) -> Result<Arc<client::Handle<SshHandler>>, String> {
        unless_closed(self.closed.subscribe(), self.connection(params, app)).await
    }

    async fn connection(
        &self,
        params: &SshParams,
        app: Option<tauri::AppHandle>,
    ) -> Result<Arc<client::Handle<SshHandler>>, String> {
        let asked = Instant::now();
        // WR-02 / D-11: append a non-secret auth digest. A changed credential on
        // the same host:port:user yields a new key → a fresh connection, never
        // reuse of the old-credential pooled socket. The fingerprint MUST NEVER
        // be logged (it digests the password — D-29); do not add any print of `key`.
        let key = format!(
            "{}:{}:{}:{}",
            params.host,
            params.port,
            params.ssh_user,
            auth_fingerprint(params)
        );
        // A restart of the endpoint may cut the connection that asked for it.
        restart::after_the_cut().await;
        let mut guard = self.inner.lock().await;
        if let Some(error) = guard.failure_since(&key, asked) {
            return Err(error);
        }

        // Reuse only a live connection for the same server whose verified fingerprint still equals
        // the pin; anything else is closed and replaced by a fresh handshake (G-38-14).
        match guard.lookup(
            &key,
            |handle| handle.is_closed(),
            || pinned_fingerprint(&params.host, params.port),
        ) {
            Reuse::Hit(handle) => {
                let cut = restart::last_cut().max(vpn_change::last_cut());
                if !cut.is_some_and(|cut| guard.silent_since(cut)) {
                    return Ok(handle);
                }
                if restart::still_answers(&handle).await {
                    guard.heard();
                    return Ok(handle);
                }
                guard.clear();
                close(&handle).await;
            }
            Reuse::Miss(Some(old)) => close(&old).await,
            Reuse::Miss(None) => {}
        }

        // Create new connection
        let connected = ssh_connect_verified(
            &params.host,
            params.port,
            &params.ssh_user,
            &params.ssh_password,
            params.key_path.as_deref(),
            params.key_data.as_deref(),
            params.auth_method.as_deref(),
            app,
            self.limits,
        )
        .await;
        let (handle, verified_fingerprint) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                guard.fail(key, &error);
                return Err(error);
            }
        };

        let arc = Arc::new(handle);
        Self::spawn_keepalive(Arc::clone(&arc));

        guard.store(key, verified_fingerprint, Arc::clone(&arc));

        Ok(arc)
    }

    /// Lets go of the server at once: the connection is closed, and whoever still waits for one gets
    /// `SSH_CONNECTION_CLOSED`. An attempt that is under way holds the slot, so without that the
    /// user who wants to leave would wait for it, and for every attempt queued behind it.
    pub async fn invalidate(&self) {
        self.closed.send_replace(());
        self.renew().await;
    }

    /// The next command gets a new connection. Whoever waits for one is not disturbed.
    pub async fn renew(&self) {
        let old = self.inner.lock().await.clear();
        if let Some(old) = old {
            close(&old).await;
        }
    }

    /// Spawn a background task that keeps the connection alive every 60s.
    /// Opens a lightweight SSH channel as a heartbeat probe.
    /// Self-terminates when the handle is closed or probe fails.
    fn spawn_keepalive(handle: Arc<client::Handle<SshHandler>>) {
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                if handle.is_closed() {
                    break;
                }
                // Open a session channel as keepalive probe, then drop it.
                // Use the retry helper so a single transient ChannelOpenFailure
                // (e.g. from a concurrent panel-mount storm) does not kill the
                // keepalive loop and force a full reconnect on the next command.
                match open_session_with_retry(&handle).await {
                    Ok(channel) => {
                        channel.close().await.ok();
                    }
                    Err(_) => break,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build SshParams with the given auth-determining fields. host/port/user are
    /// fixed so tests isolate the auth component of the cache key.
    fn params(
        password: &str,
        auth_method: Option<&str>,
        key_path: Option<&str>,
        key_data: Option<&str>,
    ) -> SshParams {
        SshParams {
            host: "10.0.0.1".into(),
            port: 22,
            ssh_user: "root".into(),
            ssh_password: password.into(),
            key_path: key_path.map(str::to_string),
            key_data: key_data.map(str::to_string),
            auth_method: auth_method.map(str::to_string),
        }
    }

    fn cache_key(p: &SshParams) -> String {
        // Mirror the construction in `acquire` so the test exercises the real key shape.
        format!(
            "{}:{}:{}:{}",
            p.host,
            p.port,
            p.ssh_user,
            auth_fingerprint(p)
        )
    }

    #[test]
    fn fingerprint_changes_when_password_changes() {
        let a = auth_fingerprint(&params("old-pass", None, None, None));
        let b = auth_fingerprint(&params("new-pass", None, None, None));
        assert_ne!(
            a, b,
            "a changed password must yield a different fingerprint"
        );
    }

    #[test]
    fn fingerprint_changes_when_auth_method_changes() {
        let a = auth_fingerprint(&params("p", Some("password"), None, None));
        let b = auth_fingerprint(&params("p", Some("key"), None, None));
        assert_ne!(
            a, b,
            "a changed auth method must yield a different fingerprint"
        );
    }

    #[test]
    fn fingerprint_changes_when_key_path_or_key_data_changes() {
        let base = auth_fingerprint(&params("p", Some("key"), None, None));
        let path_changed =
            auth_fingerprint(&params("p", Some("key"), Some("/keys/id_ed25519"), None));
        let data_changed = auth_fingerprint(&params(
            "p",
            Some("key"),
            None,
            Some("-----BEGIN OPENSSH PRIVATE KEY-----"),
        ));
        assert_ne!(
            base, path_changed,
            "a changed key_path must yield a different fingerprint"
        );
        assert_ne!(
            base, data_changed,
            "a changed key_data must yield a different fingerprint"
        );
        assert_ne!(
            path_changed, data_changed,
            "key_path vs key_data must not collide"
        );
    }

    #[test]
    fn fingerprint_is_stable_for_identical_auth() {
        let a = auth_fingerprint(&params("same", Some("key"), Some("/k"), Some("data")));
        let b = auth_fingerprint(&params("same", Some("key"), Some("/k"), Some("data")));
        assert_eq!(a, b, "identical auth material must be deterministic");
    }

    #[test]
    fn cache_key_differs_for_same_host_port_user_but_different_password() {
        // WR-02 core invariant: same server identity, changed credential ⇒ no stale reuse.
        let a = cache_key(&params("old-pass", Some("password"), None, None));
        let b = cache_key(&params("new-pass", Some("password"), None, None));
        assert_ne!(
            a, b,
            "changed password on same host:port:user must produce a different cache key"
        );
    }

    #[test]
    fn d29_fingerprint_does_not_contain_cleartext_secret() {
        // The fingerprint is a hex digest, so it can never embed the cleartext.
        let secret = "S3cr3t-P@ssw0rd-Recognizable";
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----recognizable-body";
        let fp = auth_fingerprint(&params(secret, Some("key"), Some("/keys/id"), Some(pem)));
        assert!(
            !fp.contains(secret),
            "fingerprint must not leak the cleartext password"
        );
        assert!(
            !fp.contains(pem),
            "fingerprint must not leak the cleartext key material"
        );
        // It is purely lowercase hex of fixed width.
        assert_eq!(
            fp.len(),
            16,
            "DefaultHasher digest is rendered as 16 hex chars"
        );
        assert!(
            fp.chars().all(|c| c.is_ascii_hexdigit()),
            "fingerprint must be hex only"
        );
    }

    #[test]
    fn d29_no_log_sink_references_key_or_fingerprint() {
        // Static-grep over the module BODY (comments + tests stripped): no log sink
        // (`emit_log` / `eprintln!` / `println!` / `tracing`) may reference the
        // `key` cache identifier or the `auth_fingerprint` output. Modeled on the
        // server_update.rs `d29_invariant_*` static-grep tests.
        let source = include_str!("./pool.rs");
        let body = strip_comments_and_tests(source);

        let log_sinks = [
            "emit_log",
            "eprintln!",
            "println!",
            "tracing::",
            "log::",
            "dbg!",
        ];
        for line in body.lines() {
            let has_sink = log_sinks.iter().any(|s| line.contains(s));
            if !has_sink {
                continue;
            }
            assert!(
                !line.contains("key")
                    && !line.contains("auth_fingerprint")
                    && !line.contains("fingerprint"),
                "D-29 violation: a log sink references the cache key or fingerprint. Line: {}",
                line.trim()
            );
        }
    }

    // ── A server that takes the connection and then says nothing ──

    struct Silent {
        params: SshParams,
        /// How many connections it was asked for.
        asked: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Silent {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn silent_server() -> Silent {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let task = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                open.push(connection);
            }
        });
        let params = SshParams {
            host: "127.0.0.1".into(),
            port,
            ..params("p", None, None, None)
        };
        Silent {
            params,
            asked,
            task,
        }
    }

    impl Silent {
        fn asked(&self) -> usize {
            self.asked.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn is_asked(&self) {
            while self.asked() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    /// Ten cards of a panel ask for the connection at once.
    async fn ten_commands(pool: &SshPool, params: &SshParams) -> Vec<Option<String>> {
        let ask = || async { pool.acquire(params, None).await.err() };
        futures_util::future::join_all((0..10).map(|_| ask())).await
    }

    #[tokio::test]
    async fn whoever_leaves_waits_for_no_attempt() {
        let server = silent_server().await;
        let pool = SshPool::new();
        let started = Instant::now();
        let leaves = async {
            server.is_asked().await;
            pool.invalidate().await;
        };
        let (answers, ()) = tokio::join!(ten_commands(&pool, &server.params), leaves);
        assert!(
            answers.iter().all(|e| e.as_deref() == Some(CLOSED)),
            "{answers:?}"
        );
        assert_eq!(server.asked(), 1, "nobody goes on after that");
        assert!(started.elapsed() < Duration::from_secs(5));
        // It ends what was asked for before it, and nothing that comes later.
        let next = unless_closed(pool.closed.subscribe(), async { Ok(7) }).await;
        assert_eq!(next, Ok(7));
    }

    #[tokio::test]
    async fn one_attempt_answers_everybody_who_waited_for_it() {
        let server = silent_server().await;
        let pool = SshPool {
            limits: ConnectLimits {
                network: Duration::from_millis(300),
                ..PANEL_LIMITS
            },
            ..SshPool::new()
        };
        let answers = ten_commands(&pool, &server.params).await;
        let silence = format!("SSH_TIMEOUT|127.0.0.1:{}", server.params.port);
        assert!(
            answers.iter().all(|e| e.as_deref() == Some(&*silence)),
            "{answers:?}"
        );
        assert_eq!(server.asked(), 1);
        // Asked again, the server gets another chance.
        assert_eq!(
            pool.acquire(&server.params, None).await.err(),
            Some(silence)
        );
        assert_eq!(server.asked(), 2);
    }

    #[test]
    fn a_failure_is_no_answer_for_another_login_or_a_later_question() {
        let mut cache = Cache::<u32>::default();
        let asked = Instant::now();
        assert_eq!(cache.failure_since("k", asked), None);
        cache.fail("k".to_string(), "SSH_PASSWORD_REJECTED");
        let refused = Some("SSH_PASSWORD_REJECTED".to_string());
        assert_eq!(cache.failure_since("k", asked), refused);
        assert_eq!(cache.failure_since("another", asked), None);
        let later = Instant::now() + Duration::from_millis(1);
        assert_eq!(cache.failure_since("k", later), None);
    }

    // ── G-38-14: disconnect and a changed pin both end reuse ──

    fn cached(key: &str, verified: Option<&str>, conn: u32) -> Cache<u32> {
        let mut cache = Cache::default();
        cache.store(key.to_string(), verified.map(str::to_string), conn);
        cache
    }

    fn pinned(fp: &str) -> PinState {
        Ok(Some(fp.to_string()))
    }

    #[test]
    fn a_live_entry_with_an_unchanged_pin_is_reused() {
        let mut cache = cached("k", Some("SHA256:aaa"), 7);
        let hit = cache.lookup("k", |_| false, || pinned("SHA256:aaa"));
        assert_eq!(hit, Reuse::Hit(7));
    }

    #[test]
    fn after_a_disconnect_the_next_get_makes_a_new_connection() {
        let mut cache = cached("k", Some("SHA256:aaa"), 7);
        let dropped = cache.clear();
        assert_eq!(
            dropped,
            Some(7),
            "the old connection is handed back to close"
        );
        let next = cache.lookup("k", |_| false, || pinned("SHA256:aaa"));
        assert_eq!(next, Reuse::Miss(None), "nothing left to reuse");
    }

    #[test]
    fn a_connection_is_asked_once_after_a_restart() {
        let mut cache = cached("key", Some("fp"), 1);
        let cut = Instant::now() + Duration::from_millis(5);
        assert!(cache.silent_since(cut), "it was last heard before the cut");
        std::thread::sleep(Duration::from_millis(10));
        cache.heard();
        assert!(!cache.silent_since(cut));
        cache.clear();
        assert!(!cache.silent_since(cut), "nothing to ask");
    }

    #[test]
    fn an_entry_whose_pin_changed_is_dropped_not_reused() {
        let mut cache = cached("k", Some("SHA256:aaa"), 7);
        let next = cache.lookup("k", |_| false, || pinned("SHA256:edited"));
        assert_eq!(
            next,
            Reuse::Miss(Some(7)),
            "the stale connection is returned to close"
        );
        assert_eq!(
            cache.lookup("k", |_| false, || pinned("SHA256:aaa")),
            Reuse::Miss(None)
        );
    }

    #[test]
    fn an_entry_whose_pin_was_removed_is_dropped() {
        let mut cache = cached("k", Some("SHA256:aaa"), 7);
        let next = cache.lookup("k", |_| false, || Ok(None));
        assert_eq!(next, Reuse::Miss(Some(7)));
    }

    #[test]
    fn an_unreadable_pin_store_on_reuse_drops_the_entry() {
        let mut cache = cached("k", Some("SHA256:aaa"), 7);
        let next = cache.lookup("k", |_| false, || Err("SSH_KNOWN_HOSTS_UNREADABLE"));
        assert_eq!(next, Reuse::Miss(Some(7)));
    }

    #[test]
    fn an_entry_without_a_verified_fingerprint_is_never_reused() {
        let mut cache = cached("k", None, 7);
        let next = cache.lookup("k", |_| false, || pinned("SHA256:aaa"));
        assert_eq!(next, Reuse::Miss(Some(7)));
    }

    #[test]
    fn a_closed_or_other_server_entry_is_dropped_without_reading_the_pin() {
        let mut closed = cached("k", Some("SHA256:aaa"), 7);
        let next = closed.lookup("k", |_| true, || panic!("pin must not be read"));
        assert_eq!(next, Reuse::Miss(Some(7)));
        let mut other = cached("k", Some("SHA256:aaa"), 8);
        let next = other.lookup("other", |_| false, || panic!("pin must not be read"));
        assert_eq!(next, Reuse::Miss(Some(8)));
    }

    /// Strip line/block comments and the `#[cfg(test)]` module so the static-grep
    /// scans only operational code (mirrors server_update.rs helper).
    fn strip_comments_and_tests(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut i = 0;
        let cutoff = src.find("#[cfg(test)]").unwrap_or(src.len());

        while i < cutoff {
            let c = bytes[i] as char;
            // Line comment `// ...` (includes `///` and `//!`)
            if c == '/' && i + 1 < cutoff && bytes[i + 1] as char == '/' {
                while i < cutoff && bytes[i] as char != '\n' {
                    i += 1;
                }
                continue;
            }
            // Block comment `/* ... */`
            if c == '/' && i + 1 < cutoff && bytes[i + 1] as char == '*' {
                i += 2;
                while i + 1 < cutoff && !(bytes[i] as char == '*' && bytes[i + 1] as char == '/') {
                    i += 1;
                }
                i = (i + 2).min(cutoff);
                continue;
            }
            out.push(c);
            i += 1;
        }
        out
    }
}
