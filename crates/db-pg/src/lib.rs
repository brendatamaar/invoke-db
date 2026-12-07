//! PostgreSQL driver (`tokio-postgres`) and thin `Effect` interpreter for
//! `db_core::session` (`Q1`) and `db_core::connection` (`Q3`).

pub mod ddl;
mod binary_text;
pub mod decoder;
pub mod interpreter;
pub mod metadata;
pub mod params;
pub mod session;

use std::sync::Arc;

use db_core::driver::{
    BoxFuture, ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession, Endpoint,
    MetadataSession, SslMode,
};
use db_transport::{DirectTransport, Transport};

pub use decoder::{columns_meta_from_pg, decode_pg_rows, format_pg_error, map_pg_error};
pub use interpreter::{
    CancelSlot, ProfileDriverEvent, ProfileEffectInterpreter, ProfileEffectOutput,
    SessionDriverPayload, SessionEffectInterpreter, SessionEffectOutput, SessionEventBridge,
};
pub use metadata::PgMetadataSession;
pub use params::{TextParam, resolve_pg_params};
pub use session::{PgCancelHandle, PgSession};

/// Adaptive initial page size for TTFR < 100 ms (from spike-data-path).
pub const INITIAL_PAGE_ROWS: usize = 100;

/// Subsequent page size fetched on demand while scrolling.
pub const NEXT_PAGE_ROWS: usize = 500;

/// Default PostgreSQL port.
pub const DEFAULT_PG_PORT: u16 = 5432;

/// Default connect timeout in milliseconds when omitted from a URL.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// Typed URL parsing error mapped cleanly into [`DbError::ConnectionFailed`].
#[derive(Debug, thiserror::Error)]
enum UrlParseError {
    #[error("URL must start with postgres:// or postgresql://")]
    InvalidScheme,
    #[error("invalid port '{0}'")]
    InvalidPort(String),
    #[error("unterminated IPv6 host literal")]
    UnterminatedIpv6,
    #[error("invalid percent-encoding sequence")]
    InvalidPercentEncoding,
    #[error("unsupported sslmode '{0}'")]
    InvalidSslMode(String),
    #[error("invalid connect_timeout '{0}'")]
    InvalidConnectTimeout(String),
}

impl From<UrlParseError> for DbError {
    fn from(err: UrlParseError) -> Self {
        DbError::ConnectionFailed(format!("invalid PostgreSQL URL: {err}"))
    }
}

/// PostgreSQL driver factory backed by a pluggable [`Transport`].
#[derive(Clone)]
pub struct PgDriver {
    transport: Arc<dyn Transport>,
}

impl Default for PgDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl PgDriver {
    pub fn new() -> Self {
        Self {
            transport: Arc::new(DirectTransport::new()),
        }
    }

    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &Arc<dyn Transport> {
        &self.transport
    }
}

impl DbDriver for PgDriver {
    fn engine(&self) -> DbEngine {
        DbEngine::Postgres
    }

    fn open_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
        Box::pin(async move {
            let session = PgSession::connect(Arc::clone(&self.transport), config, creds).await?;
            Ok(Box::new(session) as Box<dyn DbSession>)
        })
    }

    fn open_metadata_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
        Box::pin(async move {
            let session =
                PgMetadataSession::connect(Arc::clone(&self.transport), config, creds).await?;
            Ok(Box::new(session) as Box<dyn MetadataSession>)
        })
    }
}

/// Parse a `postgres://` or `postgresql://` connection URL into [`ConnectionConfig`] and [`Credentials`].
pub fn connection_config_from_url(url: &str) -> Result<(ConnectionConfig, Credentials), DbError> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("postgres://")
        .or_else(|| trimmed.strip_prefix("postgresql://"))
        .ok_or(UrlParseError::InvalidScheme)?;

    // Split off optional query string (`?...`) and fragment (`#...`).
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (authority_and_path, query_opt) = match without_fragment.split_once('?') {
        Some((before, q)) => (before, Some(q)),
        None => (without_fragment, None),
    };

    // Split authority from path (`/dbname`).
    let (authority, path_opt) = match authority_and_path.split_once('/') {
        Some((auth, path)) => (auth, Some(path)),
        None => (authority_and_path, None),
    };

    // Split optional `user[:password]@` from `host[:port]` using `rsplit_once` so `@` in passwords
    // (if unencoded) still splits on the final `@`.
    let (userinfo_opt, hostport) = match authority.rsplit_once('@') {
        Some((ui, hp)) => (Some(ui), hp),
        None => (None, authority),
    };

    let mut username = String::new();
    let mut password: Option<String> = None;
    if let Some(ui) = userinfo_opt {
        match ui.split_once(':') {
            Some((u, p)) => {
                username = percent_decode(u)?;
                password = Some(percent_decode(p)?);
            }
            None => {
                username = percent_decode(ui)?;
            }
        }
    }

    let (mut host, mut port) = parse_host_port(hostport)?;
    let mut database = match path_opt {
        Some(p) if !p.is_empty() => percent_decode(p)?,
        _ => String::new(),
    };
    let mut ssl_mode = SslMode::Prefer;
    let mut connect_timeout_ms = DEFAULT_CONNECT_TIMEOUT_MS;
    let mut read_only = false;

    if let Some(query) = query_opt {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(raw_k)?.to_ascii_lowercase();
            let val = percent_decode(raw_v)?;
            match key.as_str() {
                "sslmode" => {
                    ssl_mode = match val.to_ascii_lowercase().as_str() {
                        "disable" => SslMode::Disable,
                        "prefer" | "allow" => SslMode::Prefer,
                        "require" => SslMode::Require,
                        "verify-ca" => SslMode::VerifyCa,
                        "verify-full" => SslMode::VerifyFull,
                        _ => return Err(UrlParseError::InvalidSslMode(val).into()),
                    };
                }
                "connect_timeout" => {
                    let secs: u64 = val
                        .parse()
                        .map_err(|_| UrlParseError::InvalidConnectTimeout(val.clone()))?;
                    connect_timeout_ms = secs.saturating_mul(1000);
                }
                "host" if !val.is_empty() => host = val,
                "port" if !val.is_empty() => {
                    port = parse_port(&val)?;
                }
                "user" if !val.is_empty() => username = val,
                "password" => password = Some(val),
                "dbname" if !val.is_empty() => database = val,
                "read_only" | "default_transaction_read_only" => {
                    read_only = matches!(
                        val.to_ascii_lowercase().as_str(),
                        "true" | "1" | "on" | "yes"
                    );
                }
                _ => {}
            }
        }
    }

    if host.is_empty() {
        host = "localhost".to_string();
    }
    if username.is_empty() {
        username = std::env::var("PGUSER")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "postgres".to_string());
    }
    if database.is_empty() {
        database = username.clone();
    }

    let config = ConnectionConfig {
        engine: DbEngine::Postgres,
        endpoint: Some(Endpoint::new(host, port)),
        file_path: None,
        database,
        username,
        ssl_mode,
        connect_timeout_ms,
        read_only,
    };
    let creds = Credentials { password };
    Ok((config, creds))
}

fn parse_host_port(hostport: &str) -> Result<(String, u16), UrlParseError> {
    if hostport.is_empty() {
        return Ok(("localhost".to_string(), DEFAULT_PG_PORT));
    }
    if let Some(after_open) = hostport.strip_prefix('[') {
        let (ipv6, remainder) = after_open
            .split_once(']')
            .ok_or(UrlParseError::UnterminatedIpv6)?;
        let port = if let Some(port_str) = remainder.strip_prefix(':') {
            parse_port(port_str)?
        } else if remainder.is_empty() {
            DEFAULT_PG_PORT
        } else {
            return Err(UrlParseError::InvalidPort(remainder.to_string()));
        };
        return Ok((ipv6.to_string(), port));
    }
    match hostport.rsplit_once(':') {
        Some((h, port_str)) if !port_str.is_empty() => {
            Ok((percent_decode(h)?, parse_port(port_str)?))
        }
        Some((h, _)) => Ok((percent_decode(h)?, DEFAULT_PG_PORT)),
        None => Ok((percent_decode(hostport)?, DEFAULT_PG_PORT)),
    }
}

fn parse_port(raw: &str) -> Result<u16, UrlParseError> {
    let port: u16 = raw
        .parse()
        .map_err(|_| UrlParseError::InvalidPort(raw.to_string()))?;
    if port == 0 {
        return Err(UrlParseError::InvalidPort(raw.to_string()));
    }
    Ok(port)
}

fn percent_decode(input: &str) -> Result<String, UrlParseError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(UrlParseError::InvalidPercentEncoding);
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or(UrlParseError::InvalidPercentEncoding)?;
            let lo = hex_nibble(bytes[i + 2]).ok_or(UrlParseError::InvalidPercentEncoding)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| UrlParseError::InvalidPercentEncoding)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_postgres_url_with_params_and_encoding() {
        let (cfg, creds) = connection_config_from_url(
            "postgresql://admin:p%40ss%3A123@db.internal:5433/prod_db?sslmode=disable&connect_timeout=5&read_only=true",
        )
        .unwrap();

        assert_eq!(cfg.engine, DbEngine::Postgres);
        assert_eq!(cfg.endpoint, Some(Endpoint::new("db.internal", 5433)));
        assert_eq!(cfg.database, "prod_db");
        assert_eq!(cfg.username, "admin");
        assert_eq!(cfg.ssl_mode, SslMode::Disable);
        assert_eq!(cfg.connect_timeout_ms, 5_000);
        assert!(cfg.read_only);
        assert_eq!(creds.password.as_deref(), Some("p@ss:123"));
    }

    #[test]
    fn parses_ipv6_and_defaults() {
        let (cfg, creds) = connection_config_from_url("postgres://alice@[::1]/analytics").unwrap();
        assert_eq!(cfg.endpoint, Some(Endpoint::new("::1", 5432)));
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.database, "analytics");
        assert_eq!(cfg.ssl_mode, SslMode::Prefer);
        assert_eq!(creds.password, None);
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(connection_config_from_url("mysql://localhost/test").is_err());
        assert!(connection_config_from_url("postgres://localhost:0/db").is_err());
        assert!(connection_config_from_url("postgres://localhost:abc/db").is_err());
        assert!(connection_config_from_url("postgres://localhost/db?sslmode=bogus").is_err());
        assert!(connection_config_from_url("postgres://user:bad%ZZ@localhost/db").is_err());
    }
}
