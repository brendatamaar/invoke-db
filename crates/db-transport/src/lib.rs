//! Pluggable network transport layer (`Transport` trait, `DirectTransport`,
//! and forward-compatible hook for `SshTransport` via `russh` in v1).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use db_core::driver::{BoxFuture, Endpoint};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};

pub mod ssh;

/// Errors produced while opening or using a transport stream.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("connection failed: {0}")]
    ConnectFailed(String),
    #[error("connection timed out")]
    Timeout,
    #[error("invalid endpoint: {0}")]
    InvalidEndpoint(String),
    #[error("transport is closed")]
    Closed,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Bidirectional async byte stream returned by a [`Transport`].
pub trait TransportStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TransportStream for T {}

/// Type-erased transport stream passed into database drivers.
pub type BoxTransportStream = Box<dyn TransportStream>;

/// Pluggable transport abstraction (`DirectTransport` in MVP, `SshTransport` in v1).
pub trait Transport: Send + Sync {
    fn label(&self) -> &'static str;
    fn open_stream<'a>(
        &'a self,
        target: &'a Endpoint,
    ) -> BoxFuture<'a, Result<BoxTransportStream, TransportError>>;
    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), TransportError>>;
}

/// Direct TCP transport (covers LAN, localhost, and OS-managed VPN connections).
#[derive(Debug, Clone)]
pub struct DirectTransport {
    pub connect_timeout: Duration,
    pub tcp_nodelay: bool,
    closed: Arc<AtomicBool>,
}

impl DirectTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_nodelay(mut self, nodelay: bool) -> Self {
        self.tcp_nodelay = nodelay;
        self
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl Default for DirectTransport {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            tcp_nodelay: true,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Transport for DirectTransport {
    fn label(&self) -> &'static str {
        "direct"
    }

    fn open_stream<'a>(
        &'a self,
        target: &'a Endpoint,
    ) -> BoxFuture<'a, Result<BoxTransportStream, TransportError>> {
        Box::pin(async move {
            if self.is_closed() {
                return Err(TransportError::Closed);
            }
            if target.host.trim().is_empty() || target.port == 0 {
                return Err(TransportError::InvalidEndpoint(target.to_string()));
            }
            let addr = format!("{}:{}", target.host, target.port);
            let connect_fut = async {
                let mut addrs = lookup_host(&addr)
                    .await
                    .map_err(|_| TransportError::InvalidEndpoint(addr.clone()))?;
                let first = addrs
                    .next()
                    .ok_or_else(|| TransportError::InvalidEndpoint(addr.clone()))?;
                let stream = TcpStream::connect(first)
                    .await
                    .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
                stream.set_nodelay(self.tcp_nodelay)?;
                Ok::<BoxTransportStream, TransportError>(Box::new(stream))
            };
            tokio::time::timeout(self.connect_timeout, connect_fut)
                .await
                .map_err(|_| TransportError::Timeout)?
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Release);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn direct_transport_roundtrip_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            sock.read_exact(&mut buf).await.unwrap();
            sock.write_all(&buf).await.unwrap();
        });

        let transport = DirectTransport::new().with_timeout(Duration::from_secs(2));
        assert_eq!(transport.label(), "direct");

        let endpoint = Endpoint::new("127.0.0.1", port);
        let mut stream = transport.open_stream(&endpoint).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        server.await.unwrap();

        transport.close().await.unwrap();
        assert!(transport.is_closed());
        let err = transport.open_stream(&endpoint).await.err().unwrap();
        assert!(matches!(err, TransportError::Closed));
    }

    #[tokio::test]
    async fn direct_transport_rejects_invalid_endpoint() {
        let transport = DirectTransport::new();
        let err = transport
            .open_stream(&Endpoint::new("", 5432))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, TransportError::InvalidEndpoint(_)));

        let err = transport
            .open_stream(&Endpoint::new("127.0.0.1", 0))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, TransportError::InvalidEndpoint(_)));
    }
}
