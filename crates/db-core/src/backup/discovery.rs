//! Client tool discovery and `--version` parsing.
//!
//! Precedence: explicit path from settings > `IDB_*` environment override >
//! `PATH` > (Windows) default install directories
//! `C:\Program Files\PostgreSQL\<ver>\bin` and
//! `C:\Program Files\MySQL\MySQL Server <ver>\bin` (newest first).

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::driver::DbEngine;

use super::{BackupError, ToolKind};

/// Where a tool was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolSource {
    /// Path configured in the app settings / dialog.
    Explicit,
    /// `IDB_PG_DUMP`, `IDB_MYSQL`, …
    EnvOverride,
    Path,
    /// Default Windows install directory.
    InstallDir,
}

impl ToolSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Explicit => "settings",
            Self::EnvOverride => "environment",
            Self::Path => "PATH",
            Self::InstallDir => "install dir",
        }
    }
}

/// A located client tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTool {
    pub kind: ToolKind,
    pub path: PathBuf,
    pub source: ToolSource,
}

/// Inputs of the discovery algorithm (injectable for tests).
#[derive(Debug, Clone, Default)]
pub struct DiscoveryEnv {
    /// Value of the tool's `IDB_*` variable.
    pub env_override: Option<OsString>,
    /// Value of `PATH`.
    pub path_var: Option<OsString>,
    /// Extra directories probed after `PATH` (Windows install dirs).
    pub install_dirs: Vec<PathBuf>,
    /// Executable suffix (`.exe` on Windows, empty elsewhere).
    pub exe_suffix: &'static str,
}

impl DiscoveryEnv {
    /// Discovery inputs from the current process environment.
    pub fn from_process(kind: ToolKind) -> Self {
        Self {
            env_override: std::env::var_os(kind.env_var()).filter(|v| !v.is_empty()),
            path_var: std::env::var_os("PATH"),
            install_dirs: default_install_dirs(kind),
            exe_suffix: std::env::consts::EXE_SUFFIX,
        }
    }
}

#[cfg(target_os = "windows")]
fn default_install_dirs(kind: ToolKind) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    roots.push(PathBuf::from(r"C:\Program Files"));
    roots.dedup();
    install_dirs_under(kind, &roots)
}

#[cfg(not(target_os = "windows"))]
fn default_install_dirs(_kind: ToolKind) -> Vec<PathBuf> {
    Vec::new()
}

/// `bin` directories of versioned installs below each Program Files root,
/// newest version first. Platform independent so it is unit-testable.
pub fn install_dirs_under(kind: ToolKind, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for root in roots {
        match kind.engine() {
            DbEngine::Postgres => {
                collect_versioned(&root.join("PostgreSQL"), "", &mut found);
            }
            DbEngine::MySql => {
                collect_versioned(&root.join("MySQL"), "MySQL Server ", &mut found);
                collect_versioned(root, "MariaDB ", &mut found);
            }
            DbEngine::Sqlite => {}
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (_, dir) in found {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn collect_versioned(parent: &Path, prefix: &str, out: &mut Vec<(Vec<u32>, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix(prefix) else {
            continue;
        };
        let parts: Vec<u32> = version
            .split('.')
            .map_while(|p| p.trim().parse().ok())
            .collect();
        if parts.is_empty() {
            continue;
        }
        let bin = entry.path().join("bin");
        if bin.is_dir() {
            out.push((parts, bin));
        }
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn candidate_names(kind: ToolKind, suffix: &str) -> Vec<String> {
    std::iter::once(kind.program_name())
        .chain(kind.alternative_names().iter().copied())
        .map(|n| format!("{n}{suffix}"))
        .collect()
}

fn find_in_dir(dir: &Path, names: &[String]) -> Option<PathBuf> {
    names
        .iter()
        .map(|n| dir.join(n))
        .find(|candidate| is_executable(candidate))
}

/// Resolve a configured path: an executable file, or a directory holding it.
fn resolve_configured(
    kind: ToolKind,
    raw: &Path,
    suffix: &str,
    origin: &str,
) -> Result<PathBuf, BackupError> {
    if raw.is_dir() {
        return find_in_dir(raw, &candidate_names(kind, suffix)).ok_or_else(|| {
            BackupError::ToolNotFound {
                tool: kind.program_name(),
                detail: format!("{origin} directory {} has no {kind}", raw.display()),
            }
        });
    }
    if is_executable(raw) {
        return Ok(raw.to_path_buf());
    }
    if !suffix.is_empty() {
        let mut with_suffix = raw.as_os_str().to_owned();
        with_suffix.push(suffix);
        let with_suffix = PathBuf::from(with_suffix);
        if is_executable(&with_suffix) {
            return Ok(with_suffix);
        }
    }
    Err(BackupError::ToolNotFound {
        tool: kind.program_name(),
        detail: format!("{origin} path {} is not an executable file", raw.display()),
    })
}

/// Locate `kind` using the current process environment.
pub fn discover_tool(
    kind: ToolKind,
    explicit: Option<&Path>,
) -> Result<DiscoveredTool, BackupError> {
    discover_tool_with(kind, explicit, &DiscoveryEnv::from_process(kind))
}

/// Locate `kind` with injected environment (see module docs for precedence).
/// A configured explicit path or env override that does not resolve is an
/// error rather than silently falling back.
pub fn discover_tool_with(
    kind: ToolKind,
    explicit: Option<&Path>,
    env: &DiscoveryEnv,
) -> Result<DiscoveredTool, BackupError> {
    let found = |path, source| DiscoveredTool { kind, path, source };
    if let Some(raw) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        let path = resolve_configured(kind, raw, env.exe_suffix, "configured")?;
        return Ok(found(path, ToolSource::Explicit));
    }
    if let Some(raw) = env.env_override.as_ref().filter(|v| !v.is_empty()) {
        let path = resolve_configured(kind, Path::new(raw), env.exe_suffix, kind.env_var())?;
        return Ok(found(path, ToolSource::EnvOverride));
    }
    let names = candidate_names(kind, env.exe_suffix);
    if let Some(path_var) = &env.path_var {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if let Some(path) = find_in_dir(&dir, &names) {
                return Ok(found(path, ToolSource::Path));
            }
        }
    }
    for dir in &env.install_dirs {
        if let Some(path) = find_in_dir(dir, &names) {
            return Ok(found(path, ToolSource::InstallDir));
        }
    }
    Err(BackupError::ToolNotFound {
        tool: kind.program_name(),
        detail: format!(
            "not on PATH; install the {} client tools or set the path in the dialog / {}",
            match kind.engine() {
                DbEngine::Postgres => "PostgreSQL",
                _ => "MySQL",
            },
            kind.env_var()
        ),
    })
}

/// Vendor of a client tool / server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ClientFlavor {
    Postgres,
    #[default]
    MySql,
    MariaDb,
    Unknown,
}

/// Parsed `--version` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolVersion {
    pub flavor: ClientFlavor,
    pub major: u32,
    pub minor: u32,
    pub patch: Option<u32>,
    /// First line of the `--version` output.
    pub raw: String,
}

impl ToolVersion {
    pub fn display(&self) -> String {
        match self.patch {
            Some(p) => format!("{}.{}.{p}", self.major, self.minor),
            None => format!("{}.{}", self.major, self.minor),
        }
    }
}

/// Parse the first `N.N[.N]` number starting at or after `from`.
fn parse_numeric_version(s: &str) -> Option<(u32, u32, Option<u32>)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let rest = &s[i..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            let parts: Vec<u32> = token
                .split('.')
                .filter(|p| !p.is_empty())
                .map_while(|p| p.parse().ok())
                .collect();
            if parts.len() >= 2 {
                return Some((parts[0], parts[1], parts.get(2).copied()));
            }
            i += token.len().max(1);
        } else {
            i += 1;
        }
    }
    None
}

fn after<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    haystack.find(needle).map(|i| &haystack[i + needle.len()..])
}

/// Parse `--version` output of any supported tool.
///
/// Handles `pg_dump (PostgreSQL) 16.16`, `mysqldump  Ver 8.4.3 for Linux …`,
/// `mysqldump  Ver 10.13 Distrib 5.7.44, …`, `mysql  Ver 15.1 Distrib
/// 10.11.6-MariaDB, …` and `mariadb-dump from 11.4.2-MariaDB, client 10.19 …`.
pub fn parse_tool_version(output: &str) -> Option<ToolVersion> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let is_mariadb = line.contains("MariaDB");
    let (flavor, source) = if let Some(rest) = after(line, "(PostgreSQL)") {
        (ClientFlavor::Postgres, rest)
    } else if let Some(rest) = after(line, "Distrib ") {
        let flavor = if is_mariadb {
            ClientFlavor::MariaDb
        } else {
            ClientFlavor::MySql
        };
        (flavor, rest)
    } else if let Some(rest) = after(line, " from ").filter(|_| is_mariadb) {
        (ClientFlavor::MariaDb, rest)
    } else if let Some(rest) = after(line, "Ver ") {
        let flavor = if is_mariadb {
            ClientFlavor::MariaDb
        } else {
            ClientFlavor::MySql
        };
        (flavor, rest)
    } else {
        (ClientFlavor::Unknown, line)
    };
    let (major, minor, patch) = parse_numeric_version(source)?;
    Some(ToolVersion {
        flavor,
        major,
        minor,
        patch,
        raw: line.to_string(),
    })
}

/// Parse a server version string (`SHOW server_version`, `SELECT version()`,
/// `server_version_num`, `SELECT VERSION()`), returning flavor, major, minor.
pub fn parse_server_version(engine: DbEngine, raw: &str) -> Option<(ClientFlavor, u32, u32)> {
    let raw = raw.trim();
    match engine {
        DbEngine::Postgres => {
            if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
                // server_version_num: 160004 → 16.0 ; 90624 → 9.6
                let n: u32 = raw.parse().ok()?;
                return Some(if n >= 100_000 {
                    (ClientFlavor::Postgres, n / 10_000, n % 10_000)
                } else {
                    (ClientFlavor::Postgres, n / 10_000, (n / 100) % 100)
                });
            }
            if let Some((major, minor, _)) = parse_numeric_version(raw) {
                return Some((ClientFlavor::Postgres, major, minor));
            }
            // "16devel", "17beta1"
            let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok().map(|m| (ClientFlavor::Postgres, m, 0))
        }
        DbEngine::MySql => {
            let flavor = if raw.contains("MariaDB") {
                ClientFlavor::MariaDb
            } else {
                ClientFlavor::MySql
            };
            // MariaDB through the MySQL protocol: "5.5.5-10.11.6-MariaDB-log"
            let raw = raw.strip_prefix("5.5.5-").unwrap_or(raw);
            parse_numeric_version(raw).map(|(major, minor, _)| (flavor, major, minor))
        }
        DbEngine::Sqlite => None,
    }
}

/// Warning when the client tool is older than the server (or the vendor differs).
pub fn version_warning(
    kind: ToolKind,
    client: &ToolVersion,
    server_version: &str,
) -> Option<String> {
    let engine = kind.engine();
    let (server_flavor, s_major, s_minor) = parse_server_version(engine, server_version)?;
    match engine {
        DbEngine::Postgres => {
            // Before PG 10 the major version was "X.Y".
            let client_key = if client.major < 10 {
                (client.major, client.minor)
            } else {
                (client.major, 0)
            };
            let server_key = if s_major < 10 {
                (s_major, s_minor)
            } else {
                (s_major, 0)
            };
            (client_key < server_key).then(|| {
                format!(
                    "{kind} {} is older than the server (PostgreSQL {s_major}.{s_minor}); \
                     install PostgreSQL {s_major} client tools",
                    client.display()
                )
            })
        }
        DbEngine::MySql => {
            let vendor = |f: ClientFlavor| match f {
                ClientFlavor::MariaDb => "MariaDB",
                _ => "MySQL",
            };
            if matches!(client.flavor, ClientFlavor::MySql | ClientFlavor::MariaDb)
                && client.flavor != server_flavor
            {
                return Some(format!(
                    "{kind} is a {} client but the server is {} {s_major}.{s_minor}; \
                     some options may be incompatible",
                    vendor(client.flavor),
                    vendor(server_flavor)
                ));
            }
            (client.major < s_major).then(|| {
                format!(
                    "{kind} {} is older than the server ({} {s_major}.{s_minor})",
                    client.display(),
                    vendor(server_flavor)
                )
            })
        }
        DbEngine::Sqlite => None,
    }
}

/// Run `<tool> --version` (blocking, 30 s timeout) and parse the output.
pub fn probe_tool_version(path: &Path) -> Result<ToolVersion, BackupError> {
    let mut cmd = Command::new(path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    super::runner::hide_console_window(&mut cmd);
    let program = path.display().to_string();
    let mut child = cmd.spawn().map_err(|e| BackupError::Spawn {
        program: program.clone(),
        detail: e.to_string(),
    })?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BackupError::Spawn {
                    program,
                    detail: "--version timed out".into(),
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                return Err(BackupError::Spawn {
                    program,
                    detail: e.to_string(),
                });
            }
        }
    }
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    parse_tool_version(&out)
        .or_else(|| parse_tool_version(&err))
        .ok_or_else(|| BackupError::Spawn {
            program,
            detail: format!("unrecognised --version output: {}", out.trim()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir()
                .join(format!("idb-backup-disc-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_exe(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\necho fake\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn env_with(path_dirs: &[&Path]) -> DiscoveryEnv {
        DiscoveryEnv {
            env_override: None,
            path_var: Some(std::env::join_paths(path_dirs).unwrap()),
            install_dirs: Vec::new(),
            exe_suffix: "",
        }
    }

    #[test]
    fn backup_discovery_precedence_explicit_env_path() {
        let tmp = TempDir::new("prec");
        let explicit = fake_exe(&tmp.0.join("explicit"), "pg_dump");
        let env_tool = fake_exe(&tmp.0.join("env"), "pg_dump");
        let path_a = tmp.0.join("path_a");
        std::fs::create_dir_all(&path_a).unwrap();
        let path_tool = fake_exe(&tmp.0.join("path_b"), "pg_dump");
        let _later = fake_exe(&tmp.0.join("path_c"), "pg_dump");

        let mut env = env_with(&[&path_a, &tmp.0.join("path_b"), &tmp.0.join("path_c")]);
        env.env_override = Some(env_tool.clone().into_os_string());

        let t = discover_tool_with(ToolKind::PgDump, Some(&explicit), &env).unwrap();
        assert_eq!((t.path, t.source), (explicit.clone(), ToolSource::Explicit));

        // Explicit directory resolves the tool inside it.
        let t = discover_tool_with(ToolKind::PgDump, Some(&tmp.0.join("explicit")), &env).unwrap();
        assert_eq!(t.path, explicit);

        // Empty explicit path is ignored → env override.
        let t = discover_tool_with(ToolKind::PgDump, Some(Path::new("")), &env).unwrap();
        assert_eq!((t.path, t.source), (env_tool, ToolSource::EnvOverride));

        env.env_override = None;
        let t = discover_tool_with(ToolKind::PgDump, None, &env).unwrap();
        assert_eq!(
            (t.path, t.source),
            (path_tool, ToolSource::Path),
            "first PATH dir containing the tool wins"
        );
    }

    #[test]
    fn backup_discovery_broken_config_is_an_error() {
        let tmp = TempDir::new("broken");
        let path_tool = fake_exe(&tmp.0.join("bin"), "psql");
        let mut env = env_with(&[&tmp.0.join("bin")]);
        let missing = tmp.0.join("nope/psql");
        assert!(matches!(
            discover_tool_with(ToolKind::Psql, Some(&missing), &env),
            Err(BackupError::ToolNotFound { .. })
        ));
        env.env_override = Some(missing.into_os_string());
        assert!(discover_tool_with(ToolKind::Psql, None, &env).is_err());
        env.env_override = None;
        assert_eq!(
            discover_tool_with(ToolKind::Psql, None, &env).unwrap().path,
            path_tool
        );
    }

    #[cfg(unix)]
    #[test]
    fn backup_discovery_skips_non_executable_files() {
        let tmp = TempDir::new("noexec");
        let a = tmp.0.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("mysql"), "not executable").unwrap();
        let b_tool = fake_exe(&tmp.0.join("b"), "mysql");
        let env = env_with(&[&a, &tmp.0.join("b")]);
        assert_eq!(
            discover_tool_with(ToolKind::MySql, None, &env)
                .unwrap()
                .path,
            b_tool
        );
    }

    #[test]
    fn backup_discovery_alternative_names_suffix_and_install_dirs() {
        let tmp = TempDir::new("alt");
        let maria = fake_exe(&tmp.0.join("maria"), "mariadb-dump");
        let env = env_with(&[&tmp.0.join("maria")]);
        assert_eq!(
            discover_tool_with(ToolKind::MySqlDump, None, &env)
                .unwrap()
                .path,
            maria
        );

        // Windows-style: suffix appended, install dirs probed newest first.
        let root = tmp.0.join("Program Files");
        let _old = fake_exe(&root.join("PostgreSQL/15/bin"), "pg_restore.exe");
        let newest = fake_exe(&root.join("PostgreSQL/16/bin"), "pg_restore.exe");
        let _ignored = fake_exe(&root.join("PostgreSQL/notaversion/bin"), "pg_restore.exe");
        let dirs = install_dirs_under(ToolKind::PgRestore, std::slice::from_ref(&root));
        assert_eq!(
            dirs,
            vec![
                root.join("PostgreSQL/16/bin"),
                root.join("PostgreSQL/15/bin")
            ]
        );
        let env = DiscoveryEnv {
            env_override: None,
            path_var: None,
            install_dirs: dirs,
            exe_suffix: ".exe",
        };
        let t = discover_tool_with(ToolKind::PgRestore, None, &env).unwrap();
        assert_eq!((t.path, t.source), (newest, ToolSource::InstallDir));

        let _m80 = fake_exe(&root.join("MySQL/MySQL Server 8.0/bin"), "mysql.exe");
        let _m84 = fake_exe(&root.join("MySQL/MySQL Server 8.4/bin"), "mysql.exe");
        let _maria = fake_exe(&root.join("MariaDB 10.11/bin"), "mysql.exe");
        let dirs = install_dirs_under(ToolKind::MySql, std::slice::from_ref(&root));
        assert_eq!(
            dirs,
            vec![
                root.join("MariaDB 10.11/bin"),
                root.join("MySQL/MySQL Server 8.4/bin"),
                root.join("MySQL/MySQL Server 8.0/bin"),
            ]
        );

        // Explicit path without ".exe" resolves with the suffix.
        let explicit = root.join("PostgreSQL/16/bin/pg_restore");
        let t = discover_tool_with(ToolKind::PgRestore, Some(&explicit), &env).unwrap();
        assert_eq!(t.source, ToolSource::Explicit);
        assert!(t.path.to_string_lossy().ends_with("pg_restore.exe"));

        let empty = DiscoveryEnv::default();
        let err = discover_tool_with(ToolKind::PgDump, None, &empty).unwrap_err();
        assert!(err.to_string().contains("IDB_PG_DUMP"), "{err}");
    }

    #[test]
    fn backup_version_parser_real_outputs() {
        let cases: &[(&str, ClientFlavor, u32, u32, Option<u32>)] = &[
            (
                "pg_dump (PostgreSQL) 16.16\n",
                ClientFlavor::Postgres,
                16,
                16,
                None,
            ),
            (
                "pg_restore (PostgreSQL) 17.2 (Debian 17.2-1.pgdg120+1)",
                ClientFlavor::Postgres,
                17,
                2,
                None,
            ),
            (
                "psql (PostgreSQL) 9.6.24",
                ClientFlavor::Postgres,
                9,
                6,
                Some(24),
            ),
            (
                "mysqldump  Ver 8.4.3 for Linux on x86_64 (MySQL Community Server - GPL)",
                ClientFlavor::MySql,
                8,
                4,
                Some(3),
            ),
            (
                "mysqldump  Ver 10.13 Distrib 5.7.44, for Linux (x86_64)",
                ClientFlavor::MySql,
                5,
                7,
                Some(44),
            ),
            (
                "mysql  Ver 15.1 Distrib 10.11.6-MariaDB, for debian-linux-gnu (x86_64) using  EditLine wrapper",
                ClientFlavor::MariaDb,
                10,
                11,
                Some(6),
            ),
            (
                "mariadb-dump from 11.4.2-MariaDB, client 10.19 for Linux (x86_64)",
                ClientFlavor::MariaDb,
                11,
                4,
                Some(2),
            ),
            (
                "C:\\Program Files\\MySQL\\MySQL Server 8.0\\bin\\mysql.exe  Ver 8.0.36 for Win64 on x86_64 (MySQL Community Server - GPL)",
                ClientFlavor::MySql,
                8,
                0,
                Some(36),
            ),
        ];
        for (raw, flavor, major, minor, patch) in cases {
            let v = parse_tool_version(raw).unwrap_or_else(|| panic!("unparsed: {raw}"));
            assert_eq!(
                (v.flavor, v.major, v.minor, v.patch),
                (*flavor, *major, *minor, *patch),
                "{raw}"
            );
        }
        assert_eq!(parse_tool_version(""), None);
        assert_eq!(parse_tool_version("no version here"), None);
    }

    #[test]
    fn backup_server_version_and_warnings() {
        assert_eq!(
            parse_server_version(DbEngine::Postgres, "16.4 (Debian 16.4-1.pgdg120+2)"),
            Some((ClientFlavor::Postgres, 16, 4))
        );
        assert_eq!(
            parse_server_version(DbEngine::Postgres, "160004"),
            Some((ClientFlavor::Postgres, 16, 4))
        );
        assert_eq!(
            parse_server_version(DbEngine::Postgres, "90624"),
            Some((ClientFlavor::Postgres, 9, 6))
        );
        assert_eq!(
            parse_server_version(DbEngine::Postgres, "17beta1"),
            Some((ClientFlavor::Postgres, 17, 0))
        );
        assert_eq!(
            parse_server_version(DbEngine::MySql, "5.5.5-10.11.6-MariaDB-0+deb12u1"),
            Some((ClientFlavor::MariaDb, 10, 11))
        );
        assert_eq!(
            parse_server_version(DbEngine::MySql, "8.4.3"),
            Some((ClientFlavor::MySql, 8, 4))
        );

        let pg15 = parse_tool_version("pg_dump (PostgreSQL) 15.8").unwrap();
        let w = version_warning(ToolKind::PgDump, &pg15, "16.4").unwrap();
        assert!(w.contains("older"), "{w}");
        let pg16 = parse_tool_version("pg_dump (PostgreSQL) 16.0").unwrap();
        assert_eq!(version_warning(ToolKind::PgDump, &pg16, "16.9"), None);
        assert_eq!(
            version_warning(ToolKind::PgDump, &pg16, "PostgreSQL 15.2 on x86_64"),
            None
        );
        let pg95 = parse_tool_version("pg_dump (PostgreSQL) 9.5.1").unwrap();
        assert!(version_warning(ToolKind::PgDump, &pg95, "9.6.2").is_some());

        let my80 = parse_tool_version("mysqldump  Ver 8.0.36 for Linux").unwrap();
        assert_eq!(version_warning(ToolKind::MySqlDump, &my80, "8.4.3"), None);
        let my57 = parse_tool_version("mysqldump  Ver 10.13 Distrib 5.7.44, for Linux").unwrap();
        assert!(version_warning(ToolKind::MySqlDump, &my57, "8.0.1").is_some());
        let w = version_warning(ToolKind::MySql, &my80, "10.11.6-MariaDB").unwrap();
        assert!(w.contains("MariaDB"), "{w}");
        assert_eq!(version_warning(ToolKind::MySql, &my80, "garbage"), None);
    }

    #[cfg(unix)]
    #[test]
    fn backup_probe_tool_version_runs_fake_tool() {
        let tmp = TempDir::new("probe");
        let path = tmp.0.join("pg_dump");
        std::fs::write(&path, "#!/bin/sh\necho 'pg_dump (PostgreSQL) 16.16'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let v = probe_tool_version(&path).unwrap();
        assert_eq!((v.major, v.minor), (16, 16));
        assert!(probe_tool_version(&tmp.0.join("missing")).is_err());
    }
}
