//! MySQL driver (`mysql_async`) implementing `db_core::{DbDriver, DbSession, MetadataSession}`:
//! streaming results, `information_schema` metadata & grant queries, DDL, `KILL QUERY` cancel,
//! and backtick identifier quoting.

pub mod ddl;
pub mod decoder;
pub mod metadata;
pub mod params;
pub mod session;

use db_core::driver::{
    BoxFuture, ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession, Endpoint,
    MetadataSession, SslMode,
};

pub use ddl::{
    extract_show_create_ddl, format_ddl, quote_mysql_ident, quote_qualified_name, show_create_sql,
};
pub use decoder::{
    ER_ACCESS_DENIED_ERROR, ER_COLUMNACCESS_DENIED_ERROR, ER_DBACCESS_DENIED_ERROR,
    ER_NO_SUCH_THREAD, ER_QUERY_INTERRUPTED, ER_SPECIFIC_ACCESS_DENIED_ERROR,
    ER_TABLEACCESS_DENIED_ERROR, columns_meta_from_mysql, decode_mysql_rows,
    format_mysql_value_text, map_mysql_error, mysql_type_name,
};
pub use metadata::{
    AggregatedPrivileges, ColumnPrivilegeRow, MysqlMetadataSession, SchemaPrivilegeRow,
    TablePrivilegeRow, UserPrivilegeRow, aggregate_mysql_privileges, parse_current_roles,
    parse_mysql_grantee,
};
pub use params::{resolve_mysql_params, to_mysql_value};
pub use session::{MysqlCancelHandle, MysqlSession};

/// Adaptive initial page size for TTFR < 100 ms.
pub const INITIAL_PAGE_ROWS: usize = 100;

/// Subsequent page size fetched on demand while scrolling.
pub const NEXT_PAGE_ROWS: usize = 500;

/// Default MySQL TCP port.
pub const DEFAULT_MYSQL_PORT: u16 = 3306;

/// Default MySQL connection timeout in milliseconds.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// MySQL driver factory backed by `mysql_async`.
#[derive(Debug, Clone, Default)]
pub struct MysqlDriver;

impl MysqlDriver {
    pub fn new() -> Self {
        Self
    }
}

impl DbDriver for MysqlDriver {
    fn engine(&self) -> DbEngine {
        DbEngine::MySql
    }

    fn open_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
        Box::pin(async move {
            let session = MysqlSession::connect(config, creds).await?;
            Ok(Box::new(session) as Box<dyn DbSession>)
        })
    }

    fn open_metadata_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
        Box::pin(async move {
            let session = MysqlMetadataSession::connect(config, creds).await?;
            Ok(Box::new(session) as Box<dyn MetadataSession>)
        })
    }
}

/// Parse a `mysql://` connection URL into [`ConnectionConfig`] and [`Credentials`].
///
/// Supports percent-encoding, IPv6 bracketed hosts (`[::1]:3306`), default port `3306`,
/// and query parameters (`ssl-mode`/`sslmode`, `connect_timeout`, `read_only`).
pub fn connection_config_from_url(url: &str) -> Result<(ConnectionConfig, Credentials), DbError> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("mysql://")
        .ok_or_else(|| DbError::ConnectionFailed("MySQL URL must start with mysql://".into()))?;

    let (authority_and_path, query_part) = match rest.split_once('?') {
        Some((before, q)) => (before, Some(q)),
        None => (rest, None),
    };

    let (authority, path_part) = match authority_and_path.split_once('/') {
        Some((auth, path)) => (auth, path),
        None => (authority_and_path, ""),
    };

    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, authority),
    };

    let (username, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((user, pass)) => (percent_decode(user)?, Some(percent_decode(pass)?)),
            None => (percent_decode(u)?, None),
        },
        None => (String::new(), None),
    };

    let (host, port) = parse_host_port(hostport)?;
    let mut database = percent_decode(path_part.trim_start_matches('/'))?;
    let mut ssl_mode = SslMode::Prefer;
    let mut connect_timeout_ms = DEFAULT_CONNECT_TIMEOUT_MS;
    let mut read_only = false;

    if let Some(query) = query_part {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(raw_k)?.to_ascii_lowercase();
            let val = percent_decode(raw_v)?;
            match key.as_str() {
                "sslmode" | "ssl-mode" | "ssl_mode" => {
                    ssl_mode = match val.to_ascii_lowercase().as_str() {
                        "disable" | "disabled" | "false" | "0" => SslMode::Disable,
                        "prefer" | "preferred" => SslMode::Prefer,
                        "require" | "required" => SslMode::Require,
                        "verify-ca" | "verify_ca" => SslMode::VerifyCa,
                        "verify-full" | "verify_full" | "verify_identity" | "verify-identity" => {
                            SslMode::VerifyFull
                        }
                        other => {
                            return Err(DbError::ConnectionFailed(format!(
                                "unsupported MySQL ssl-mode: {other}"
                            )));
                        }
                    };
                }
                "connect_timeout" | "connect-timeout" => {
                    let secs: u64 = val.parse().map_err(|_| {
                        DbError::ConnectionFailed(format!("invalid connect_timeout: {val}"))
                    })?;
                    connect_timeout_ms = secs.saturating_mul(1_000);
                }
                "read_only" | "readonly" => {
                    read_only = matches!(
                        val.to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    );
                }
                "database" | "db" if !val.is_empty() => {
                    database = val;
                }
                _ => {}
            }
        }
    }

    let config = ConnectionConfig {
        engine: DbEngine::MySql,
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

fn parse_host_port(hostport: &str) -> Result<(String, u16), DbError> {
    if hostport.is_empty() {
        return Err(DbError::ConnectionFailed(
            "MySQL URL is missing host".into(),
        ));
    }
    if let Some(after_bracket) = hostport.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']').ok_or_else(|| {
            DbError::ConnectionFailed("unterminated IPv6 host bracket in MySQL URL".into())
        })?;
        let port = if tail.is_empty() {
            DEFAULT_MYSQL_PORT
        } else if let Some(port_str) = tail.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            return Err(DbError::ConnectionFailed(format!(
                "invalid host/port syntax in MySQL URL: {hostport}"
            )));
        };
        if ipv6.is_empty() {
            return Err(DbError::ConnectionFailed(
                "empty IPv6 host in MySQL URL".into(),
            ));
        }
        return Ok((ipv6.to_string(), port));
    }

    match hostport.rsplit_once(':') {
        Some((host, port_str)) if !port_str.is_empty() => {
            let decoded = percent_decode(host)?;
            if decoded.trim().is_empty() {
                return Err(DbError::ConnectionFailed(
                    "MySQL URL is missing host".into(),
                ));
            }
            Ok((decoded, parse_port(port_str)?))
        }
        Some((host, _)) => {
            let decoded = percent_decode(host)?;
            if decoded.trim().is_empty() {
                return Err(DbError::ConnectionFailed(
                    "MySQL URL is missing host".into(),
                ));
            }
            Ok((decoded, DEFAULT_MYSQL_PORT))
        }
        None => {
            let decoded = percent_decode(hostport)?;
            if decoded.trim().is_empty() {
                return Err(DbError::ConnectionFailed(
                    "MySQL URL is missing host".into(),
                ));
            }
            Ok((decoded, DEFAULT_MYSQL_PORT))
        }
    }
}

fn parse_port(s: &str) -> Result<u16, DbError> {
    let port: u16 = s
        .parse()
        .map_err(|_| DbError::ConnectionFailed(format!("invalid MySQL port: {s}")))?;
    if port == 0 {
        return Err(DbError::ConnectionFailed(
            "MySQL port must be non-zero".into(),
        ));
    }
    Ok(port)
}

fn percent_decode(input: &str) -> Result<String, DbError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(DbError::ConnectionFailed(format!(
                    "invalid percent-encoding in MySQL URL: {input}"
                )));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                DbError::ConnectionFailed(format!(
                    "invalid percent-encoding in MySQL URL: {input}"
                ))
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                DbError::ConnectionFailed(format!(
                    "invalid percent-encoding in MySQL URL: {input}"
                ))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| DbError::ConnectionFailed("invalid UTF-8 in MySQL URL".into()))
}

fn hex_val(b: u8) -> Option<u8> {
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
    fn parses_standard_mysql_url_with_percent_encoding_and_options() {
        let (cfg, creds) = connection_config_from_url(
            "mysql://app%5Fuser:p%40ss%3A1@db.internal:3307/shop?ssl-mode=disabled&connect_timeout=5&read_only=true",
        )
        .unwrap();

        assert_eq!(cfg.engine, DbEngine::MySql);
        assert_eq!(cfg.endpoint, Some(Endpoint::new("db.internal", 3307)));
        assert_eq!(cfg.username, "app_user");
        assert_eq!(creds.password.as_deref(), Some("p@ss:1"));
        assert_eq!(cfg.database, "shop");
        assert_eq!(cfg.ssl_mode, SslMode::Disable);
        assert_eq!(cfg.connect_timeout_ms, 5_000);
        assert!(cfg.read_only);
    }

    #[test]
    fn parses_ipv6_and_default_port() {
        let (cfg, creds) = connection_config_from_url("mysql://root@[::1]/testdb").unwrap();
        assert_eq!(cfg.endpoint, Some(Endpoint::new("::1", 3306)));
        assert_eq!(cfg.username, "root");
        assert_eq!(creds.password, None);
        assert_eq!(cfg.database, "testdb");
    }

    #[test]
    fn rejects_invalid_mysql_urls() {
        assert!(connection_config_from_url("postgres://localhost/db").is_err());
        assert!(connection_config_from_url("mysql://:3306/db").is_err());
        assert!(connection_config_from_url("mysql://localhost:0/db").is_err());
        assert!(connection_config_from_url("mysql://[::1/db").is_err());
        assert!(connection_config_from_url("mysql://localhost/db?sslmode=bogus").is_err());
    }
}
