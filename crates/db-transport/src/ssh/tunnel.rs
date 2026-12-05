//! Shared SSH connection, per-session channels, local forwards.
//!
//! * [`SshTunnel::connect`] dials `hops[0]` over TCP, then every following hop
//!   through a `direct-tcpip` channel of the previous hop's session, so the
//!   whole chain is ONE TCP connection to the entry host (`Q3`
//!   `InvSingleSharedTunnelPerProfile`).
//! * Host keys are verified for EVERY hop inside russh's `check_server_key`
//!   through [`HostKeyVerifier`]; a [`HostKeyVerdict::Reject`] aborts the
//!   handshake with [`SshError::HostKeyRejected`]. There is no bypass path.
//! * Every DB connection is its own `direct-tcpip` channel on the last hop;
//!   open channels are counted in [`SshTunnel::active_channels`] so the
//!   caller can honour `InvNoCloseTunnelWithActiveSessions`.
//! * `hop_index` in errors, secret requests and host-key checks is the
//!   0-based index into [`SshTunnelConfig::hops`].

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use db_core::driver::{BoxFuture, Endpoint};
use russh::client::{self, AuthResult, Handle};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelStream, Disconnect};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::keys::{decode_private_key, host_key_fingerprint, key_is_encrypted};
use super::{
    HostKeyCheck, HostKeyFingerprint, HostKeyVerdict, HostKeyVerifier, SharedAgentProvider,
    SshAuthMethod, SshError, SshHop, SshSecretKind, SshSecretRequest, SshSecretSource,
    SshTunnelConfig,
};
use crate::{BoxTransportStream, Transport, TransportError};

/// Number of unanswered keepalives before russh drops the connection.
const KEEPALIVE_MAX: usize = 3;
/// Minimum time budget for agent signing (the agent may ask the user to
/// confirm the use of a key).
const AGENT_SIGN_TIMEOUT: Duration = Duration::from_secs(60);

// =============================================================================
// Host-key verification (per hop)
// =============================================================================

/// Shared between a hop's russh handler and the connecting task.
#[derive(Default)]
struct HostKeyProbe {
    /// Fingerprint accepted during the initial key exchange.
    accepted: Mutex<Option<HostKeyFingerprint>>,
    /// Fingerprint the verifier rejected (or a re-key presented a new key).
    rejected: AtomicBool,
    /// `true` while the verifier (possibly a user prompt) is running.
    verifying: AtomicBool,
    /// Total milliseconds spent inside the verifier (excluded from the
    /// handshake timeout so a fingerprint prompt cannot time out).
    verify_ms: AtomicU64,
    /// Number of times the verifier was consulted (tests/diagnostics).
    checks: AtomicUsize,
}

impl HostKeyProbe {
    fn accepted(&self) -> Option<HostKeyFingerprint> {
        self.accepted.lock().map(|g| g.clone()).unwrap_or(None)
    }

    fn paused(&self) -> Duration {
        Duration::from_millis(self.verify_ms.load(Ordering::Acquire))
    }
}

/// russh client handler for one hop: host-key verification only.
struct HopHandler {
    hop_index: usize,
    host: String,
    port: u16,
    verifier: Arc<dyn HostKeyVerifier>,
    probe: Arc<HostKeyProbe>,
}

impl client::Handler for HopHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = host_key_fingerprint(server_public_key);
        // A re-key on an already-verified session may only present the key
        // that was accepted at connect time.
        if let Some(accepted) = self.probe.accepted() {
            let same = accepted == fingerprint;
            if !same {
                self.probe.rejected.store(true, Ordering::Release);
            }
            return Ok(same);
        }
        self.probe.checks.fetch_add(1, Ordering::AcqRel);
        self.probe.verifying.store(true, Ordering::Release);
        let started = Instant::now();
        let verdict = self
            .verifier
            .verify(HostKeyCheck {
                hop_index: self.hop_index,
                host: self.host.clone(),
                port: self.port,
                fingerprint: fingerprint.clone(),
            })
            .await;
        self.probe.verify_ms.fetch_add(
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            Ordering::AcqRel,
        );
        self.probe.verifying.store(false, Ordering::Release);
        match verdict {
            HostKeyVerdict::Accept => {
                if let Ok(mut slot) = self.probe.accepted.lock() {
                    *slot = Some(fingerprint);
                }
                Ok(true)
            }
            HostKeyVerdict::Reject => {
                self.probe.rejected.store(true, Ordering::Release);
                Ok(false)
            }
        }
    }
}

/// Run `fut` with `limit`, not counting time spent in the host-key verifier.
async fn pausable_timeout<F: Future>(
    limit: Duration,
    probe: &HostKeyProbe,
    fut: F,
) -> Result<F::Output, SshError> {
    let start = Instant::now();
    tokio::pin!(fut);
    loop {
        let deadline = if probe.verifying.load(Ordering::Acquire) {
            Instant::now() + Duration::from_millis(100)
        } else {
            start + limit + probe.paused()
        };
        tokio::select! {
            out = &mut fut => return Ok(out),
            () = tokio::time::sleep_until(deadline) => {
                if !probe.verifying.load(Ordering::Acquire)
                    && Instant::now() >= start + limit + probe.paused()
                {
                    return Err(SshError::Timeout);
                }
            }
        }
    }
}

async fn with_timeout<F: Future>(limit: Duration, fut: F) -> Result<F::Output, SshError> {
    tokio::time::timeout(limit, fut)
        .await
        .map_err(|_| SshError::Timeout)
}

// =============================================================================
// Hop connection + authentication
// =============================================================================

struct ConnectCtx {
    secrets: Arc<dyn SshSecretSource>,
    verifier: Arc<dyn HostKeyVerifier>,
    agent: SharedAgentProvider,
    connect_timeout: Duration,
    client_config: Arc<client::Config>,
}

struct HopSession {
    handle: Handle<HopHandler>,
    probe: Arc<HostKeyProbe>,
}

fn client_config(config: &SshTunnelConfig) -> client::Config {
    let keepalive =
        (config.keepalive_secs > 0).then(|| Duration::from_secs(u64::from(config.keepalive_secs)));
    client::Config {
        keepalive_interval: keepalive,
        keepalive_max: KEEPALIVE_MAX,
        nodelay: true,
        ..Default::default()
    }
}

async fn dial_entry(hop: &SshHop, limit: Duration) -> Result<TcpStream, SshError> {
    let connect_err = |message: String| SshError::Connect {
        hop_index: 0,
        message,
    };
    let addr = format!("{}:{}", hop.host, hop.port);
    let fut = async {
        let mut last_err = None;
        for sock_addr in lookup_host(&addr)
            .await
            .map_err(|e| connect_err(format!("cannot resolve {addr}: {e}")))?
        {
            match TcpStream::connect(sock_addr).await {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(connect_err(match last_err {
            Some(e) => format!("{addr}: {e}"),
            None => format!("{addr}: no addresses"),
        }))
    };
    with_timeout(limit, fut).await?
}

async fn connect_hop<S>(
    hop_index: usize,
    hop: &SshHop,
    stream: S,
    ctx: &ConnectCtx,
) -> Result<HopSession, SshError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let probe = Arc::new(HostKeyProbe::default());
    let handler = HopHandler {
        hop_index,
        host: hop.host.clone(),
        port: hop.port,
        verifier: ctx.verifier.clone(),
        probe: probe.clone(),
    };
    let handshake = client::connect_stream(ctx.client_config.clone(), stream, handler);
    let result = pausable_timeout(ctx.connect_timeout, &probe, handshake).await;
    let mut handle = match result {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => {
            if probe.rejected.load(Ordering::Acquire) {
                return Err(SshError::HostKeyRejected { hop_index });
            }
            return Err(SshError::Connect {
                hop_index,
                message: e.to_string(),
            });
        }
        Err(timeout) => return Err(timeout),
    };
    // Defence in depth: a session must never exist without an accepted key.
    if probe.rejected.load(Ordering::Acquire) {
        return Err(SshError::HostKeyRejected { hop_index });
    }
    if probe.accepted().is_none() {
        return Err(SshError::Connect {
            hop_index,
            message: "server host key was not verified".into(),
        });
    }
    authenticate(&mut handle, hop_index, hop, ctx).await?;
    Ok(HopSession { handle, probe })
}

fn auth_failed(hop_index: usize, message: impl Into<String>) -> SshError {
    SshError::AuthFailed {
        hop_index,
        message: message.into(),
    }
}

fn check_auth(hop_index: usize, result: AuthResult, what: &str) -> Result<(), SshError> {
    match result {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            partial_success: true,
            ..
        } => Err(auth_failed(
            hop_index,
            format!("{what} accepted but the server requires additional authentication"),
        )),
        AuthResult::Failure { .. } => {
            Err(auth_failed(hop_index, format!("{what} rejected by server")))
        }
    }
}

async fn request_secret(
    ctx: &ConnectCtx,
    hop_index: usize,
    hop: &SshHop,
    kind: SshSecretKind,
) -> Result<Option<String>, SshError> {
    ctx.secrets
        .secret(SshSecretRequest {
            hop_index,
            hop: hop.clone(),
            kind,
        })
        .await
}

fn map_session_err(hop_index: usize, e: russh::Error) -> SshError {
    SshError::Connect {
        hop_index,
        message: e.to_string(),
    }
}

async fn authenticate(
    handle: &mut Handle<HopHandler>,
    hop_index: usize,
    hop: &SshHop,
    ctx: &ConnectCtx,
) -> Result<(), SshError> {
    let limit = ctx.connect_timeout;
    let user = hop.username.clone();
    match &hop.auth {
        SshAuthMethod::Password => {
            let password = request_secret(ctx, hop_index, hop, SshSecretKind::Password)
                .await?
                .ok_or_else(|| auth_failed(hop_index, "no password available"))?;
            let result = with_timeout(limit, handle.authenticate_password(user, password))
                .await?
                .map_err(|e| map_session_err(hop_index, e))?;
            check_auth(hop_index, result, "password")
        }
        SshAuthMethod::KeyFile { path } => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| SshError::Key(format!("cannot read key file `{path}`: {e}")))?;
            let passphrase = if key_is_encrypted(&text) {
                Some(
                    request_secret(ctx, hop_index, hop, SshSecretKind::KeyPassphrase)
                        .await?
                        .ok_or_else(|| {
                            auth_failed(hop_index, "key passphrase required but not available")
                        })?,
                )
            } else {
                None
            };
            let key = Arc::new(decode_private_key(&text, passphrase.as_deref())?);
            drop(passphrase);
            drop(text);
            let hash_alg = if key.algorithm().is_rsa() {
                with_timeout(limit, handle.best_supported_rsa_hash())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
                    .flatten()
            } else {
                None
            };
            let result = with_timeout(
                limit,
                handle.authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash_alg)),
            )
            .await?
            .map_err(|e| map_session_err(hop_index, e))?;
            check_auth(hop_index, result, "private key")
        }
        SshAuthMethod::Agent => {
            if !ctx.agent.is_available() {
                return Err(SshError::Agent(format!(
                    "SSH agent `{}` is not available",
                    ctx.agent.label()
                )));
            }
            let mut agent = ctx.agent.connect().await?;
            let identities = agent
                .request_identities()
                .await
                .map_err(|e| SshError::Agent(format!("cannot list agent identities: {e}")))?;
            if identities.is_empty() {
                return Err(auth_failed(hop_index, "the SSH agent holds no identities"));
            }
            let sign_limit = limit.max(AGENT_SIGN_TIMEOUT);
            let mut last = None;
            for identity in identities {
                let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = identity else {
                    continue; // certificates: not supported in v1
                };
                let hash_alg = if key.algorithm().is_rsa() {
                    with_timeout(limit, handle.best_supported_rsa_hash())
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten()
                        .flatten()
                } else {
                    None
                };
                let result = with_timeout(
                    sign_limit,
                    handle.authenticate_publickey_with(user.clone(), key, hash_alg, &mut agent),
                )
                .await?;
                match result {
                    Ok(AuthResult::Success) => return Ok(()),
                    Ok(other) => last = Some(check_auth(hop_index, other, "agent key")),
                    Err(e) => last = Some(Err(SshError::Agent(e.to_string()))),
                }
            }
            last.unwrap_or_else(|| Err(auth_failed(hop_index, "no usable agent identity")))
        }
    }
}

// =============================================================================
// Tunnel
// =============================================================================

struct TunnelShared {
    closed: AtomicBool,
    active: AtomicUsize,
    /// Flips to `true` on [`SshTunnel::close`] (stops local forwards).
    close_tx: watch::Sender<bool>,
}

/// Decrements the active-channel count when the channel stream is dropped.
struct ChannelGuard(Arc<TunnelShared>);

impl Drop for ChannelGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One `direct-tcpip` channel as a byte stream (counted while alive).
struct TrackedChannelStream {
    inner: ChannelStream<client::Msg>,
    _guard: ChannelGuard,
}

impl AsyncRead for TrackedChannelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedChannelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// ONE authenticated SSH connection chain per profile.
pub struct SshTunnel {
    config: SshTunnelConfig,
    /// `hops[0]` .. `hops[last]`; the last one opens the DB channels.
    sessions: Vec<HopSession>,
    shared: Arc<TunnelShared>,
    connect_timeout: Duration,
}

impl SshTunnel {
    /// Dial every hop in order, verify each host key through `verifier`
    /// (no bypass), authenticate, and return the shared tunnel.
    pub async fn connect(
        config: SshTunnelConfig,
        secrets: Arc<dyn SshSecretSource>,
        verifier: Arc<dyn HostKeyVerifier>,
        agent: SharedAgentProvider,
    ) -> Result<Arc<SshTunnel>, SshError> {
        config.validate()?;
        let connect_timeout = Duration::from_millis(config.connect_timeout_ms.max(1));
        let ctx = ConnectCtx {
            secrets,
            verifier,
            agent,
            connect_timeout,
            client_config: Arc::new(client_config(&config)),
        };

        let mut sessions: Vec<HopSession> = Vec::with_capacity(config.hops.len());
        let result = async {
            for (index, hop) in config.hops.iter().enumerate() {
                let session = match sessions.last() {
                    None => {
                        let tcp = dial_entry(hop, connect_timeout).await?;
                        connect_hop(index, hop, tcp, &ctx).await?
                    }
                    Some(prev) => {
                        let channel = with_timeout(
                            connect_timeout,
                            prev.handle.channel_open_direct_tcpip(
                                hop.host.clone(),
                                u32::from(hop.port),
                                "127.0.0.1",
                                0,
                            ),
                        )
                        .await?
                        .map_err(|e| SshError::Connect {
                            hop_index: index,
                            message: format!(
                                "hop {} could not open a channel to {}: {e}",
                                index - 1,
                                hop.host_key_id()
                            ),
                        })?;
                        connect_hop(index, hop, channel.into_stream(), &ctx).await?
                    }
                };
                sessions.push(session);
            }
            Ok::<(), SshError>(())
        }
        .await;

        if let Err(e) = result {
            disconnect_all(&sessions).await;
            return Err(e);
        }

        let (close_tx, _) = watch::channel(false);
        Ok(Arc::new(SshTunnel {
            config,
            sessions,
            shared: Arc::new(TunnelShared {
                closed: AtomicBool::new(false),
                active: AtomicUsize::new(0),
                close_tx,
            }),
            connect_timeout,
        }))
    }

    /// Configuration this tunnel was built from.
    pub fn config(&self) -> &SshTunnelConfig {
        &self.config
    }

    /// Host-key fingerprint accepted for each hop (index = hop index).
    pub fn host_fingerprints(&self) -> Vec<HostKeyFingerprint> {
        self.sessions
            .iter()
            .filter_map(|s| s.probe.accepted())
            .collect()
    }

    fn last(&self) -> Result<&HopSession, SshError> {
        if self.is_closed() {
            return Err(SshError::Closed);
        }
        self.sessions.last().ok_or(SshError::Closed)
    }

    /// Open a new `direct-tcpip` channel to `target` as a byte stream.
    pub async fn open_channel_stream(
        &self,
        target: &Endpoint,
    ) -> Result<BoxTransportStream, SshError> {
        let stream = self.open_tracked(target, "127.0.0.1", 0).await?;
        Ok(Box::new(stream))
    }

    async fn open_tracked(
        &self,
        target: &Endpoint,
        originator: &str,
        originator_port: u16,
    ) -> Result<TrackedChannelStream, SshError> {
        if target.host.trim().is_empty() || target.port == 0 {
            return Err(SshError::Config(format!(
                "invalid target endpoint `{target}`"
            )));
        }
        let last = self.last()?;
        // Count before the await so a concurrent `close` sees the channel.
        self.shared.active.fetch_add(1, Ordering::AcqRel);
        let guard = ChannelGuard(self.shared.clone());
        let channel = with_timeout(
            self.connect_timeout,
            last.handle.channel_open_direct_tcpip(
                target.host.clone(),
                u32::from(target.port),
                originator,
                u32::from(originator_port),
            ),
        )
        .await?
        .map_err(|e| {
            if last.handle.is_closed() {
                SshError::Closed
            } else {
                SshError::Channel(format!("cannot open channel to {target}: {e}"))
            }
        })?;
        Ok(TrackedChannelStream {
            inner: channel.into_stream(),
            _guard: guard,
        })
    }

    /// Bind `127.0.0.1:0` (automatic local port) and forward every accepted
    /// connection to `target` through its own channel.
    pub async fn local_forward(
        self: &Arc<Self>,
        target: &Endpoint,
    ) -> Result<LocalForward, SshError> {
        if target.host.trim().is_empty() || target.port == 0 {
            return Err(SshError::Config(format!(
                "invalid target endpoint `{target}`"
            )));
        }
        self.last()?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local = listener.local_addr()?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(forward_loop(
            Arc::downgrade(self),
            self.shared.close_tx.subscribe(),
            stop_rx,
            listener,
            target.clone(),
        ));
        Ok(LocalForward {
            local_endpoint: Endpoint::new(local.ip().to_string(), local.port()),
            target: target.clone(),
            stop: stop_tx,
            task: Mutex::new(Some(task)),
        })
    }

    /// Number of open channels (DB connections) on this tunnel.
    pub fn active_channels(&self) -> usize {
        self.shared.active.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
            || self.sessions.iter().any(|s| s.handle.is_closed())
    }

    /// Close the SSH connection chain (callers must respect `Q3`: never while
    /// sessions are active).
    pub async fn close(&self) -> Result<(), SshError> {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.shared.close_tx.send_replace(true);
        disconnect_all(&self.sessions).await;
        Ok(())
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        let was_closed = self.shared.closed.swap(true, Ordering::AcqRel);
        self.shared.close_tx.send_replace(true);
        // Dropped without `close()`: still say goodbye to the servers.
        if !was_closed
            && !self.sessions.is_empty()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let sessions = std::mem::take(&mut self.sessions);
            rt.spawn(async move { disconnect_all(&sessions).await });
        }
    }
}

/// Disconnect innermost hop first so outer hops still carry the goodbye.
async fn disconnect_all(sessions: &[HopSession]) {
    for session in sessions.iter().rev() {
        if !session.handle.is_closed() {
            let _ = with_timeout(
                Duration::from_secs(2),
                session
                    .handle
                    .disconnect(Disconnect::ByApplication, "closed by Invoke DB", "en"),
            )
            .await;
        }
    }
}

async fn forward_loop(
    tunnel: std::sync::Weak<SshTunnel>,
    mut tunnel_closed: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    listener: TcpListener,
    target: Endpoint,
) {
    // Dropping the JoinSet (when this task ends or is aborted) aborts every
    // pump, so closing the forward also tears down forwarded connections.
    let mut pumps = JoinSet::new();
    let mut health = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            _ = tunnel_closed.wait_for(|v| *v) => break,
            _ = health.tick() => {
                match tunnel.upgrade() {
                    Some(t) if !t.is_closed() => {}
                    _ => break,
                }
            }
            Some(_) = pumps.join_next(), if !pumps.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((socket, peer)) = accepted else { continue };
                let Some(tunnel) = tunnel.upgrade() else { break };
                let target = target.clone();
                pumps.spawn(async move {
                    let _ = socket.set_nodelay(true);
                    let channel = tunnel
                        .open_tracked(&target, &peer.ip().to_string(), peer.port())
                        .await;
                    drop(tunnel);
                    if let Ok(mut channel) = channel {
                        let mut socket = socket;
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel).await;
                    }
                });
            }
        }
    }
}

/// An automatically-allocated local listener forwarding to a remote target.
/// Dropping it (or calling [`LocalForward::close`]) stops the listener.
pub struct LocalForward {
    pub local_endpoint: Endpoint,
    pub target: Endpoint,
    stop: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LocalForward {
    /// Stop accepting and tear down every forwarded connection.
    pub fn close(&self) {
        self.stop.send_replace(true);
        if let Ok(mut task) = self.task.lock()
            && let Some(task) = task.take()
        {
            task.abort();
        }
    }

    /// Like [`Self::close`], but returns only once the accept task is gone,
    /// i.e. the local port is really released.
    pub async fn close_and_wait(&self) {
        self.stop.send_replace(true);
        let task = self.task.lock().ok().and_then(|mut t| t.take());
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    /// `true` once the forward stopped (closed, or its tunnel went away).
    pub fn is_closed(&self) -> bool {
        *self.stop.borrow()
            || self
                .task
                .lock()
                .map(|t| t.as_ref().is_none_or(|t| t.is_finished()))
                .unwrap_or(true)
    }
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.close();
    }
}

impl std::fmt::Debug for LocalForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalForward")
            .field("local_endpoint", &self.local_endpoint)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// [`Transport`] that opens every stream as a channel on a shared [`SshTunnel`].
#[derive(Clone)]
pub struct SshTransport {
    tunnel: Arc<SshTunnel>,
}

impl SshTransport {
    pub fn new(tunnel: Arc<SshTunnel>) -> Self {
        Self { tunnel }
    }

    pub fn tunnel(&self) -> &Arc<SshTunnel> {
        &self.tunnel
    }
}

impl Transport for SshTransport {
    fn label(&self) -> &'static str {
        "ssh"
    }

    fn open_stream<'a>(
        &'a self,
        target: &'a Endpoint,
    ) -> BoxFuture<'a, Result<BoxTransportStream, TransportError>> {
        Box::pin(async move {
            self.tunnel
                .open_channel_stream(target)
                .await
                .map_err(|e| match e {
                    SshError::Config(m) => TransportError::InvalidEndpoint(m),
                    other => other.into(),
                })
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move { Ok(self.tunnel.close().await?) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pausable_timeout_expires_without_verifier() {
        let probe = HostKeyProbe::default();
        let res = pausable_timeout(
            Duration::from_millis(30),
            &probe,
            tokio::time::sleep(Duration::from_secs(5)),
        )
        .await;
        assert!(matches!(res, Err(SshError::Timeout)));
    }

    #[tokio::test]
    async fn pausable_timeout_excludes_verifier_time() {
        let probe = Arc::new(HostKeyProbe::default());
        let p = probe.clone();
        // Simulate a 150 ms fingerprint prompt inside a 50 ms budget.
        let fut = async move {
            p.verifying.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(150)).await;
            p.verify_ms.fetch_add(150, Ordering::AcqRel);
            p.verifying.store(false, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(10)).await;
            7
        };
        let res = pausable_timeout(Duration::from_millis(50), &probe, fut).await;
        assert_eq!(res.unwrap(), 7);
    }

    #[test]
    fn keepalive_config_mapping() {
        let mut cfg = SshTunnelConfig::single(SshHop::new("h", 22, "u", SshAuthMethod::Password));
        cfg.keepalive_secs = 15;
        let c = client_config(&cfg);
        assert_eq!(c.keepalive_interval, Some(Duration::from_secs(15)));
        assert_eq!(c.keepalive_max, KEEPALIVE_MAX);
        cfg.keepalive_secs = 0;
        assert_eq!(client_config(&cfg).keepalive_interval, None);
    }

    #[test]
    fn auth_result_mapping() {
        assert!(check_auth(0, AuthResult::Success, "password").is_ok());
        let err = check_auth(
            2,
            AuthResult::Failure {
                remaining_methods: russh::MethodSet::empty(),
                partial_success: false,
            },
            "password",
        )
        .unwrap_err();
        assert!(matches!(err, SshError::AuthFailed { hop_index: 2, .. }));
    }

    struct RejectAll;
    impl HostKeyVerifier for RejectAll {
        fn verify(&self, _check: HostKeyCheck) -> BoxFuture<'_, HostKeyVerdict> {
            Box::pin(async { HostKeyVerdict::Reject })
        }
    }

    #[tokio::test]
    async fn handler_rejection_is_recorded_and_rekey_must_match() {
        use client::Handler;
        use russh::keys::{Algorithm, PrivateKey};

        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let presented = PublicKeyOrCertificate::PublicKey {
            key: key.public_key().clone(),
            hash_alg: None,
        };
        let probe = Arc::new(HostKeyProbe::default());
        let mut handler = HopHandler {
            hop_index: 1,
            host: "bastion".into(),
            port: 22,
            verifier: Arc::new(RejectAll),
            probe: probe.clone(),
        };
        assert!(!handler.check_server_key(&presented).await.unwrap());
        assert!(probe.rejected.load(Ordering::Acquire));
        assert_eq!(probe.checks.load(Ordering::Acquire), 1);

        // Accepted session: a re-key with a different key is refused without
        // consulting the verifier again.
        let probe = Arc::new(HostKeyProbe::default());
        *probe.accepted.lock().unwrap() = Some(host_key_fingerprint(&presented));
        let mut handler = HopHandler {
            hop_index: 0,
            host: "bastion".into(),
            port: 22,
            verifier: Arc::new(RejectAll),
            probe: probe.clone(),
        };
        assert!(handler.check_server_key(&presented).await.unwrap());
        let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let other = PublicKeyOrCertificate::PublicKey {
            key: other.public_key().clone(),
            hash_alg: None,
        };
        assert!(!handler.check_server_key(&other).await.unwrap());
        assert_eq!(probe.checks.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn connect_rejects_invalid_config_before_dialing() {
        struct NoSecrets;
        impl SshSecretSource for NoSecrets {
            fn secret(
                &self,
                _r: SshSecretRequest,
            ) -> BoxFuture<'_, Result<Option<String>, SshError>> {
                Box::pin(async { Ok(None) })
            }
        }
        let cfg = SshTunnelConfig {
            hops: vec![],
            keepalive_secs: 30,
            connect_timeout_ms: 1000,
        };
        let err = SshTunnel::connect(
            cfg,
            Arc::new(NoSecrets),
            Arc::new(RejectAll),
            Arc::new(super::super::agent::UnavailableAgent),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, SshError::Config(_)));
    }
}
