//! Executor + end-to-end tests against an in-memory fake `DbSession`.

use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use crate::driver::{
    BoxFuture, CancelHandle, DbEngine, DbError, DbSession, NamedParam, PageBatch, StatementResult,
};
use crate::schema::ColumnInfo;

use super::*;

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

struct NoCancel;
impl CancelHandle for NoCancel {
    fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Debug, Default)]
struct FakeSession {
    log: Vec<String>,
    params: Vec<Vec<NamedParam>>,
    /// Fail the n-th (1-based) INSERT.
    fail_insert: Option<usize>,
    inserts: usize,
    /// Set this flag after the n-th INSERT (simulates a user cancel).
    cancel_after: Option<(usize, Arc<AtomicBool>)>,
}

impl FakeSession {
    fn record(&mut self, sql: &str) -> Result<StatementResult, DbError> {
        self.log.push(sql.to_string());
        if sql.starts_with("INSERT") {
            self.inserts += 1;
            if self.fail_insert == Some(self.inserts) {
                return Err(DbError::QueryError {
                    code: Some("23505".into()),
                    message: "duplicate key".into(),
                });
            }
            if let Some((n, flag)) = &self.cancel_after
                && *n == self.inserts
            {
                flag.store(true, Ordering::SeqCst);
            }
        }
        Ok(StatementResult {
            affected_rows: Some(3),
            schema: None,
            first_page: None,
        })
    }
}

impl DbSession for FakeSession {
    fn engine(&self) -> DbEngine {
        DbEngine::Postgres
    }
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(NoCancel)
    }
    fn execute_query<'a>(
        &'a mut self,
        sql: &'a str,
        _initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        let r = self.record(sql);
        Box::pin(async move { r })
    }
    fn execute_query_with_params<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [NamedParam],
        _initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        self.params.push(params.to_vec());
        let r = self.record(sql);
        Box::pin(async move { r })
    }
    fn fetch_next_page<'a>(&'a mut self, _: usize) -> BoxFuture<'a, Result<PageBatch, DbError>> {
        Box::pin(async { Err(DbError::Internal("no portal".into())) })
    }
    fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async { Ok(()) })
    }
    fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        self.log.push("BEGIN".into());
        Box::pin(async { Ok(()) })
    }
    fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        self.log.push("COMMIT".into());
        Box::pin(async { Ok(()) })
    }
    fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        self.log.push("ROLLBACK".into());
        Box::pin(async { Ok(()) })
    }
    fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async { Ok(()) })
    }
    fn close<'a>(self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async { Ok(()) })
    }
}

static FILE_ID: AtomicU64 = AtomicU64::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new(ext: &str, content: &[u8]) -> Self {
        let id = FILE_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "invoke_db_import_unit_{}_{id}.{ext}",
            std::process::id()
        ));
        std::fs::File::create(&path)
            .and_then(|mut f| f.write_all(content))
            .expect("write temp file");
        Self(path)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>, pk: bool) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: ty.into(),
        nullable,
        default_expr: default.map(str::to_string),
        is_primary_key: pk,
        ordinal: 0,
        privileges: None,
    }
}

fn target() -> ImportTarget {
    ImportTarget {
        engine: DbEngine::Postgres,
        schema: Some("public".into()),
        table: "people".into(),
        columns: vec![
            col("id", "integer", false, None, true),
            col("name", "text", false, None, false),
            col("born", "date", true, None, false),
            col("active", "boolean", true, Some("true"), false),
        ],
    }
}

fn plan_for(file: &TempFile, opts: ImportOptions) -> ImportPlan {
    let preview = preview_file(&file.0, &SourceOptions::default(), 10).expect("preview");
    let target = target();
    let mapping = auto_map(&preview.columns, &target.columns);
    ImportPlan {
        path: file.0.clone(),
        source: SourceOptions::default(),
        source_columns: preview.columns,
        target,
        mapping,
        options: opts,
    }
}

fn run(
    plan: &ImportPlan,
    session: &mut FakeSession,
    cancel: &AtomicBool,
) -> (ImportReport, Vec<ImportProgress>) {
    let mut events = Vec::new();
    let report = block_on(run_import_file(session, plan, cancel, &mut |p| {
        events.push(p)
    }));
    (report, events)
}

const CSV: &[u8] =
    b"id;Name;born;active\r\n1;Ann;2000-01-02;yes\r\n2;O'Neil;;no\r\n3;Cy;1999-12-31;\r\n";

#[test]
fn csv_import_commits_in_batches() {
    let f = TempFile::new("csv", CSV);
    let plan = plan_for(
        &f,
        ImportOptions {
            batch_rows: Some(2),
            ..ImportOptions::default()
        },
    );
    let mut s = FakeSession::default();
    let (report, events) = run(&plan, &mut s, &AtomicBool::new(false));
    assert_eq!(report.outcome, ImportOutcome::Committed, "{report:?}");
    assert_eq!(
        (report.rows_read, report.rows_inserted, report.batches),
        (3, 3, 2)
    );
    assert_eq!(s.log.first().map(String::as_str), Some("BEGIN"));
    assert_eq!(s.log.last().map(String::as_str), Some("COMMIT"));
    assert_eq!(
        s.log[1],
        r#"INSERT INTO "public"."people" ("id", "name", "born", "active") VALUES (1, 'Ann', '2000-01-02', TRUE), (2, 'O''Neil', NULL, FALSE)"#
    );
    assert_eq!(
        s.log[2],
        r#"INSERT INTO "public"."people" ("id", "name", "born", "active") VALUES (3, 'Cy', '1999-12-31', NULL)"#
    );
    assert_eq!(events.first().unwrap().phase, ImportPhase::Starting);
    assert!(events.iter().any(|e| e.phase == ImportPhase::Committing));
    let last = events.last().unwrap();
    assert_eq!(last.bytes_read, CSV.len() as u64);
    assert_eq!(last.fraction(), Some(1.0));
    assert!(report.summary().starts_with("Imported 3 rows"));
}

#[test]
fn invalid_row_abort_rolls_back() {
    let f = TempFile::new(
        "csv",
        b"id,name,born\n1,a,2000-01-01\nx,b,2000-01-01\n3,c,2000-01-01\n",
    );
    let plan = plan_for(&f, ImportOptions::default());
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    match &report.outcome {
        ImportOutcome::Failed(ImportFailure::InvalidRow(e)) => {
            assert_eq!(e.row, 2);
            assert_eq!(e.column.as_deref(), Some("id"));
            assert_eq!(e.value.as_deref(), Some("x"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(s.log, ["BEGIN", "ROLLBACK"]);
    assert!(report.summary().contains("nothing was written"));
}

#[test]
fn skip_policy_caps_error_list() {
    let mut csv = b"id,name\n".to_vec();
    for i in 0..10 {
        csv.extend_from_slice(format!("bad{i},n\n{i},ok\n").as_bytes());
    }
    csv.extend_from_slice(b"1,2,3\n");
    let f = TempFile::new("csv", &csv);
    let plan = plan_for(
        &f,
        ImportOptions {
            error_policy: ErrorPolicy::SkipInvalid { max_errors_kept: 3 },
            ..ImportOptions::default()
        },
    );
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert!(report.committed());
    assert_eq!(report.rows_read, 21);
    assert_eq!(report.rows_inserted, 10);
    assert_eq!(report.rows_skipped, 11);
    assert_eq!(report.errors_total, 11);
    assert_eq!(report.errors.len(), 3);
    assert_eq!(report.errors[0].row, 1);
}

#[test]
fn database_error_rolls_back_with_row_range() {
    let f = TempFile::new("csv", b"id,name\n1,a\n2,b\n3,c\n4,d\n5,e\n");
    let plan = plan_for(
        &f,
        ImportOptions {
            batch_rows: Some(2),
            ..ImportOptions::default()
        },
    );
    let mut s = FakeSession {
        fail_insert: Some(2),
        ..FakeSession::default()
    };
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert_eq!(
        report.outcome,
        ImportOutcome::Failed(ImportFailure::Database {
            message: "query error: duplicate key".into(),
            first_row: Some(3),
            last_row: Some(4),
        })
    );
    assert_eq!(s.log.last().map(String::as_str), Some("ROLLBACK"));
    assert!(report.outcome != ImportOutcome::Committed);
}

#[test]
fn cancel_mid_import_rolls_back() {
    let f = TempFile::new("csv", b"id,name\n1,a\n2,b\n3,c\n4,d\n5,e\n");
    let plan = plan_for(
        &f,
        ImportOptions {
            batch_rows: Some(2),
            ..ImportOptions::default()
        },
    );
    let flag = Arc::new(AtomicBool::new(false));
    let mut s = FakeSession {
        cancel_after: Some((1, Arc::clone(&flag))),
        ..FakeSession::default()
    };
    let (report, events) = run(&plan, &mut s, &flag);
    assert_eq!(report.outcome, ImportOutcome::Cancelled);
    assert_eq!(s.inserts, 1);
    assert_eq!(s.log.last().map(String::as_str), Some("ROLLBACK"));
    assert_eq!(events.last().unwrap().phase, ImportPhase::RollingBack);

    // Cancelled before start: the session is never touched.
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(true));
    assert_eq!(report.outcome, ImportOutcome::Cancelled);
    assert!(s.log.is_empty());
}

#[test]
fn invalid_mapping_never_touches_session() {
    let f = TempFile::new("csv", b"x,y\n1,2\n");
    let plan = plan_for(&f, ImportOptions::default());
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert!(matches!(
        report.outcome,
        ImportOutcome::Failed(ImportFailure::Invalid(_))
    ));
    assert!(s.log.is_empty());
}

#[test]
fn delete_existing_and_bound_params_and_constants() {
    let f = TempFile::new(
        "json",
        br#"[{"id": 7, "name": "J\\son", "born": "2001-02-03T00:00:00Z"}]"#,
    );
    let mut plan = plan_for(
        &f,
        ImportOptions {
            delete_existing: true,
            insert_mode: InsertMode::BoundParams,
            ..ImportOptions::default()
        },
    );
    plan.mapping
        .iter_mut()
        .find(|m| m.target == "active")
        .unwrap()
        .source = ValueSource::Constant("off".into());
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert!(report.committed(), "{report:?}");
    assert_eq!(report.deleted_existing, Some(3));
    assert_eq!(s.log[1], r#"DELETE FROM "public"."people""#);
    assert_eq!(
        s.log[2],
        r#"INSERT INTO "public"."people" ("id", "name", "born", "active") VALUES (:p0, :p1, :p2, :p3)"#
    );
    let p: Vec<_> = s.params[0].iter().map(|(_, v)| v.clone()).collect();
    use crate::driver::ParamValue::Text;
    assert_eq!(
        p,
        [
            Text("7".into()),
            Text("J\\son".into()),
            Text("2001-02-03".into()),
            Text("0".into())
        ]
    );
}

#[test]
fn csv_header_change_is_detected() {
    let f = TempFile::new("csv", b"id,name\n1,a\n");
    let mut plan = plan_for(&f, ImportOptions::default());
    std::fs::write(&f.0, b"name,id\na,1\n").unwrap();
    plan.source_columns = vec!["id".into(), "name".into()];
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert!(
        matches!(report.outcome, ImportOutcome::Failed(ImportFailure::Read(ref m)) if m.contains("changed"))
    );
    assert!(s.log.is_empty());
}

#[test]
fn preview_detects_formats_and_truncates() {
    let f = TempFile::new("txt", b"a\tb\n1\t2\n3\t4\n5\t6\n");
    let p = preview_file(&f.0, &SourceOptions::default(), 2).unwrap();
    assert_eq!(p.format, ResolvedFormat::Csv { delimiter: b'\t' });
    assert_eq!(p.columns, ["a", "b"]);
    assert_eq!(p.rows.len(), 2);
    assert!(p.truncated);

    let f = TempFile::new("data", b"\n {\"k\": 1}\n{\"k\": 2, \"j\": null}\n");
    let p = preview_file(&f.0, &SourceOptions::default(), 10).unwrap();
    assert_eq!(p.format, ResolvedFormat::JsonLines);
    assert_eq!(p.columns, ["k", "j"]);
    assert!(!p.truncated);

    let f = TempFile::new("json", b"  [ ]");
    let p = preview_file(&f.0, &SourceOptions::default(), 10).unwrap();
    assert_eq!(p.format, ResolvedFormat::JsonArray);

    let forced = SourceOptions {
        format: FormatChoice::Csv,
        ..SourceOptions::default()
    };
    let f = TempFile::new("json", b"{\"a\": 1}\n");
    assert!(matches!(
        preview_file(&f.0, &forced, 10).unwrap().format,
        ResolvedFormat::Csv { .. }
    ));

    assert!(matches!(
        preview_file(
            std::path::Path::new("/definitely/missing.csv"),
            &SourceOptions::default(),
            1
        ),
        Err(ImportError::Io { .. })
    ));
}

#[test]
fn json_fatal_error_mid_stream_rolls_back() {
    let f = TempFile::new(
        "json",
        br#"[{"id": 1, "name": "a"}, {"id": 2, "name": oops}]"#,
    );
    let plan = plan_for(&f, ImportOptions::default());
    let mut s = FakeSession::default();
    let (report, _) = run(&plan, &mut s, &AtomicBool::new(false));
    assert!(
        matches!(
            report.outcome,
            ImportOutcome::Failed(ImportFailure::Read(_))
        ),
        "{report:?}"
    );
    assert_eq!(s.log, ["BEGIN", "ROLLBACK"]);
}
