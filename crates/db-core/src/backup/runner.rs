//! Blocking runner for a [`ToolCommand`] (run it on a blocking thread).
//!
//! Threads: one reads stderr line by line, one drains stdout (into the backup
//! file, or line by line into the log), one feeds the input file into stdin
//! (restore). They report to the calling thread over a channel; the calling
//! thread classifies lines, emits [`BackupEvent`]s, watches the
//! [`CancelToken`] and reaps the child.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::command::{MysqlDefaultsFile, StdinPlan, StdoutPlan, ToolCommand};
use super::progress::{LogLevel, ProgressParser};
use super::{
    BackupError, BackupEvent, BackupJob, BackupOutcome, BackupPhase, BackupProgress, BackupReport,
    CancelToken, ClientFlavor, LogLine, LogStream,
};

/// Maximum lines kept in [`BackupReport::log`]; later lines are counted in
/// `log_truncated` (error lines still reach `errors`).
pub const MAX_LOG_LINES: usize = 10_000;
/// Maximum entries in [`BackupReport::errors`].
pub const MAX_ERROR_LINES: usize = 500;

const CHUNK: usize = 64 * 1024;
const POLL: Duration = Duration::from_millis(50);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);
/// Grace period between SIGTERM and SIGKILL on cancel (Unix).
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for pipe readers after the child exited (a grandchild
/// could keep a pipe open).
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Prevent a console window from flashing up on Windows (GUI app spawning
/// console tools). No-op elsewhere.
pub(crate) fn hide_console_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

/// Optional totals for progress display.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunHints {
    pub objects_total: Option<u64>,
    /// Ignored for restores (the input file size is used).
    pub bytes_total: Option<u64>,
}

/// Build and run a job with an already discovered tool.
pub fn run_job<F: FnMut(BackupEvent)>(
    job: &BackupJob,
    program: &Path,
    flavor: ClientFlavor,
    cancel: &CancelToken,
    on_event: F,
) -> Result<BackupReport, BackupError> {
    let cmd = job.build_command(program, flavor)?;
    let hints = RunHints {
        objects_total: job.expected_objects(),
        bytes_total: match job {
            BackupJob::Backup(r) => r.estimated_bytes,
            BackupJob::Restore(_) => None,
        },
    };
    run_tool_command(&cmd, hints, cancel, on_event)
}

/// 0600 temp file holding the MySQL password; deleted on drop.
struct SecretFile(PathBuf);

impl SecretFile {
    fn create(file: &MysqlDefaultsFile) -> Result<Self, BackupError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let mut last_err = None;
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = dir.join(format!(
                "idb-mysql-{}-{nanos:08x}-{n}.cnf",
                std::process::id()
            ));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(mut f) => {
                    let guard = Self(path);
                    f.write_all(file.contents.as_bytes())
                        .and_then(|_| f.flush())
                        .map_err(|e| BackupError::io(&guard.0, e))?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last_err = Some(e),
                Err(e) => return Err(BackupError::io(&path, e)),
            }
        }
        Err(BackupError::io(
            &dir,
            last_err.unwrap_or_else(|| io::Error::other("could not create temp file")),
        ))
    }
}

impl Drop for SecretFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `<path>.partial` sibling the dump is streamed into.
pub fn partial_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".partial");
    path.with_file_name(name)
}

enum Msg {
    Stderr(String),
    Stdout(String),
    Bytes(u64),
    IoError(String),
}

fn read_lines<R: Read>(reader: R, tx: &Sender<Msg>, wrap: fn(String) -> Msg) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf)
                    .trim_end_matches(['\r', '\n'])
                    .to_string();
                if tx.send(wrap(line)).is_err() {
                    break;
                }
            }
        }
    }
}

struct LogBuffer {
    lines: Vec<LogLine>,
    truncated: usize,
    errors: Vec<String>,
}

impl LogBuffer {
    fn push(&mut self, line: LogLine) {
        match line.level {
            LogLevel::Error if self.errors.len() < MAX_ERROR_LINES => {
                self.errors.push(line.text.clone());
            }
            LogLevel::ErrorDetail => {
                if let Some(last) = self.errors.last_mut()
                    && last.len() < 4096
                {
                    last.push('\n');
                    last.push_str(&line.text);
                }
            }
            _ => {}
        }
        if self.lines.len() < MAX_LOG_LINES {
            self.lines.push(line);
        } else {
            self.truncated += 1;
        }
    }
}

struct Run<'a, F: FnMut(BackupEvent)> {
    parser: ProgressParser,
    progress: BackupProgress,
    log: LogBuffer,
    started: Instant,
    last_progress_emit: Option<Instant>,
    on_event: &'a mut F,
}

impl<F: FnMut(BackupEvent)> Run<'_, F> {
    fn log(&mut self, stream: LogStream, level: LogLevel, text: String) {
        let line = LogLine {
            stream,
            level,
            text,
        };
        (self.on_event)(BackupEvent::Log(line.clone()));
        self.log.push(line);
    }

    fn emit_progress(&mut self, force: bool) {
        let now = Instant::now();
        let due = self
            .last_progress_emit
            .is_none_or(|t| now.duration_since(t) >= PROGRESS_THROTTLE);
        if force || due {
            self.progress.elapsed = self.started.elapsed();
            self.last_progress_emit = Some(now);
            (self.on_event)(BackupEvent::Progress(self.progress.clone()));
        }
    }

    fn handle(&mut self, msg: Msg, io_error: &mut Option<String>) {
        match msg {
            Msg::Bytes(n) => {
                self.progress.bytes_done += n;
                if self.progress.phase == BackupPhase::Connecting
                    && matches!(
                        self.parser.tool(),
                        super::ToolKind::Psql | super::ToolKind::MySql
                    )
                {
                    self.progress.phase = BackupPhase::Restoring;
                }
                self.emit_progress(false);
            }
            Msg::Stderr(line) | Msg::Stdout(line) if line.trim().is_empty() => {}
            Msg::Stderr(line) => {
                let class = self.parser.classify_stderr(&line);
                self.apply_class(class.phase, class.object, class.object_started);
                self.log(LogStream::Stderr, class.level, line);
            }
            Msg::Stdout(line) => {
                let class = self.parser.classify_stdout(&line);
                self.apply_class(class.phase, class.object, class.object_started);
                self.log(LogStream::Stdout, class.level, line);
            }
            Msg::IoError(e) => {
                self.log(LogStream::Info, LogLevel::Error, e.clone());
                io_error.get_or_insert(e);
            }
        }
    }

    fn apply_class(&mut self, phase: Option<BackupPhase>, object: Option<String>, started: bool) {
        let mut changed = false;
        if let Some(phase) = phase
            && phase != self.progress.phase
        {
            self.progress.phase = phase;
            changed = true;
        }
        if object.is_some() {
            self.progress.current_object = object;
            changed = true;
        }
        if started {
            self.progress.objects_done += 1;
        }
        if changed || started {
            self.emit_progress(true);
        }
    }
}

/// Ask the child to stop: SIGTERM first on Unix (lets wrappers such as
/// `docker run` forward it), hard kill on Windows / when `kill` is missing.
fn request_terminate(child: &mut Child) -> bool {
    #[cfg(unix)]
    {
        let sent = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if sent {
            return true;
        }
    }
    let _ = child.kill();
    false
}

/// Spawn `cmd`, stream its I/O and report. Blocks until the process ended.
///
/// * Backup (`StdoutPlan::File`): stdout is streamed into `<path>.partial`,
///   renamed to `path` on success, deleted on failure / cancel.
/// * Restore (`StdinPlan::File`): the file is streamed into stdin.
/// * `cancel`: terminates the child (SIGTERM → SIGKILL after 2 s on Unix,
///   `TerminateProcess` on Windows).
pub fn run_tool_command<F: FnMut(BackupEvent)>(
    cmd: &ToolCommand,
    hints: RunHints,
    cancel: &CancelToken,
    mut on_event: F,
) -> Result<BackupReport, BackupError> {
    let started = Instant::now();

    // --- prepare I/O ----------------------------------------------------
    let (stdin_file, stdin_len) = match &cmd.stdin {
        StdinPlan::Null => (None, None),
        StdinPlan::File(path) => {
            let file = File::open(path).map_err(|e| BackupError::io(path, e))?;
            let len = file.metadata().map(|m| m.len()).ok();
            (Some(file), len)
        }
    };
    let (out_file, out_paths) = match &cmd.stdout {
        StdoutPlan::Log => (None, None),
        StdoutPlan::File(path) => {
            let partial = partial_path(path);
            let file = File::create(&partial).map_err(|e| BackupError::io(&partial, e))?;
            (Some(file), Some((partial, path.clone())))
        }
    };
    let remove_partial = || {
        if let Some((partial, _)) = &out_paths {
            let _ = std::fs::remove_file(partial);
        }
    };
    let secret = match &cmd.defaults_file {
        Some(f) => match SecretFile::create(f) {
            Ok(s) => Some(s),
            Err(e) => {
                remove_partial();
                return Err(e);
            }
        },
        None => None,
    };

    // --- spawn ----------------------------------------------------------
    let mut process = Command::new(&cmd.program);
    if let Some(secret) = &secret {
        let mut arg = std::ffi::OsString::from("--defaults-extra-file=");
        arg.push(&secret.0);
        process.arg(arg);
    }
    process.args(&cmd.args);
    for var in &cmd.env {
        process.env(&var.name, &var.value);
    }
    process
        .stdin(if stdin_file.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut process);

    let mut run = Run {
        parser: ProgressParser::new(cmd.tool),
        progress: BackupProgress {
            phase: BackupPhase::Starting,
            objects_total: hints.objects_total,
            bytes_total: stdin_len.or(hints.bytes_total),
            ..BackupProgress::default()
        },
        log: LogBuffer {
            lines: Vec::new(),
            truncated: 0,
            errors: Vec::new(),
        },
        started,
        last_progress_emit: None,
        on_event: &mut on_event,
    };
    run.log(
        LogStream::Info,
        LogLevel::Info,
        format!("$ {}", cmd.display_command()),
    );
    run.emit_progress(true);

    let mut child = match process.spawn() {
        Ok(c) => c,
        Err(e) => {
            remove_partial();
            return Err(BackupError::Spawn {
                program: cmd.program.display().to_string(),
                detail: e.to_string(),
            });
        }
    };
    run.progress.phase = BackupPhase::Connecting;
    run.emit_progress(true);

    // --- I/O threads ----------------------------------------------------
    let (tx, rx) = mpsc::channel::<Msg>();
    let mut handles: Vec<JoinHandle<()>> = Vec::new();

    let stderr = child.stderr.take().expect("piped stderr");
    let tx_err = tx.clone();
    handles.push(std::thread::spawn(move || {
        read_lines(stderr, &tx_err, Msg::Stderr)
    }));

    let stdout = child.stdout.take().expect("piped stdout");
    let tx_out = tx.clone();
    match out_file {
        Some(mut file) => handles.push(std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = vec![0u8; CHUNK];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(e) = file.write_all(&buf[..n]) {
                            let _ = tx_out
                                .send(Msg::IoError(format!("writing backup file failed: {e}")));
                            return; // dropping stdout makes the tool fail with EPIPE
                        }
                        let _ = tx_out.send(Msg::Bytes(n as u64));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ =
                            tx_out.send(Msg::IoError(format!("reading tool output failed: {e}")));
                        return;
                    }
                }
            }
            if let Err(e) = file.flush().and_then(|_| file.sync_all()) {
                let _ = tx_out.send(Msg::IoError(format!("flushing backup file failed: {e}")));
            }
        })),
        None => handles.push(std::thread::spawn(move || {
            read_lines(stdout, &tx_out, Msg::Stdout)
        })),
    }

    if let Some(mut input) = stdin_file {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let tx_in = tx.clone();
        let cancel_in = cancel.clone();
        handles.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; CHUNK];
            loop {
                if cancel_in.is_cancelled() {
                    return;
                }
                match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        // A write error means the tool exited (stop-on-error); its
                        // stderr / exit code tell the story.
                        if stdin.write_all(&buf[..n]).is_err() {
                            return;
                        }
                        let _ = tx_in.send(Msg::Bytes(n as u64));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = tx_in.send(Msg::IoError(format!("reading input file failed: {e}")));
                        return;
                    }
                }
            }
            let _ = stdin.flush();
            // dropping stdin closes the pipe → EOF for the tool
        }));
    }
    drop(tx);

    // --- event loop -----------------------------------------------------
    let mut io_error: Option<String> = None;
    let mut status: Option<ExitStatus> = None;
    let mut exited_at: Option<Instant> = None;
    let mut cancelled = false;
    let mut term_sent_at: Option<Instant> = None;
    let mut killed = false;
    let mut readers_done = false;

    loop {
        match rx.recv_timeout(POLL) {
            Ok(msg) => {
                run.handle(msg, &mut io_error);
                // Drain whatever else is queued before polling the child.
                while let Ok(msg) = rx.try_recv() {
                    run.handle(msg, &mut io_error);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => readers_done = true,
        }

        if cancel.is_cancelled() && !cancelled {
            cancelled = true;
            run.log(
                LogStream::Info,
                LogLevel::Warning,
                "Cancel requested — stopping the process".into(),
            );
            if status.is_none() {
                if request_terminate(&mut child) {
                    term_sent_at = Some(Instant::now());
                } else {
                    killed = true;
                }
            }
        }
        // Writing the dump failed: stop the tool instead of letting it run on.
        if io_error.is_some() && status.is_none() && !killed {
            let _ = child.kill();
            killed = true;
        }
        if status.is_none() {
            if let Some(t) = term_sent_at
                && !killed
                && t.elapsed() >= TERM_GRACE
            {
                let _ = child.kill();
                killed = true;
            }
            match child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    exited_at = Some(Instant::now());
                }
                Ok(None) => {}
                Err(e) => {
                    io_error.get_or_insert(format!("waiting for process failed: {e}"));
                    let _ = child.kill();
                    status = child.wait().ok();
                    exited_at = Some(Instant::now());
                }
            }
        }
        if readers_done && status.is_some() {
            break;
        }
        if let Some(t) = exited_at
            && t.elapsed() >= DRAIN_GRACE
        {
            run.log(
                LogStream::Info,
                LogLevel::Warning,
                "Process exited but its output pipes stayed open; stopped reading".into(),
            );
            break;
        }
        if readers_done && status.is_none() {
            // All pipes closed; just wait for the exit.
            match child.wait() {
                Ok(s) => status = Some(s),
                Err(e) => {
                    io_error.get_or_insert(format!("waiting for process failed: {e}"));
                }
            }
            break;
        }
    }
    if readers_done {
        for h in handles {
            let _ = h.join();
        }
    }
    drop(secret); // delete the password file as soon as the tool is gone

    // --- outcome --------------------------------------------------------
    let exit_code = status.and_then(|s| s.code());
    let mut output_path = None;
    let outcome = if cancelled {
        remove_partial();
        BackupOutcome::Cancelled
    } else if let Some(err) = &io_error {
        remove_partial();
        if run.log.errors.len() < MAX_ERROR_LINES && !run.log.errors.contains(err) {
            run.log.errors.push(err.clone());
        }
        BackupOutcome::Failed { exit_code }
    } else if status.is_some_and(|s| s.success()) {
        let mut outcome = if run.log.errors.is_empty() {
            BackupOutcome::Succeeded
        } else {
            BackupOutcome::SucceededWithErrors
        };
        if let Some((partial, final_path)) = &out_paths {
            match std::fs::rename(partial, final_path) {
                Ok(()) => output_path = Some(final_path.clone()),
                Err(e) => {
                    let msg = format!(
                        "could not move {} to {}: {e}",
                        partial.display(),
                        final_path.display()
                    );
                    remove_partial();
                    run.log(LogStream::Info, LogLevel::Error, msg);
                    outcome = BackupOutcome::Failed { exit_code };
                }
            }
        }
        outcome
    } else {
        remove_partial();
        BackupOutcome::Failed { exit_code }
    };

    let duration = started.elapsed();
    let bytes = run.progress.bytes_done;
    let summary = match outcome {
        BackupOutcome::Succeeded => format!(
            "Finished in {:.1}s — {bytes} bytes, {} objects",
            duration.as_secs_f64(),
            run.progress.objects_done
        ),
        BackupOutcome::SucceededWithErrors => format!(
            "Finished with {} error(s) in {:.1}s",
            run.log.errors.len(),
            duration.as_secs_f64()
        ),
        BackupOutcome::Failed { exit_code } => format!(
            "Failed (exit code {}) after {:.1}s",
            exit_code.map_or_else(|| "none".to_string(), |c| c.to_string()),
            duration.as_secs_f64()
        ),
        BackupOutcome::Cancelled => format!("Cancelled after {:.1}s", duration.as_secs_f64()),
    };
    let level = if outcome.is_success() {
        LogLevel::Info
    } else {
        LogLevel::Warning
    };
    run.log(LogStream::Info, level, summary);
    run.progress.phase = BackupPhase::Finishing;
    run.emit_progress(true);

    Ok(BackupReport {
        tool: cmd.tool,
        outcome,
        exit_code,
        duration,
        bytes,
        objects_done: run.progress.objects_done,
        output_path,
        log: run.log.lines,
        log_truncated: run.log.truncated,
        errors: run.log.errors,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::ToolKind;
    use super::super::command::EnvVar;
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir()
                .join(format!("idb-backup-run-{tag}-{}-{n}", std::process::id()));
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

    /// Scripts run via `/bin/sh <script>` (never exec'd directly) so a
    /// concurrent fork in another test thread cannot cause ETXTBSY.
    fn script_command(
        dir: &Path,
        tool: ToolKind,
        body: &str,
        stdin: StdinPlan,
        stdout: StdoutPlan,
    ) -> ToolCommand {
        let script = dir.join("tool.sh");
        std::fs::write(&script, body).unwrap();
        ToolCommand {
            tool,
            program: PathBuf::from("/bin/sh"),
            args: vec![script.display().to_string()],
            env: vec![EnvVar {
                name: "IDB_TEST_SECRET".into(),
                value: "hunter2".into(),
                secret: true,
            }],
            defaults_file: None,
            stdin,
            stdout,
        }
    }

    fn collect(
        cmd: &ToolCommand,
        hints: RunHints,
        cancel: &CancelToken,
    ) -> (BackupReport, Vec<BackupEvent>) {
        let mut events = Vec::new();
        let report = run_tool_command(cmd, hints, cancel, |e| events.push(e)).unwrap();
        (report, events)
    }

    #[test]
    fn backup_runner_success_streams_stdout_to_file_and_parses_progress() {
        let tmp = TempDir::new("ok");
        let out = tmp.0.join("dump.sql");
        let body = r#"
echo "pg_dump: last built-in OID is 16383" >&2
echo "pg_dump: reading user-defined tables" >&2
echo "-- dump for $IDB_TEST_SECRET"
echo 'pg_dump: dumping contents of table "public.a"' >&2
i=0; while [ $i -lt 2000 ]; do echo "INSERT INTO a VALUES ($i);"; i=$((i+1)); done
echo 'pg_dump: dumping contents of table "public.b"' >&2
echo "-- end"
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::PgDump,
            body,
            StdinPlan::Null,
            StdoutPlan::File(out.clone()),
        );
        let hints = RunHints {
            objects_total: Some(2),
            bytes_total: None,
        };
        let (report, events) = collect(&cmd, hints, &CancelToken::new());
        assert_eq!(report.outcome, BackupOutcome::Succeeded, "{:?}", report.log);
        assert_eq!(report.exit_code, Some(0));
        assert_eq!(report.output_path.as_deref(), Some(out.as_path()));
        assert_eq!(report.objects_done, 2);
        assert!(report.errors.is_empty());
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.starts_with("-- dump for hunter2\n"));
        assert!(written.ends_with("INSERT INTO a VALUES (1999);\n-- end\n"));
        assert_eq!(report.bytes, written.len() as u64);
        assert!(!partial_path(&out).exists());

        let progress: Vec<&BackupProgress> = events
            .iter()
            .filter_map(|e| match e {
                BackupEvent::Progress(p) => Some(p),
                _ => None,
            })
            .collect();
        assert!(progress.iter().any(|p| {
            p.phase == BackupPhase::DumpingData
                && p.current_object.as_deref() == Some("public.a")
                && p.objects_done == 1
                && p.objects_total == Some(2)
        }));
        assert_eq!(progress.last().unwrap().phase, BackupPhase::Finishing);
        assert_eq!(progress.last().unwrap().bytes_done, written.len() as u64);
        // command line logged first, without the secret
        match &events[0] {
            BackupEvent::Log(l) => {
                assert!(l.text.starts_with("$ /bin/sh"));
                assert!(!l.text.contains("hunter2"));
            }
            other => panic!("unexpected first event {other:?}"),
        }
    }

    #[test]
    fn backup_runner_failure_exit_code_removes_partial_and_keeps_old_file() {
        let tmp = TempDir::new("fail");
        let out = tmp.0.join("dump.sql");
        std::fs::write(&out, "previous good backup").unwrap();
        let body = r#"
echo "-- partial"
echo "pg_dump: error: query failed: ERROR:  permission denied for table secrets" >&2
echo "pg_dump: detail: Query was: LOCK TABLE public.secrets IN ACCESS SHARE MODE" >&2
exit 1
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::PgDump,
            body,
            StdinPlan::Null,
            StdoutPlan::File(out.clone()),
        );
        let (report, _) = collect(&cmd, RunHints::default(), &CancelToken::new());
        assert_eq!(report.outcome, BackupOutcome::Failed { exit_code: Some(1) });
        assert_eq!(report.output_path, None);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("permission denied"));
        assert!(report.errors[0].contains("\npg_dump: detail: Query was"));
        assert!(!partial_path(&out).exists());
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "previous good backup"
        );
    }

    #[test]
    fn backup_runner_cancel_kills_child_and_removes_partial() {
        let tmp = TempDir::new("cancel");
        let out = tmp.0.join("dump.sql");
        let body = r#"
echo "-- started"
echo 'pg_dump: dumping contents of table "public.big"' >&2
i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done
echo "-- never"
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::PgDump,
            body,
            StdinPlan::Null,
            StdoutPlan::File(out.clone()),
        );
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let t0 = Instant::now();
        let report = run_tool_command(&cmd, RunHints::default(), &cancel, move |e| {
            if let BackupEvent::Progress(p) = &e
                && p.objects_done == 1
            {
                trigger.cancel();
            }
        })
        .unwrap();
        assert_eq!(report.outcome, BackupOutcome::Cancelled);
        assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
        assert!(!out.exists());
        assert!(!partial_path(&out).exists());
    }

    #[test]
    fn backup_runner_restore_feeds_stdin_and_counts_bytes() {
        let tmp = TempDir::new("restore");
        let input = tmp.0.join("in.sql");
        let sql: String = (0..5000).map(|i| format!("INSERT {i};\n")).collect();
        std::fs::write(&input, &sql).unwrap();
        let body = r#"
n=$(wc -c)
echo "CREATE TABLE"
echo "COPY $n"
echo "psql:<stdin>:3: NOTICE:  relation exists, skipping" >&2
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::Psql,
            body,
            StdinPlan::File(input.clone()),
            StdoutPlan::Log,
        );
        let (report, events) = collect(&cmd, RunHints::default(), &CancelToken::new());
        assert_eq!(report.outcome, BackupOutcome::Succeeded, "{:?}", report.log);
        assert_eq!(report.bytes, sql.len() as u64);
        assert_eq!(report.objects_done, 2);
        assert!(
            report
                .log
                .iter()
                .any(|l| l.stream == LogStream::Stdout && l.text == format!("COPY {}", sql.len()))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            BackupEvent::Progress(p) if p.bytes_total == Some(sql.len() as u64)
        )));
        assert_eq!(report.output_path, None);
    }

    #[test]
    fn backup_runner_restore_stop_on_error_and_errors_with_zero_exit() {
        let tmp = TempDir::new("rfail");
        let input = tmp.0.join("bad.sql");
        std::fs::write(&input, "BOGUS;\n".repeat(50_000)).unwrap();
        // Tool exits early without reading all of stdin (stop-on-error).
        let body = r#"
head -c 10 >/dev/null
echo "psql:<stdin>:1: ERROR:  syntax error at or near \"BOGUS\"" >&2
echo "LINE 1: BOGUS;" >&2
exit 3
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::Psql,
            body,
            StdinPlan::File(input.clone()),
            StdoutPlan::Log,
        );
        let (report, _) = collect(&cmd, RunHints::default(), &CancelToken::new());
        assert_eq!(report.outcome, BackupOutcome::Failed { exit_code: Some(3) });
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("syntax error"));
        assert!(report.errors[0].contains("LINE 1: BOGUS;"));

        let body = r#"
cat >/dev/null
echo "ERROR 1064 (42000) at line 1: You have an error in your SQL syntax" >&2
exit 0
"#;
        let cmd = script_command(
            &tmp.0,
            ToolKind::MySql,
            body,
            StdinPlan::File(input),
            StdoutPlan::Log,
        );
        let (report, _) = collect(&cmd, RunHints::default(), &CancelToken::new());
        assert_eq!(report.outcome, BackupOutcome::SucceededWithErrors);
    }

    #[test]
    fn backup_runner_mysql_defaults_file_is_0600_and_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("defaults");
        let seen = tmp.0.join("seen.txt");
        let script = tmp.0.join("tool.sh");
        std::fs::write(
            &script,
            format!(
                "f=\"${{1#--defaults-extra-file=}}\"\nstat -c '%a' \"$f\" > '{seen}'\ncat \"$f\" >> '{seen}'\necho \"$f\" >> '{seen}'\n",
                seen = seen.display()
            ),
        )
        .unwrap();
        // The runner puts --defaults-extra-file first; a launcher forwards it as
        // $1 of the script (/bin/sh itself would parse it as a shell option).
        let launcher = tmp.0.join("launch.sh");
        std::fs::write(
            &launcher,
            format!("#!/bin/sh\nexec /bin/sh '{}' \"$@\"\n", script.display()),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = ToolCommand {
            tool: ToolKind::MySqlDump,
            program: launcher,
            args: Vec::new(),
            env: Vec::new(),
            defaults_file: Some(MysqlDefaultsFile::for_password("p\"w")),
            stdin: StdinPlan::Null,
            stdout: StdoutPlan::Log,
        };
        let mut ok = false;
        for _ in 0..5 {
            match run_tool_command(&cmd, RunHints::default(), &CancelToken::new(), |_| {}) {
                Ok(report) => {
                    assert!(report.outcome.is_success(), "{:?}", report.log);
                    ok = true;
                    break;
                }
                // ETXTBSY from a concurrent fork elsewhere in the test binary.
                Err(BackupError::Spawn { detail, .. }) if detail.contains("busy") => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert!(ok);
        let seen = std::fs::read_to_string(&seen).unwrap();
        let mut lines = seen.lines();
        assert_eq!(lines.next(), Some("600"));
        assert_eq!(lines.next(), Some("[client]"));
        assert_eq!(lines.next(), Some("password=\"p\\\"w\""));
        let path = lines.next().unwrap();
        assert!(path.starts_with(&std::env::temp_dir().display().to_string()));
        assert!(!Path::new(path).exists(), "defaults file must be deleted");
    }

    #[test]
    fn backup_runner_spawn_failure_and_missing_input() {
        let tmp = TempDir::new("spawn");
        let out = tmp.0.join("x.sql");
        let cmd = ToolCommand {
            tool: ToolKind::PgDump,
            program: tmp.0.join("does-not-exist"),
            args: Vec::new(),
            env: Vec::new(),
            defaults_file: None,
            stdin: StdinPlan::Null,
            stdout: StdoutPlan::File(out.clone()),
        };
        assert!(matches!(
            run_tool_command(&cmd, RunHints::default(), &CancelToken::new(), |_| {}),
            Err(BackupError::Spawn { .. })
        ));
        assert!(!partial_path(&out).exists());

        let cmd = ToolCommand {
            stdin: StdinPlan::File(tmp.0.join("missing.sql")),
            stdout: StdoutPlan::Log,
            ..cmd
        };
        assert!(matches!(
            run_tool_command(&cmd, RunHints::default(), &CancelToken::new(), |_| {}),
            Err(BackupError::Io { .. })
        ));
    }

    #[test]
    fn backup_partial_path_appends_suffix() {
        assert_eq!(
            partial_path(Path::new("/a/b/dump.sql")),
            PathBuf::from("/a/b/dump.sql.partial")
        );
    }
}
