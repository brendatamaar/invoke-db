//! Async import executor over `&mut dyn DbSession` (one transaction).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::driver::DbSession;

use super::mapping::{CompiledMapping, CompiledSource};
use super::source::{ResolvedFormat, RowSource, SourceRow, open_source};
use super::sql::{InsertBatcher, InsertMode, InsertStatement, delete_all_sql};
use super::types::{SqlValue, coerce};
use super::{
    ErrorPolicy, ImportFailure, ImportOutcome, ImportPhase, ImportPlan, ImportProgress,
    ImportReport, RowError,
};

const MAX_VALUE_CHARS: usize = 200;

fn truncate_value(v: &str) -> String {
    if v.chars().count() <= MAX_VALUE_CHARS {
        v.to_string()
    } else {
        let mut s: String = v.chars().take(MAX_VALUE_CHARS).collect();
        s.push('…');
        s
    }
}

/// Open the plan's file and run [`run_import`].
///
/// File reads are synchronous and buffered (64 KiB); between batches the
/// future awaits the database, so a multi-thread runtime is recommended.
pub async fn run_import_file(
    session: &mut dyn DbSession,
    plan: &ImportPlan,
    cancel: &AtomicBool,
    progress: &mut (dyn FnMut(ImportProgress) + Send),
) -> ImportReport {
    let started = Instant::now();
    let mut source = match open_source(&plan.path, &plan.source, Some(&plan.source_columns)) {
        Ok(s) => s,
        Err(e) => {
            let mut r = empty_report(ImportOutcome::Failed(ImportFailure::Read(e.to_string())));
            r.elapsed_ms = started.elapsed().as_millis() as u64;
            return r;
        }
    };
    run_import(session, plan, source.as_mut(), cancel, progress).await
}

fn empty_report(outcome: ImportOutcome) -> ImportReport {
    ImportReport {
        outcome,
        rows_read: 0,
        rows_inserted: 0,
        rows_skipped: 0,
        batches: 0,
        errors: Vec::new(),
        errors_total: 0,
        deleted_existing: None,
        warnings: Vec::new(),
        rollback_error: None,
        elapsed_ms: 0,
    }
}

/// Coerce one source row into the compiled column order.
fn coerce_row(
    plan: &ImportPlan,
    compiled: &CompiledMapping,
    row: &SourceRow,
    out: &mut Vec<SqlValue>,
) -> Result<(), RowError> {
    out.clear();
    for col in &compiled.columns {
        match &col.source {
            CompiledSource::Fixed(v) => out.push(v.clone()),
            CompiledSource::Column(i) => {
                let raw = row.cells.get(*i).and_then(|c| c.as_deref());
                match coerce(plan.target.engine, &col.ty, raw, &plan.options.coerce) {
                    Ok(v) => out.push(v),
                    Err(reason) => {
                        return Err(RowError {
                            row: row.row,
                            column: Some(col.name.clone()),
                            value: raw.map(truncate_value),
                            reason,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

struct Run<'a> {
    session: &'a mut dyn DbSession,
    plan: &'a ImportPlan,
    cancel: &'a AtomicBool,
    progress: &'a mut (dyn FnMut(ImportProgress) + Send),
    report: ImportReport,
    bytes_read: u64,
    total_bytes: Option<u64>,
    /// Data row numbers of the pending batch (first, last).
    batch_rows: Option<(u64, u64)>,
}

enum Stop {
    Cancelled,
    Failed(ImportFailure),
}

impl Run<'_> {
    fn emit(&mut self, phase: ImportPhase) {
        let p = ImportProgress {
            phase,
            rows_read: self.report.rows_read,
            rows_inserted: self.report.rows_inserted,
            rows_skipped: self.report.rows_skipped,
            bytes_read: self.bytes_read,
            total_bytes: self.total_bytes,
        };
        (self.progress)(p);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    async fn execute(&mut self, stmt: InsertStatement, rows: (u64, u64)) -> Result<(), Stop> {
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        let res = match self.plan.options.insert_mode {
            InsertMode::Literals => self.session.execute_query(&stmt.sql, 1).await,
            InsertMode::BoundParams => {
                self.session
                    .execute_query_with_params(&stmt.sql, &stmt.params, 1)
                    .await
            }
        };
        match res {
            Ok(_) => {
                self.report.rows_inserted += stmt.rows as u64;
                self.report.batches += 1;
                self.emit(ImportPhase::Inserting);
                Ok(())
            }
            Err(crate::driver::DbError::Cancelled) => Err(Stop::Cancelled),
            Err(e) if self.cancelled() => {
                let _ = e;
                Err(Stop::Cancelled)
            }
            Err(e) => Err(Stop::Failed(ImportFailure::Database {
                message: e.to_string(),
                first_row: Some(rows.0),
                last_row: Some(rows.1),
            })),
        }
    }

    /// Record a bad row per policy; `Err` aborts.
    fn reject(&mut self, err: RowError) -> Result<(), Stop> {
        self.report.errors_total += 1;
        match self.plan.options.error_policy {
            ErrorPolicy::Abort => {
                self.report.errors.push(err.clone());
                Err(Stop::Failed(ImportFailure::InvalidRow(err)))
            }
            ErrorPolicy::SkipInvalid { max_errors_kept } => {
                self.report.rows_skipped += 1;
                if self.report.errors.len() < max_errors_kept {
                    self.report.errors.push(err);
                }
                Ok(())
            }
        }
    }

    async fn body(
        &mut self,
        compiled: &CompiledMapping,
        source: &mut dyn RowSource,
    ) -> Result<(), Stop> {
        let engine = self.plan.target.engine;
        if self.plan.options.delete_existing {
            self.emit(ImportPhase::DeletingExisting);
            let sql = delete_all_sql(
                engine,
                self.plan.target.schema.as_deref(),
                &self.plan.target.table,
            )
            .map_err(|e| {
                Stop::Failed(ImportFailure::Database {
                    message: e,
                    first_row: None,
                    last_row: None,
                })
            })?;
            match self.session.execute_query(&sql, 1).await {
                Ok(r) => self.report.deleted_existing = Some(r.affected_rows.unwrap_or(0)),
                Err(e) => {
                    return Err(if self.cancelled() {
                        Stop::Cancelled
                    } else {
                        Stop::Failed(ImportFailure::Database {
                            message: e.to_string(),
                            first_row: None,
                            last_row: None,
                        })
                    });
                }
            }
        }

        let mut batcher = InsertBatcher::new(
            engine,
            self.plan.options.insert_mode,
            self.plan.options.limits(engine),
            compiled.insert_prefix.clone(),
            compiled.columns.len(),
        );
        let mut values = Vec::with_capacity(compiled.columns.len());
        self.emit(ImportPhase::Inserting);
        loop {
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            let Some(next) = source.next_row() else {
                break;
            };
            self.bytes_read = source.bytes_read();
            let row = match next {
                Ok(r) => r,
                Err(e) if e.fatal => {
                    return Err(Stop::Failed(ImportFailure::Read(match e.row {
                        Some(r) => format!("row {r}: {}", e.message),
                        None => e.message,
                    })));
                }
                Err(e) => {
                    self.report.rows_read += 1;
                    self.reject(RowError {
                        row: e.row.unwrap_or(self.report.rows_read),
                        column: None,
                        value: None,
                        reason: e.message,
                    })?;
                    continue;
                }
            };
            self.report.rows_read += 1;
            if self.report.rows_read.is_multiple_of(10_000) {
                self.emit(ImportPhase::Inserting);
            }
            if let Err(err) = coerce_row(self.plan, compiled, &row, &mut values) {
                self.reject(err)?;
                continue;
            }
            if let Some(stmt) = batcher.push(&values) {
                let rows = self.batch_rows.take().unwrap_or((row.row, row.row));
                self.execute(stmt, rows).await?;
            }
            self.batch_rows = Some(match self.batch_rows {
                Some((first, _)) => (first, row.row),
                None => (row.row, row.row),
            });
        }
        self.bytes_read = source.bytes_read();
        if let Some(stmt) = batcher.take() {
            let rows = self.batch_rows.take().unwrap_or((0, 0));
            self.execute(stmt, rows).await?;
        }
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        Ok(())
    }
}

/// Import every row of `source` into `plan.target` in one transaction.
///
/// * Validation errors in the mapping return `Failed(Invalid)` without
///   touching the session.
/// * `begin_tx` … optional `DELETE FROM` … batched `INSERT`s … `commit_tx`.
/// * Any database error, fatal read error, invalid row under
///   [`ErrorPolicy::Abort`], or `cancel` becoming `true` triggers
///   `rollback_tx`; the table is left exactly as before.
/// * `progress` is called at start, after every executed batch, every
///   10 000 rows read, and before commit / rollback.
///
/// To interrupt a long-running batch promptly, the caller may additionally
/// fire the session's [`CancelHandle`](crate::driver::CancelHandle) after
/// setting `cancel`; a resulting `DbError::Cancelled` is reported as
/// [`ImportOutcome::Cancelled`].
pub async fn run_import(
    session: &mut dyn DbSession,
    plan: &ImportPlan,
    source: &mut dyn RowSource,
    cancel: &AtomicBool,
    progress: &mut (dyn FnMut(ImportProgress) + Send),
) -> ImportReport {
    let started = Instant::now();
    let finish = |mut r: ImportReport| {
        r.elapsed_ms = started.elapsed().as_millis() as u64;
        r
    };

    let compiled = match plan.compile() {
        Ok(c) => c,
        Err(issues) => {
            return finish(empty_report(ImportOutcome::Failed(ImportFailure::Invalid(
                issues,
            ))));
        }
    };
    if matches!(source.format(), ResolvedFormat::Csv { .. })
        && source.columns() != plan.source_columns.as_slice()
    {
        return finish(empty_report(ImportOutcome::Failed(ImportFailure::Read(
            format!(
                "the file's columns changed since the preview (now: {})",
                source.columns().join(", ")
            ),
        ))));
    }

    let mut run = Run {
        session,
        plan,
        cancel,
        progress,
        report: empty_report(ImportOutcome::Committed),
        bytes_read: 0,
        total_bytes: source.total_bytes(),
        batch_rows: None,
    };
    run.report.warnings = compiled.warnings.clone();
    run.emit(ImportPhase::Starting);

    if cancel.load(Ordering::SeqCst) {
        run.report.outcome = ImportOutcome::Cancelled;
        return finish(run.report);
    }
    if let Err(e) = run.session.begin_tx().await {
        run.report.outcome = ImportOutcome::Failed(ImportFailure::Database {
            message: format!("BEGIN failed: {e}"),
            first_row: None,
            last_row: None,
        });
        return finish(run.report);
    }

    let result = run.body(&compiled, source).await;
    let result = match result {
        Ok(()) => {
            run.emit(ImportPhase::Committing);
            match run.session.commit_tx().await {
                Ok(()) => Ok(()),
                Err(e) => Err(Stop::Failed(ImportFailure::Database {
                    message: format!("COMMIT failed: {e}"),
                    first_row: None,
                    last_row: None,
                })),
            }
        }
        Err(stop) => Err(stop),
    };

    match result {
        Ok(()) => run.report.outcome = ImportOutcome::Committed,
        Err(stop) => {
            run.emit(ImportPhase::RollingBack);
            if let Err(e) = run.session.rollback_tx().await {
                run.report.rollback_error = Some(e.to_string());
            }
            run.report.outcome = match stop {
                Stop::Cancelled => ImportOutcome::Cancelled,
                Stop::Failed(f) => ImportOutcome::Failed(f),
            };
        }
    }
    finish(run.report)
}
