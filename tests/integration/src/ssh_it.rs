//! SSH tunnel integration tests (Phase 5, `Q3`).
//!
//! Offline tests run an in-process `russh` server (password + public-key
//! auth, `direct-tcpip` forwarding) in front of a local TCP echo server, so
//! they need no external infrastructure:
//! password auth, key auth with passphrase, agent auth (unix), host-key
//! rejection, a host-key check for EVERY hop, a 2-hop jump chain, N channels
//! sharing ONE SSH TCP connection, automatic local port forwarding and
//! close semantics.
//!
//! Live tests tunnel to a real database and are gated on
//! `SSH_TEST_HOST`, `SSH_TEST_USER`, `SSH_TEST_PASSWORD` (optional
//! `SSH_TEST_PORT`, default 22) plus `DATABASE_URL` (Postgres, through
//! `SshTransport`) or `MYSQL_URL` (MySQL, through `local_forward`). The DB
//! host in the URL is resolved by the SSH server. Unset → skipped cleanly.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use db_core::driver::{BoxFuture, Endpoint};
use db_transport::Transport;
use db_transport::ssh::agent::UnavailableAgent;
use db_transport::ssh::keys::public_key_fingerprint;
use db_transport::ssh::{
    HostKeyCheck, HostKeyFingerprint, HostKeyVerdict, HostKeyVerifier, SharedAgentProvider,
    SshAuthMethod, SshError, SshHop, SshSecretKind, SshSecretRequest, SshSecretSource,
    SshTransport, SshTunnel, SshTunnelConfig,
};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelOpenFailure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

const USER: &str = "tunnel";
const PASSWORD: &str = "correct horse battery staple";

// =============================================================================
// Test doubles: verifier + secret source
// =============================================================================

/// Records every host-key check and answers with a fixed verdict (optionally
/// rejecting only one hop).
struct RecordingVerifier {
    reject_hop: Option<usize>,
    checks: Mutex<Vec<HostKeyCheck>>,
}

impl RecordingVerifier {
    fn accept_all() -> Arc<Self> {
        Arc::new(Self {
            reject_hop: None,
            checks: Mutex::new(Vec::new()),
        })
    }

    fn reject_hop(hop: usize) -> Arc<Self> {
        Arc::new(Self {
            reject_hop: Some(hop),
            checks: Mutex::new(Vec::new()),
        })
    }

    fn checks(&self) -> Vec<HostKeyCheck> {
        self.checks.lock().unwrap().clone()
    }
}

impl HostKeyVerifier for RecordingVerifier {
    fn verify(&self, check: HostKeyCheck) -> BoxFuture<'_, HostKeyVerdict> {
        let verdict = if self.reject_hop == Some(check.hop_index) {
            HostKeyVerdict::Reject
        } else {
            HostKeyVerdict::Accept
        };
        self.checks.lock().unwrap().push(check);
        Box::pin(async move { verdict })
    }
}

/// Answers password / passphrase requests and records them.
#[derive(Default)]
struct StaticSecrets {
    password: Option<String>,
    passphrase: Option<String>,
    requests: Mutex<Vec<(usize, SshSecretKind)>>,
}

impl StaticSecrets {
    fn password(p: &str) -> Arc<Self> {
        Arc::new(Self {
            password: Some(p.into()),
            ..Default::default()
        })
    }

    fn requests(&self) -> Vec<(usize, SshSecretKind)> {
        self.requests.lock().unwrap().clone()
    }
}

impl SshSecretSource for StaticSecrets {
    fn secret(&self, request: SshSecretRequest) -> BoxFuture<'_, Result<Option<String>, SshError>> {
        self.requests
            .lock()
            .unwrap()
            .push((request.hop_index, request.kind));
        let value = match request.kind {
            SshSecretKind::Password => self.password.clone(),
            SshSecretKind::KeyPassphrase => self.passphrase.clone(),
        };
        Box::pin(async move { Ok(value) })
    }
}

fn no_agent() -> SharedAgentProvider {
    Arc::new(UnavailableAgent)
}

// =============================================================================
// In-process SSH server + echo server
// =============================================================================

#[derive(Clone, Default)]
struct ServerAuth {
    password: Option<String>,
    authorized_key: Option<PublicKey>,
}

struct ServerHandler {
    auth: ServerAuth,
    /// `(requested, real)`: a target name that only this server resolves.
    alias: Option<(Endpoint, Endpoint)>,
    channels: Arc<AtomicUsize>,
    pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl server::Handler for ServerHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == USER && self.auth.password.as_deref() == Some(password) {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let ok = user == USER
            && self
                .auth
                .authorized_key
                .as_ref()
                .is_some_and(|k| k.key_data() == key.public_key.key_data());
        Ok(if ok { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Ok(port) = u16::try_from(port_to_connect) else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        let (host, port) = match &self.alias {
            Some((from, real)) if from.host == host_to_connect && from.port == port => {
                (real.host.as_str(), real.port)
            }
            _ => (host_to_connect, port),
        };
        match TcpStream::connect((host, port)).await {
            Ok(mut tcp) => {
                reply.accept().await;
                self.channels.fetch_add(1, Ordering::AcqRel);
                let pump = tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                });
                self.pumps.lock().unwrap().push(pump);
            }
            Err(_) => reply.reject(ChannelOpenFailure::ConnectFailed).await,
        }
        Ok(())
    }
}

struct TestSshServer {
    addr: SocketAddr,
    fingerprint: HostKeyFingerprint,
    /// TCP connections accepted by the SSH listener.
    accepts: Arc<AtomicUsize>,
    /// `direct-tcpip` channels opened on this server.
    channels: Arc<AtomicUsize>,
    task: JoinHandle<()>,
    pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TestSshServer {
    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn hop(&self, auth: SshAuthMethod) -> SshHop {
        SshHop::new("127.0.0.1", self.port(), USER, auth)
    }
}

impl Drop for TestSshServer {
    fn drop(&mut self) {
        self.task.abort();
        for p in self.pumps.lock().unwrap().drain(..) {
            p.abort();
        }
    }
}

async fn start_ssh_server(auth: ServerAuth) -> TestSshServer {
    start_ssh_server_with_alias(auth, None).await
}

async fn start_ssh_server_with_alias(
    auth: ServerAuth,
    alias: Option<(Endpoint, Endpoint)>,
) -> TestSshServer {
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let fingerprint = public_key_fingerprint(host_key.public_key());
    let config = Arc::new(server::Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::ZERO,
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let channels = Arc::new(AtomicUsize::new(0));
    let pumps = Arc::new(Mutex::new(Vec::new()));
    let task = {
        let accepts = accepts.clone();
        let channels = channels.clone();
        let pumps = pumps.clone();
        tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                accepts.fetch_add(1, Ordering::AcqRel);
                let handler = ServerHandler {
                    auth: auth.clone(),
                    alias: alias.clone(),
                    channels: channels.clone(),
                    pumps: pumps.clone(),
                };
                let config = config.clone();
                sessions.spawn(async move {
                    if let Ok(session) = server::run_stream(config, socket, handler).await {
                        let _ = session.await;
                    }
                });
            }
        })
    };
    TestSshServer {
        addr,
        fingerprint,
        accepts,
        channels,
        task,
        pumps,
    }
}

/// TCP echo server; returns its endpoint and the accept task.
async fn start_echo_server() -> (Endpoint, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    (Endpoint::new("127.0.0.1", port), task)
}

async fn roundtrip<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    payload: &[u8],
) {
    stream.write_all(payload).await.unwrap();
    stream.flush().await.unwrap();
    let mut back = vec![0u8; payload.len()];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut back))
        .await
        .expect("echo timed out")
        .unwrap();
    assert_eq!(back, payload);
}

fn config(hops: Vec<SshHop>) -> SshTunnelConfig {
    SshTunnelConfig {
        hops,
        keepalive_secs: 5,
        connect_timeout_ms: 5_000,
    }
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn temp_key_path(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "invoke-db-ssh-it-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

// =============================================================================
// Offline tests (in-process russh server)
// =============================================================================

#[tokio::test]
async fn ssh_password_auth_roundtrip_and_host_key_check() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let verifier = RecordingVerifier::accept_all();
    let secrets = StaticSecrets::password(PASSWORD);

    let tunnel = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        secrets.clone(),
        verifier.clone(),
        no_agent(),
    )
    .await
    .expect("password auth must succeed");

    let checks = verifier.checks();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].hop_index, 0);
    assert_eq!(checks[0].host, "127.0.0.1");
    assert_eq!(checks[0].port, server.port());
    assert_eq!(checks[0].fingerprint, server.fingerprint);
    assert!(checks[0].fingerprint.sha256.starts_with("SHA256:"));
    assert_eq!(tunnel.host_fingerprints(), vec![server.fingerprint.clone()]);
    assert_eq!(secrets.requests(), vec![(0, SshSecretKind::Password)]);

    let mut stream = tunnel.open_channel_stream(&echo).await.unwrap();
    assert_eq!(tunnel.active_channels(), 1);
    roundtrip(&mut stream, b"hello through ssh").await;
    drop(stream);
    assert_eq!(tunnel.active_channels(), 0);
    tunnel.close().await.unwrap();
}

#[tokio::test]
async fn ssh_wrong_password_is_auth_failure() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let err = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        StaticSecrets::password("nope"),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .expect("wrong password must fail");
    assert!(
        matches!(err, SshError::AuthFailed { hop_index: 0, .. }),
        "{err}"
    );

    // No secret available at all.
    let err = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        Arc::new(StaticSecrets::default()),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, SshError::AuthFailed { hop_index: 0, .. }),
        "{err}"
    );
}

#[tokio::test]
async fn ssh_key_file_auth_with_passphrase() {
    let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let server = start_ssh_server(ServerAuth {
        authorized_key: Some(user_key.public_key().clone()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;

    let encrypted = user_key.encrypt(&mut rand::rng(), "key-pass").unwrap();
    let path = temp_key_path("enc");
    std::fs::write(
        &path,
        encrypted.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let hop = server.hop(SshAuthMethod::KeyFile {
        path: path.to_string_lossy().into_owned(),
    });

    // Right passphrase.
    let secrets = Arc::new(StaticSecrets {
        passphrase: Some("key-pass".into()),
        ..Default::default()
    });
    let tunnel = SshTunnel::connect(
        config(vec![hop.clone()]),
        secrets.clone(),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .expect("key auth must succeed");
    assert_eq!(secrets.requests(), vec![(0, SshSecretKind::KeyPassphrase)]);
    let mut stream = tunnel.open_channel_stream(&echo).await.unwrap();
    roundtrip(&mut stream, b"key auth").await;
    drop(stream);
    tunnel.close().await.unwrap();

    // Wrong passphrase -> key error; missing passphrase -> auth failure.
    let wrong = Arc::new(StaticSecrets {
        passphrase: Some("wrong".into()),
        ..Default::default()
    });
    let err = SshTunnel::connect(
        config(vec![hop.clone()]),
        wrong,
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, SshError::Key(_)), "{err}");

    let err = SshTunnel::connect(
        config(vec![hop.clone()]),
        Arc::new(StaticSecrets::default()),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, SshError::AuthFailed { hop_index: 0, .. }),
        "{err}"
    );

    // A key the server does not authorize.
    let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let other_path = temp_key_path("other");
    std::fs::write(
        &other_path,
        other.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let err = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::KeyFile {
            path: other_path.to_string_lossy().into_owned(),
        })]),
        Arc::new(StaticSecrets::default()),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, SshError::AuthFailed { hop_index: 0, .. }),
        "{err}"
    );

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&other_path);
}

#[tokio::test]
async fn ssh_host_key_reject_aborts_before_auth() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let verifier = RecordingVerifier::reject_hop(0);
    let secrets = StaticSecrets::password(PASSWORD);
    let err = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        secrets.clone(),
        verifier.clone(),
        no_agent(),
    )
    .await
    .err()
    .expect("rejected host key must abort");
    assert!(
        matches!(err, SshError::HostKeyRejected { hop_index: 0 }),
        "{err}"
    );
    assert_eq!(verifier.checks().len(), 1);
    assert!(
        secrets.requests().is_empty(),
        "no credentials may be sent to an unverified host"
    );
}

#[tokio::test]
async fn ssh_two_hop_jump_chain_verifies_every_hop() {
    let bastion = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let inner_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let inner = start_ssh_server(ServerAuth {
        authorized_key: Some(inner_key.public_key().clone()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let key_path = temp_key_path("inner");
    std::fs::write(
        &key_path,
        inner_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let hops = vec![
        bastion.hop(SshAuthMethod::Password),
        inner.hop(SshAuthMethod::KeyFile {
            path: key_path.to_string_lossy().into_owned(),
        }),
    ];

    let verifier = RecordingVerifier::accept_all();
    let secrets = StaticSecrets::password(PASSWORD);
    let tunnel = SshTunnel::connect(
        config(hops.clone()),
        secrets.clone(),
        verifier.clone(),
        no_agent(),
    )
    .await
    .expect("2-hop chain must connect");

    let checks = verifier.checks();
    assert_eq!(checks.len(), 2, "one host-key check per hop");
    assert_eq!(checks[0].hop_index, 0);
    assert_eq!(checks[0].fingerprint, bastion.fingerprint);
    assert_eq!(checks[1].hop_index, 1);
    assert_eq!(checks[1].port, inner.port());
    assert_eq!(checks[1].fingerprint, inner.fingerprint);
    assert_eq!(secrets.requests(), vec![(0, SshSecretKind::Password)]);

    let mut stream = tunnel.open_channel_stream(&echo).await.unwrap();
    roundtrip(&mut stream, b"two hops").await;
    // Bastion carried exactly one channel (to the inner hop); the inner hop
    // opened the DB channel.
    assert_eq!(bastion.accepts.load(Ordering::Acquire), 1);
    assert_eq!(inner.accepts.load(Ordering::Acquire), 1);
    assert_eq!(bastion.channels.load(Ordering::Acquire), 1);
    assert_eq!(inner.channels.load(Ordering::Acquire), 1);
    drop(stream);
    tunnel.close().await.unwrap();

    // Rejecting the INNER hop aborts with its index.
    let verifier = RecordingVerifier::reject_hop(1);
    let err = SshTunnel::connect(
        config(hops),
        StaticSecrets::password(PASSWORD),
        verifier.clone(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, SshError::HostKeyRejected { hop_index: 1 }),
        "{err}"
    );
    assert_eq!(verifier.checks().len(), 2);
    let _ = std::fs::remove_file(&key_path);
}

#[tokio::test]
async fn ssh_channels_share_one_ssh_connection() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let tunnel = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        StaticSecrets::password(PASSWORD),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .unwrap();
    let transport: Arc<dyn Transport> = Arc::new(SshTransport::new(tunnel.clone()));
    assert_eq!(transport.label(), "ssh");

    const N: usize = 6;
    let mut streams = Vec::new();
    for _ in 0..N {
        streams.push(transport.open_stream(&echo).await.unwrap());
    }
    assert_eq!(tunnel.active_channels(), N);
    for (i, s) in streams.iter_mut().enumerate() {
        roundtrip(s, format!("channel-{i}").as_bytes()).await;
    }
    assert_eq!(
        server.accepts.load(Ordering::Acquire),
        1,
        "all channels must share ONE SSH TCP connection"
    );
    assert_eq!(server.channels.load(Ordering::Acquire), N);

    streams.truncate(2);
    assert_eq!(tunnel.active_channels(), 2);
    streams.clear();
    assert_eq!(tunnel.active_channels(), 0);

    transport.close().await.unwrap();
    assert!(tunnel.is_closed());
    let err = transport.open_stream(&echo).await.err().unwrap();
    assert!(matches!(err, db_transport::TransportError::Closed), "{err}");
}

#[tokio::test]
async fn ssh_local_forward_auto_port_roundtrip_and_close() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let tunnel = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        StaticSecrets::password(PASSWORD),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .unwrap();

    let forward = tunnel.local_forward(&echo).await.unwrap();
    assert_eq!(forward.local_endpoint.host, "127.0.0.1");
    assert_ne!(forward.local_endpoint.port, 0);
    assert_ne!(forward.local_endpoint.port, echo.port);
    assert_eq!(forward.target, echo);
    let local = format!(
        "{}:{}",
        forward.local_endpoint.host, forward.local_endpoint.port
    );

    let mut a = TcpStream::connect(&local).await.unwrap();
    let mut b = TcpStream::connect(&local).await.unwrap();
    roundtrip(&mut a, b"via local port A").await;
    roundtrip(&mut b, b"via local port B").await;
    assert_eq!(tunnel.active_channels(), 2);
    assert_eq!(server.accepts.load(Ordering::Acquire), 1);
    drop(b);
    wait_until("channel B released", || tunnel.active_channels() == 1).await;

    // A second forward gets a different automatic port.
    let other = tunnel.local_forward(&echo).await.unwrap();
    assert_ne!(other.local_endpoint.port, forward.local_endpoint.port);
    drop(other);

    forward.close();
    assert!(forward.is_closed());
    wait_until("forwarded channels torn down", || {
        tunnel.active_channels() == 0
    })
    .await;
    // The existing local connection is closed...
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(5), a.read(&mut buf))
        .await
        .expect("closed forward must end the local connection")
        .unwrap_or(0);
    assert_eq!(n, 0);
    // ...and the port no longer accepts.
    let mut refused = false;
    for _ in 0..100 {
        if TcpStream::connect(&local).await.is_err() {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(refused, "closed forward must stop listening");
    tunnel.close().await.unwrap();
}

#[tokio::test]
async fn ssh_tunnel_close_stops_forwards_and_channels() {
    let server = start_ssh_server(ServerAuth {
        password: Some(PASSWORD.into()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let tunnel = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Password)]),
        StaticSecrets::password(PASSWORD),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .unwrap();
    let forward = tunnel.local_forward(&echo).await.unwrap();
    assert!(!tunnel.is_closed());

    tunnel.close().await.unwrap();
    assert!(tunnel.is_closed());
    assert!(matches!(
        tunnel.open_channel_stream(&echo).await.err().unwrap(),
        SshError::Closed
    ));
    assert!(matches!(
        tunnel.local_forward(&echo).await.err().unwrap(),
        SshError::Closed
    ));
    wait_until("forward stops with its tunnel", || forward.is_closed()).await;
    // Closing twice is a no-op.
    tunnel.close().await.unwrap();
}

#[tokio::test]
async fn ssh_unreachable_entry_hop_is_connect_error() {
    // Bind then drop to get a port with (very likely) nothing listening.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let err = SshTunnel::connect(
        config(vec![SshHop::new(
            "127.0.0.1",
            port,
            USER,
            SshAuthMethod::Password,
        )]),
        StaticSecrets::password(PASSWORD),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(err, SshError::Connect { hop_index: 0, .. }),
        "{err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_agent_auth_via_unix_socket() {
    use db_transport::ssh::SshAgentProvider;
    use db_transport::ssh::agent::UnixSocketAgent;

    #[derive(Clone)]
    struct AllowAll;
    impl russh::keys::agent::server::Agent for AllowAll {}

    let sock_path = temp_key_path("agent.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let incoming = Box::pin(futures_util::stream::unfold(listener, |l| async move {
        let next = l.accept().await.map(|(s, _)| s);
        Some((next, l))
    }));
    let agent_task = tokio::spawn(async move {
        let _ = russh::keys::agent::server::serve(incoming, AllowAll).await;
    });

    let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let agent = UnixSocketAgent::at(&sock_path);
    assert!(agent.is_available());
    let mut client = agent.connect().await.unwrap();
    client.add_identity(&user_key, &[]).await.unwrap();
    drop(client);

    let server = start_ssh_server(ServerAuth {
        authorized_key: Some(user_key.public_key().clone()),
        ..Default::default()
    })
    .await;
    let (echo, _echo_task) = start_echo_server().await;
    let secrets = Arc::new(StaticSecrets::default());
    let tunnel = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Agent)]),
        secrets.clone(),
        RecordingVerifier::accept_all(),
        Arc::new(agent),
    )
    .await
    .expect("agent auth must succeed");
    assert!(secrets.requests().is_empty());
    let mut stream = tunnel.open_channel_stream(&echo).await.unwrap();
    roundtrip(&mut stream, b"agent").await;
    drop(stream);
    tunnel.close().await.unwrap();

    // Unavailable agent -> agent error.
    let err = SshTunnel::connect(
        config(vec![server.hop(SshAuthMethod::Agent)]),
        Arc::new(StaticSecrets::default()),
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, SshError::Agent(_)), "{err}");

    agent_task.abort();
    let _ = std::fs::remove_file(&sock_path);
}

// =============================================================================
// Live tests (real SSH server + real database), env-gated
// =============================================================================

fn live_ssh_config(test_name: &str) -> Option<(SshTunnelConfig, Arc<StaticSecrets>)> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let (Some(host), Some(user), Some(password)) = (
        var("SSH_TEST_HOST"),
        var("SSH_TEST_USER"),
        var("SSH_TEST_PASSWORD"),
    ) else {
        eprintln!(
            "[integration::ssh_it] skipping {test_name}: SSH_TEST_HOST/SSH_TEST_USER/SSH_TEST_PASSWORD not set"
        );
        return None;
    };
    let port = var("SSH_TEST_PORT")
        .map(|p| p.parse::<u16>().expect("SSH_TEST_PORT must be a port"))
        .unwrap_or(22);
    let cfg = SshTunnelConfig {
        hops: vec![SshHop::new(host, port, user, SshAuthMethod::Password)],
        keepalive_secs: 15,
        connect_timeout_ms: 15_000,
    };
    Some((cfg, StaticSecrets::password(&password)))
}

#[tokio::test]
async fn ssh_live_postgres_via_ssh_transport() {
    use db_core::driver::DbDriver;
    let Some((ssh_cfg, secrets)) = live_ssh_config("ssh_live_postgres_via_ssh_transport") else {
        return;
    };
    let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        eprintln!(
            "[integration::ssh_it] skipping ssh_live_postgres_via_ssh_transport: DATABASE_URL not set"
        );
        return;
    };
    let (db_cfg, creds) = db_pg::connection_config_from_url(&url).unwrap();
    let verifier = RecordingVerifier::accept_all();
    let tunnel = SshTunnel::connect(ssh_cfg, secrets, verifier.clone(), no_agent())
        .await
        .expect("live SSH connect");
    assert_eq!(verifier.checks().len(), 1);
    let driver = db_pg::PgDriver::with_transport(Arc::new(SshTransport::new(tunnel.clone())));
    {
        let mut session = driver.open_session(&db_cfg, &creds).await.unwrap();
        assert_eq!(tunnel.active_channels(), 1);
        session.execute_query("SELECT 1", 10).await.unwrap();
        let mut meta = driver.open_metadata_session(&db_cfg, &creds).await.unwrap();
        let _ = &mut meta;
        assert_eq!(tunnel.active_channels(), 2);
    }
    wait_until("PG channels released", || tunnel.active_channels() == 0).await;
    tunnel.close().await.unwrap();
}

#[tokio::test]
async fn ssh_live_mysql_via_local_forward() {
    use db_core::driver::DbDriver;
    let Some((ssh_cfg, secrets)) = live_ssh_config("ssh_live_mysql_via_local_forward") else {
        return;
    };
    let Some(url) = std::env::var("MYSQL_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        eprintln!(
            "[integration::ssh_it] skipping ssh_live_mysql_via_local_forward: MYSQL_URL not set"
        );
        return;
    };
    let (mut db_cfg, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    let target = db_cfg.endpoint.clone().expect("MYSQL_URL endpoint");
    let tunnel = SshTunnel::connect(
        ssh_cfg,
        secrets,
        RecordingVerifier::accept_all(),
        no_agent(),
    )
    .await
    .expect("live SSH connect");
    let forward = tunnel.local_forward(&target).await.unwrap();
    db_cfg.endpoint = Some(forward.local_endpoint.clone());
    let driver = db_mysql::MysqlDriver::new();
    {
        let mut session = driver.open_session(&db_cfg, &creds).await.unwrap();
        session.execute_query("SELECT 1", 10).await.unwrap();
        assert!(tunnel.active_channels() >= 1);
    }
    forward.close();
    wait_until("MySQL channels released", || tunnel.active_channels() == 0).await;
    tunnel.close().await.unwrap();
}

mod jobs;

// =============================================================================
// End-to-end through the app runtime (Phase 5 wiring)
// =============================================================================

mod app_runtime_e2e {
    use super::*;

    use db_core::driver::{
        ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession, MetadataSession,
        SslMode,
    };
    use db_core::schema::{DatabaseInfo, ObjectKind, SchemaInfo, TableInfo};
    use invoke_db_app::credentials::InMemoryCredStore;
    use invoke_db_app::profiles::{PasswordPolicy, ProfileStore};
    use invoke_db_app::runtime::{AppRuntimeHandle, RuntimeCommand, RuntimeEvent};
    use invoke_db_app::ssh_ui::{HostKeyUiRequest, SshProfileSettings, SshSecretPolicy};

    /// Driver whose metadata "connection" proves it was routed through the
    /// tunnel: it must target `127.0.0.1:<auto port>` and round-trip bytes
    /// to the echo server behind the SSH server.
    struct TunnelProbeDriver {
        db_target: Endpoint,
        seen_endpoints: Arc<Mutex<Vec<Endpoint>>>,
    }

    struct EmptyMetadata;

    impl MetadataSession for EmptyMetadata {
        fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn load_schemas<'a>(
            &'a mut self,
            _database: &'a str,
        ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn load_tables<'a>(
            &'a mut self,
            _schema: &'a str,
        ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn load_ddl<'a>(
            &'a mut self,
            _schema: &'a str,
            _object_name: &'a str,
            _kind: ObjectKind,
        ) -> BoxFuture<'a, Result<String, DbError>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    impl DbDriver for TunnelProbeDriver {
        fn engine(&self) -> DbEngine {
            DbEngine::Postgres
        }

        fn open_session<'a>(
            &'a self,
            _config: &'a ConnectionConfig,
            _creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
            Box::pin(async { Err(DbError::Unsupported("probe driver".into())) })
        }

        fn open_metadata_session<'a>(
            &'a self,
            config: &'a ConnectionConfig,
            _creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
            Box::pin(async move {
                let ep = config.endpoint.clone().expect("endpoint");
                self.seen_endpoints.lock().unwrap().push(ep.clone());
                if ep == self.db_target {
                    return Err(DbError::ConnectionFailed(
                        "connected DIRECTLY, tunnel bypassed".into(),
                    ));
                }
                let mut tcp = TcpStream::connect((ep.host.as_str(), ep.port))
                    .await
                    .map_err(|e| DbError::ConnectionFailed(e.to_string()))?;
                tcp.write_all(b"via-ssh").await.unwrap();
                let mut buf = [0u8; 7];
                tcp.read_exact(&mut buf)
                    .await
                    .map_err(|e| DbError::ConnectionFailed(e.to_string()))?;
                assert_eq!(&buf, b"via-ssh");
                Ok(Box::new(EmptyMetadata) as Box<dyn MetadataSession>)
            })
        }
    }

    async fn next_event(rt: &AppRuntimeHandle) -> RuntimeEvent {
        tokio::time::timeout(Duration::from_secs(15), rt.ev_rx.recv())
            .await
            .expect("runtime event timeout")
            .expect("runtime channel closed")
    }

    fn db_config(target: &Endpoint) -> ConnectionConfig {
        ConnectionConfig {
            engine: DbEngine::Postgres,
            endpoint: Some(target.clone()),
            file_path: None,
            database: "appdb".into(),
            username: "app".into(),
            ssl_mode: SslMode::Disable,
            connect_timeout_ms: 5_000,
            read_only: false,
        }
    }

    #[tokio::test]
    async fn app_runtime_ssh_connect_prompt_pin_and_reconnect_silently() {
        let server = start_ssh_server(ServerAuth {
            password: Some(PASSWORD.into()),
            authorized_key: None,
        })
        .await;
        let (db_target, _echo) = start_echo_server().await;

        let dir = std::env::temp_dir().join(format!(
            "invoke-db-ssh-e2e-{}-{}",
            std::process::id(),
            server.port()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ProfileStore::new(dir.join("profiles.json"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let driver = Arc::new(TunnelProbeDriver {
            db_target: db_target.clone(),
            seen_endpoints: seen.clone(),
        });
        let creds = Arc::new(InMemoryCredStore::new());
        let mut rt = AppRuntimeHandle::spawn_with_driver(creds, store, driver);

        let settings = SshProfileSettings {
            tunnel: config(vec![server.hop(SshAuthMethod::Password)]),
            secret_policies: vec![SshSecretPolicy::Save],
        };
        let open = |rt: &AppRuntimeHandle| {
            assert!(rt.try_send(RuntimeCommand::OpenSshTunnel {
                profile_id: "p-ssh".into(),
                profile_name: "Bastion PG".into(),
                settings: settings.clone(),
                target: db_target.clone(),
            }));
        };

        // ---- First connect: mandatory host-key prompt + password prompt ----
        open(&rt);
        match next_event(&rt).await {
            RuntimeEvent::SshHostKey(HostKeyUiRequest::Prompt(req)) => {
                assert!(req.is_entry_hop());
                assert_eq!(req.check.fingerprint, server.fingerprint);
                req.reply.send(HostKeyVerdict::Accept).unwrap();
            }
            other => panic!("expected host-key prompt, got {other:?}"),
        }
        match next_event(&rt).await {
            RuntimeEvent::SshSecretPrompt(req) => {
                assert_eq!(req.request.kind, SshSecretKind::Password);
                assert!(req.will_save);
                req.reply.send(Some(PASSWORD.into())).unwrap();
            }
            other => panic!("expected secret prompt, got {other:?}"),
        }
        let local = match next_event(&rt).await {
            RuntimeEvent::SshTunnelEstablished { local_endpoint, .. } => local_endpoint,
            other => panic!("expected SshTunnelEstablished, got {other:?}"),
        };
        assert_eq!(local.host, "127.0.0.1");
        assert_ne!(local.port, db_target.port);

        // Metadata connection is routed through the tunnel (endpoint rewritten).
        assert!(rt.try_send(RuntimeCommand::ConnectProfile {
            profile_id: "p-ssh".into(),
            config: db_config(&db_target),
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
        }));
        match next_event(&rt).await {
            RuntimeEvent::ProfileConnected { .. } => {}
            other => panic!("expected ProfileConnected, got {other:?}"),
        }
        assert_eq!(seen.lock().unwrap().last(), Some(&local));
        assert_eq!(server.accepts.load(Ordering::Acquire), 1);
        assert_eq!(server.channels.load(Ordering::Acquire), 1);

        // Drain catalog events, then disconnect (closes the tunnel).
        assert!(rt.try_send(RuntimeCommand::DisconnectProfile {
            profile_id: "p-ssh".into(),
        }));
        loop {
            match next_event(&rt).await {
                RuntimeEvent::ProfileDisconnected { .. } => break,
                RuntimeEvent::DatabasesLoaded { .. }
                | RuntimeEvent::SchemasLoaded { .. }
                | RuntimeEvent::MetadataError { .. } => {}
                other => panic!("unexpected event {other:?}"),
            }
        }
        // The automatic local port is released with the tunnel.
        assert!(
            TcpStream::connect((local.host.as_str(), local.port))
                .await
                .is_err(),
            "local forward must stop after disconnect"
        );

        // ---- Reconnect: pinned host key (no prompt), saved password ----
        open(&rt);
        match next_event(&rt).await {
            RuntimeEvent::SshHostKey(HostKeyUiRequest::EntryTrusted { fingerprint, .. }) => {
                assert_eq!(fingerprint, server.fingerprint);
            }
            other => panic!("expected EntryTrusted (pinned), got {other:?}"),
        }
        match next_event(&rt).await {
            RuntimeEvent::SshTunnelEstablished { .. } => {}
            other => panic!("expected silent reconnect, got {other:?}"),
        }
        // Still ONE SSH TCP connection per connect (2 connects total).
        assert_eq!(server.accepts.load(Ordering::Acquire), 2);

        assert!(rt.try_send(RuntimeCommand::CloseSshTunnel {
            profile_id: "p-ssh".into(),
        }));
        match next_event(&rt).await {
            RuntimeEvent::SshTunnelClosed { .. } => {}
            other => panic!("expected SshTunnelClosed, got {other:?}"),
        }

        rt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn app_runtime_rejected_host_key_never_reaches_auth() {
        let server = start_ssh_server(ServerAuth {
            password: Some(PASSWORD.into()),
            authorized_key: None,
        })
        .await;
        let (db_target, _echo) = start_echo_server().await;
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-ssh-e2e-rej-{}-{}",
            std::process::id(),
            server.port()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ProfileStore::new(dir.join("profiles.json"));
        let driver = Arc::new(TunnelProbeDriver {
            db_target: db_target.clone(),
            seen_endpoints: Arc::new(Mutex::new(Vec::new())),
        });
        let mut rt =
            AppRuntimeHandle::spawn_with_driver(Arc::new(InMemoryCredStore::new()), store, driver);
        assert!(rt.try_send(RuntimeCommand::OpenSshTunnel {
            profile_id: "p-rej".into(),
            profile_name: "Rejected".into(),
            settings: SshProfileSettings {
                tunnel: config(vec![server.hop(SshAuthMethod::Password)]),
                secret_policies: vec![SshSecretPolicy::Save],
            },
            target: db_target,
        }));
        match next_event(&rt).await {
            RuntimeEvent::SshHostKey(HostKeyUiRequest::Prompt(req)) => {
                req.reply.send(HostKeyVerdict::Reject).unwrap();
            }
            other => panic!("expected host-key prompt, got {other:?}"),
        }
        // No secret prompt: rejection aborts before authentication.
        match next_event(&rt).await {
            RuntimeEvent::SshTunnelFailed { error, .. } => {
                assert!(error.contains("rejected"), "{error}");
            }
            other => panic!("expected SshTunnelFailed, got {other:?}"),
        }
        // Not pinned: known_hosts.json has no entry.
        let known = std::fs::read_to_string(dir.join("known_hosts.json")).unwrap_or_default();
        assert!(!known.contains(&server.fingerprint.sha256));

        rt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Live: real drivers through the app runtime over a real sshd -------
    //
    // Phase 5 + 6 DoD: the full app path (OpenSshTunnel -> Q3-gated
    // ConnectProfile -> catalog -> parameterised ExecuteStatements) against a
    // real Postgres / MySQL reached only through the SSH local forward.
    // Gated on SSH_TEST_* plus DATABASE_URL / MYSQL_URL.

    use db_core::driver::{NamedParam, ParamValue};
    use db_core::storage::CellKind;
    use db_transport::ssh::SshTunnelConfig;

    fn live_settings() -> Option<(SshProfileSettings, String)> {
        let (cfg, _) = live_ssh_config("app_runtime_live")?;
        let password = std::env::var("SSH_TEST_PASSWORD").ok()?;
        let tunnel: SshTunnelConfig = cfg;
        Some((
            SshProfileSettings {
                tunnel,
                // Always ask: nothing is written to the credential store.
                secret_policies: vec![SshSecretPolicy::AlwaysAsk],
            },
            password,
        ))
    }

    async fn live_runtime_roundtrip(
        engine_label: &str,
        db_cfg: ConnectionConfig,
        db_password: Option<String>,
        sql: &str,
    ) {
        let (settings, ssh_password) = live_settings().expect("SSH_TEST_* checked by caller");
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-ssh-live-{engine_label}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntimeHandle::spawn(
            Arc::new(InMemoryCredStore::new()),
            ProfileStore::new(dir.join("profiles.json")),
        );
        let target = db_cfg.endpoint.clone().expect("DB endpoint");
        let profile_id = format!("live-{engine_label}");

        assert!(rt.try_send(RuntimeCommand::OpenSshTunnel {
            profile_id: profile_id.clone(),
            profile_name: format!("Live {engine_label}"),
            settings,
            target,
        }));
        // Fresh known_hosts: the mandatory prompt must appear, then the password.
        loop {
            match next_event(&rt).await {
                RuntimeEvent::SshHostKey(HostKeyUiRequest::Prompt(req)) => {
                    assert!(req.check.fingerprint.sha256.starts_with("SHA256:"));
                    req.reply.send(HostKeyVerdict::Accept).unwrap();
                }
                RuntimeEvent::SshSecretPrompt(req) => {
                    assert!(!req.will_save, "AlwaysAsk must not persist");
                    req.reply.send(Some(ssh_password.clone())).unwrap();
                }
                RuntimeEvent::SshTunnelEstablished { local_endpoint, .. } => {
                    assert_eq!(local_endpoint.host, "127.0.0.1");
                    break;
                }
                other => panic!("[{engine_label}] unexpected event {other:?}"),
            }
        }

        assert!(rt.try_send(RuntimeCommand::ConnectProfile {
            profile_id: profile_id.clone(),
            config: db_cfg.clone(),
            prompt_password: db_password.clone(),
            policy: PasswordPolicy::AlwaysAsk,
        }));
        match next_event(&rt).await {
            RuntimeEvent::ProfileConnected { .. } => {}
            other => panic!("[{engine_label}] expected ProfileConnected, got {other:?}"),
        }

        let params: Vec<NamedParam> = vec![
            ("a".into(), ParamValue::Text("42".into())),
            ("n".into(), ParamValue::Null),
        ];
        assert!(rt.try_send(RuntimeCommand::ExecuteStatements {
            tab_id: 7,
            profile_id: profile_id.clone(),
            config: db_cfg,
            prompt_password: db_password,
            policy: PasswordPolicy::AlwaysAsk,
            statements: vec![(70, sql.to_string())],
            params,
        }));
        let page = loop {
            match next_event(&rt).await {
                RuntimeEvent::QueryPage {
                    result_tab_id: 70,
                    page,
                    ..
                } => break page,
                RuntimeEvent::QueryError { error, .. } => {
                    panic!("[{engine_label}] query failed through tunnel: {error}")
                }
                _ => {}
            }
        };
        assert_eq!(page.row_count, 1);
        let mut cell = String::new();
        page.columns[0].format_cell(0, 64, &mut cell);
        assert_eq!(cell, "42", "[{engine_label}] :a bound");
        page.columns[1].format_cell(0, 64, &mut cell);
        assert_eq!(cell, "42", "[{engine_label}] duplicate :a bound");
        assert_eq!(
            page.columns[2].format_cell(0, 64, &mut cell),
            CellKind::Null,
            "[{engine_label}] :n NULL toggle"
        );
        // `::`-cast / string / comment are not parameters (B4) — checked by
        // the SQL itself parsing and returning exactly three columns.
        assert_eq!(page.columns.len(), 3);

        rt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn app_runtime_live_postgres_params_via_ssh() {
        if live_settings().is_none() {
            return;
        }
        let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
            eprintln!(
                "[integration::ssh_it] skipping app_runtime_live_postgres: DATABASE_URL not set"
            );
            return;
        };
        let (cfg, creds) = db_pg::connection_config_from_url(&url).unwrap();
        live_runtime_roundtrip(
            "pg",
            cfg,
            creds.password.clone(),
            "SELECT :a::int AS a, :a AS b /* :c */, :n::text AS n -- ':d'",
        )
        .await;
    }

    #[tokio::test]
    async fn app_runtime_live_mysql_params_via_ssh() {
        if live_settings().is_none() {
            return;
        }
        let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
            eprintln!("[integration::ssh_it] skipping app_runtime_live_mysql: MYSQL_URL not set");
            return;
        };
        let (cfg, creds) = db_mysql::connection_config_from_url(&url).unwrap();
        live_runtime_roundtrip(
            "mysql",
            cfg,
            creds.password.clone(),
            "SELECT CAST(:a AS SIGNED) AS a, :a AS b /* :c */, :n AS n -- ':d'",
        )
        .await;
    }
}
