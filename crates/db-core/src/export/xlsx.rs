//! Streaming `.xlsx` export (Phase 8): an extension of the Phase 4 export pipeline that
//! writes [`ResultPage`] chunks into an Excel workbook using `rust_xlsxwriter`'s
//! constant-memory mode, so exporting millions of rows keeps memory flat.
//!
//! # Lifecycle
//!
//! [`XlsxExporter`] mirrors [`super::StreamingExporter`]: `create`/`to_writer` → repeated
//! [`XlsxExporter::write_page`] → [`XlsxExporter::finish`]. Rows are streamed row by row
//! into per-worksheet temporary files (in the OS temp dir or [`XlsxOptions::temp_dir`]);
//! the `.xlsx` zip package itself is only assembled in `finish`.
//!
//! * **Path target** ([`XlsxExporter::create`]): `finish` saves to a hidden sibling
//!   `.<file>.partial` file and atomically renames it over the destination, so the
//!   destination is never left half-written. Dropping the exporter without calling
//!   `finish` (cancel or mid-stream error) leaves the destination untouched; the
//!   worksheet temp files are anonymous and removed by the OS when dropped.
//! * **Writer target** ([`XlsxExporter::to_writer`]): the package is written to the
//!   writer only during `finish`.
//!
//! # Cell typing
//!
//! | Source                                   | Excel cell                                   |
//! |------------------------------------------|----------------------------------------------|
//! | `Bool`                                   | boolean                                      |
//! | `Int16`/`Int32`, `Int64` within ±2^53    | number                                       |
//! | `Int64` beyond ±2^53                     | text (would lose precision as `f64`)         |
//! | `Float32`/`Float64` finite               | number (`f32` via its shortest decimal form) |
//! | `Float*` NaN/±inf                        | text (`NaN`, `inf`, `-inf`)                  |
//! | `Timestamp`                              | datetime number + format (UTC wall time)     |
//! | `Text` typed `date`/`timestamp`/`time`…  | datetime/time number + format if parseable   |
//! | `Text` typed `numeric`/`decimal`/ints…   | number if ≤ 15 significant digits            |
//! | `Uuid`, other `Text`                     | text                                         |
//! | `Bytes`                                  | `\x…` hex text (same as CSV)                 |
//! | NULL                                     | blank cell, or `null_text` when non-empty     |
//!
//! Excel can only represent dates from 1900-01-01 to 9999-12-31; anything outside that
//! range (and anything unparseable) falls back to the same text the CSV export writes.
//! Strings are truncated at Excel's 32,767 UTF-16 unit cell limit and characters that are
//! invalid in XML 1.0 (C0 controls except TAB/LF/CR, U+FFFE, U+FFFF) are stripped; both
//! are counted in [`XlsxExportReport`].

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rust_xlsxwriter::{DocProperties, Format, Workbook, Worksheet, XlsxError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{ExportError, ExportOptions, ExportStats};
use crate::storage::{ColumnData, ColumnMeta, ResultPage, format_pg_timestamp, format_uuid};

/// Maximum number of rows in one Excel worksheet (including the header row).
pub const EXCEL_MAX_ROWS: u32 = 1_048_576;
/// Maximum number of columns in one Excel worksheet.
pub const EXCEL_MAX_COLS: usize = 16_384;
/// Maximum number of characters (UTF-16 code units) Excel stores in one cell.
pub const EXCEL_MAX_CELL_CHARS: usize = 32_767;
/// Maximum length of an Excel worksheet name.
pub const EXCEL_MAX_SHEET_NAME_CHARS: usize = 31;
/// Largest integer magnitude exactly representable as an `f64` (2^53).
pub const EXCEL_MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_992;
/// Characters Excel forbids in worksheet names.
pub const SHEET_NAME_FORBIDDEN_CHARS: [char; 7] = ['[', ']', ':', '*', '?', '/', '\\'];

/// Number of data rows per sheet sampled to size column widths.
const WIDTH_SAMPLE_ROWS: u32 = 200;
const MIN_COL_WIDTH: f64 = 6.0;
const MAX_COL_WIDTH: f64 = 60.0;
/// Significant decimal digits Excel (IEEE-754 double) displays and round-trips exactly.
const MAX_EXACT_SIGNIFICANT_DIGITS: usize = 15;
/// Largest decimal scale that gets a fixed `0.00…` number format.
const MAX_FORMATTED_SCALE: usize = 10;

/// Unix days of 1900-01-01, Excel's first representable date (serial 1).
const EXCEL_MIN_UNIX_DAYS: i64 = -25_567;
/// Unix days of 1900-03-01, the first date after Excel's fictitious 1900-02-29.
const EXCEL_LEAP_BUG_UNIX_DAYS: i64 = -25_508;
/// Unix days of 9999-12-31, Excel's last representable date.
const EXCEL_MAX_UNIX_DAYS: i64 = 2_932_896;
/// Unix days → Excel serial offset for dates on/after 1900-03-01.
const EXCEL_UNIX_EPOCH_SERIAL: i64 = 25_569;
/// Postgres epoch (2000-01-01) expressed in Unix microseconds.
const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;

const FMT_DATE: &str = "yyyy-mm-dd";
const FMT_DATETIME: &str = "yyyy-mm-dd hh:mm:ss";
const FMT_DATETIME_MS: &str = "yyyy-mm-dd hh:mm:ss.000";
const FMT_TIME: &str = "hh:mm:ss";
const FMT_TIME_MS: &str = "hh:mm:ss.000";
const FMT_DURATION: &str = "[h]:mm:ss";

/// XLSX-specific export options. Complements (does not replace) the shared
/// [`ExportOptions`]: `null_text`, `include_headers` and `table_name` still come from there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct XlsxOptions {
    /// Worksheet name. Empty → derived from the table name (sanitized), else `Sheet1`.
    /// A non-empty name must satisfy [`validate_sheet_name`].
    pub sheet_name: String,
    /// Write dates/timestamps/times as Excel datetimes (`true`) or as ISO text (`false`).
    pub typed_dates: bool,
    /// Freeze the header row (only when headers are included).
    pub freeze_header: bool,
    /// Add an autofilter over the header + data range (only when headers are included).
    pub autofilter: bool,
    /// Rows per worksheet including the header; clamped to `[2, EXCEL_MAX_ROWS]`.
    /// Only lowered in tests to exercise sheet rollover.
    pub rows_per_sheet: u32,
    /// Directory for the constant-memory worksheet temp files (default: OS temp dir).
    pub temp_dir: Option<PathBuf>,
}

impl Default for XlsxOptions {
    fn default() -> Self {
        Self {
            sheet_name: String::new(),
            typed_dates: true,
            freeze_header: true,
            autofilter: true,
            rows_per_sheet: EXCEL_MAX_ROWS,
            temp_dir: None,
        }
    }
}

/// Why a worksheet name is rejected by Excel.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SheetNameError {
    #[error("sheet name must not be empty")]
    Empty,
    #[error("sheet name is {chars} characters; Excel allows at most 31")]
    TooLong { chars: usize },
    #[error("sheet name must not contain '{0}' (forbidden: [ ] : * ? / \\)")]
    ForbiddenChar(char),
    #[error("sheet name must not start or end with an apostrophe")]
    Apostrophe,
    #[error("\"History\" is reserved by Excel")]
    Reserved,
}

/// Validate a worksheet name against Excel's rules (≤ 31 chars, none of `[]:*?/\`,
/// no leading/trailing apostrophe, not `History`).
pub fn validate_sheet_name(name: &str) -> Result<(), SheetNameError> {
    if name.is_empty() {
        return Err(SheetNameError::Empty);
    }
    let chars = name.chars().count();
    if chars > EXCEL_MAX_SHEET_NAME_CHARS {
        return Err(SheetNameError::TooLong { chars });
    }
    if let Some(ch) = name
        .chars()
        .find(|c| SHEET_NAME_FORBIDDEN_CHARS.contains(c) || c.is_control())
    {
        return Err(SheetNameError::ForbiddenChar(ch));
    }
    if name.starts_with('\'') || name.ends_with('\'') {
        return Err(SheetNameError::Apostrophe);
    }
    if name.eq_ignore_ascii_case("history") {
        return Err(SheetNameError::Reserved);
    }
    Ok(())
}

/// Turn arbitrary text (e.g. a table name) into a valid worksheet name: forbidden and
/// control characters become `_`, apostrophes are trimmed from the ends, the result is
/// truncated to 31 chars. Returns `fallback` if nothing usable remains.
pub fn sanitize_sheet_name(raw: &str, fallback: &str) -> String {
    let replaced: String = raw
        .trim()
        .chars()
        .map(|c| {
            if SHEET_NAME_FORBIDDEN_CHARS.contains(&c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = replaced.trim_matches('\'').trim();
    let truncated: String = trimmed.chars().take(EXCEL_MAX_SHEET_NAME_CHARS).collect();
    let truncated = truncated.trim_end_matches('\'').trim_end().to_string();
    if truncated.is_empty() || validate_sheet_name(&truncated).is_err() {
        fallback.to_string()
    } else {
        truncated
    }
}

/// Name of the `index`-th (1-based) worksheet. Without a base name: `Sheet1`, `Sheet2`, …;
/// with one: `base`, `base (2)`, `base (3)`, … (base shortened to stay ≤ 31 chars).
pub fn rollover_sheet_name(base: Option<&str>, index: usize) -> String {
    match base {
        None => format!("Sheet{index}"),
        Some(base) if index <= 1 => base.to_string(),
        Some(base) => {
            let suffix = format!(" ({index})");
            let keep = EXCEL_MAX_SHEET_NAME_CHARS.saturating_sub(suffix.chars().count());
            let head: String = base.chars().take(keep).collect();
            let head = head.trim_end_matches('\'').trim_end();
            format!("{head}{suffix}")
        }
    }
}

/// Layout applied to one finished worksheet (exposed for diagnostics and tests).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct XlsxSheetLayout {
    pub name: String,
    /// Rows written to this sheet, including the header row.
    pub rows: u32,
    pub has_header: bool,
    pub frozen_header: bool,
    /// Autofilter range `(first_row, first_col, last_row, last_col)`, zero-based.
    pub autofilter: Option<(u32, u16, u32, u16)>,
    /// Column widths in Excel character units.
    pub column_widths: Vec<f64>,
}

/// Detailed outcome of an XLSX export.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct XlsxExportReport {
    pub stats: ExportStats,
    pub sheets: Vec<XlsxSheetLayout>,
    /// Text cells cut at Excel's 32,767-character limit.
    pub truncated_cells: usize,
    /// Text cells that had XML-invalid control characters removed.
    pub sanitized_cells: usize,
    /// Numeric values written as text because `f64` would lose precision (or NaN/inf).
    pub numbers_as_text: usize,
    /// Date/time values written as text (outside Excel's range or unparseable).
    pub dates_as_text: usize,
}

impl XlsxExportReport {
    /// Human-readable warnings worth surfacing next to the export result.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.sheets.len() > 1 {
            out.push(format!(
                "Rows were split across {} worksheets (Excel limit {} rows per sheet)",
                self.sheets.len(),
                EXCEL_MAX_ROWS
            ));
        }
        if self.truncated_cells > 0 {
            out.push(format!(
                "{} cell(s) truncated to Excel's {EXCEL_MAX_CELL_CHARS}-character limit",
                self.truncated_cells
            ));
        }
        if self.sanitized_cells > 0 {
            out.push(format!(
                "{} cell(s) had control characters removed",
                self.sanitized_cells
            ));
        }
        if self.numbers_as_text > 0 {
            out.push(format!(
                "{} number(s) kept as text to avoid precision loss",
                self.numbers_as_text
            ));
        }
        if self.dates_as_text > 0 {
            out.push(format!(
                "{} date/time value(s) outside Excel's range kept as text",
                self.dates_as_text
            ));
        }
        out
    }
}

/// How `Text` cells of a column are interpreted, derived from the column's type name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextHint {
    Plain,
    /// `numeric`/`decimal`: number with a fixed-scale format when exact.
    Decimal,
    /// Integer/float type names that arrive as text (e.g. `BIGINT UNSIGNED`, SQLite).
    Number,
    /// `date`/`timestamp`/`datetime`…: Excel datetime when parseable.
    DateTime,
    /// `time`: fraction of a day (or `[h]:mm:ss` duration ≥ 24 h).
    Time,
}

fn classify_text_hint(type_name: &str) -> TextHint {
    let lower = type_name.trim().to_ascii_lowercase();
    // Strip `(p,s)` modifiers and MySQL attributes.
    let base = match lower.find('(') {
        Some(idx) => {
            let mut s = lower[..idx].to_string();
            if let Some(close) = lower[idx..].find(')') {
                s.push_str(&lower[idx + close + 1..]);
            }
            s
        }
        None => lower,
    };
    let base = base
        .replace(" unsigned", "")
        .replace(" zerofill", "")
        .trim()
        .to_string();
    match base.as_str() {
        "numeric" | "decimal" | "dec" | "number" | "fixed" => TextHint::Decimal,
        "bigint" | "int8" | "integer" | "int" | "int4" | "int2" | "smallint" | "tinyint"
        | "mediumint" | "year" | "real" | "float" | "float4" | "float8" | "double"
        | "double precision" => TextHint::Number,
        "date"
        | "timestamp"
        | "timestamptz"
        | "datetime"
        | "datetime2"
        | "smalldatetime"
        | "timestamp without time zone"
        | "timestamp with time zone" => TextHint::DateTime,
        "time" | "time without time zone" => TextHint::Time,
        _ => TextHint::Plain,
    }
}

/// Destination of the finished workbook.
enum XlsxTarget {
    Path(PathBuf),
    Writer(Box<dyn Write + Send>),
}

/// Pre-built cell formats shared by all worksheets.
struct Formats {
    header: Format,
    date: Format,
    datetime: Format,
    datetime_ms: Format,
    time: Format,
    time_ms: Format,
    duration: Format,
    /// `0.0`, `0.00`, … indexed by scale (index 0 unused).
    decimals: Vec<Format>,
}

impl Formats {
    fn new() -> Self {
        let decimals = (0..=MAX_FORMATTED_SCALE)
            .map(|scale| {
                if scale == 0 {
                    Format::new()
                } else {
                    Format::new().set_num_format(format!("0.{}", "0".repeat(scale)))
                }
            })
            .collect();
        Self {
            header: Format::new().set_bold(),
            date: Format::new().set_num_format(FMT_DATE),
            datetime: Format::new().set_num_format(FMT_DATETIME),
            datetime_ms: Format::new().set_num_format(FMT_DATETIME_MS),
            time: Format::new().set_num_format(FMT_TIME),
            time_ms: Format::new().set_num_format(FMT_TIME_MS),
            duration: Format::new().set_num_format(FMT_DURATION),
            decimals,
        }
    }
}

/// Running counters folded into [`XlsxExportReport`].
#[derive(Debug, Default, Clone, Copy)]
struct Counters {
    truncated: usize,
    sanitized: usize,
    numbers_as_text: usize,
    dates_as_text: usize,
}

/// Immutable per-export cell-writing context.
struct CellCtx {
    formats: Formats,
    hints: Vec<TextHint>,
    typed_dates: bool,
    /// Sanitized `null_text`; `None` → leave NULL cells blank.
    null_text: Option<String>,
}

/// Constant-memory streaming `.xlsx` exporter. See the module docs for the lifecycle and
/// the cell typing rules.
pub struct XlsxExporter {
    workbook: Workbook,
    target: XlsxTarget,
    columns: Vec<ColumnMeta>,
    ctx: CellCtx,
    include_headers: bool,
    freeze_header: bool,
    autofilter: bool,
    rows_per_sheet: u32,
    sheet_base: Option<String>,
    /// Zero-based index of the worksheet currently written.
    sheet_idx: usize,
    /// Next zero-based row in the current worksheet.
    next_row: u32,
    /// Width samples (max display chars) for the current worksheet.
    widths: Vec<usize>,
    sheets: Vec<XlsxSheetLayout>,
    rows_written: usize,
    counters: Counters,
    scratch: String,
}

impl XlsxExporter {
    /// Stream into the `.xlsx` file at `path` (written atomically in [`Self::finish`]).
    /// Missing parent directories are created.
    pub fn create(
        path: impl AsRef<Path>,
        columns: &[ColumnMeta],
        options: &ExportOptions,
        xlsx: &XlsxOptions,
    ) -> Result<Self, ExportError> {
        let path = path.as_ref().to_path_buf();
        if path.file_name().is_none() {
            return Err(ExportError::InvalidConfig(format!(
                "export path {} has no file name",
                path.display()
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        Self::new(XlsxTarget::Path(path), columns, options, xlsx)
    }

    /// Stream into an arbitrary writer; the zip package is written during [`Self::finish`].
    pub fn to_writer<W: Write + Send + 'static>(
        writer: W,
        columns: &[ColumnMeta],
        options: &ExportOptions,
        xlsx: &XlsxOptions,
    ) -> Result<Self, ExportError> {
        Self::new(XlsxTarget::Writer(Box::new(writer)), columns, options, xlsx)
    }

    fn new(
        target: XlsxTarget,
        columns: &[ColumnMeta],
        options: &ExportOptions,
        xlsx: &XlsxOptions,
    ) -> Result<Self, ExportError> {
        if columns.len() > EXCEL_MAX_COLS {
            return Err(ExportError::InvalidConfig(format!(
                "{} columns exceed Excel's limit of {EXCEL_MAX_COLS}",
                columns.len()
            )));
        }

        let requested = xlsx.sheet_name.trim();
        let sheet_base = if !requested.is_empty() {
            validate_sheet_name(requested)
                .map_err(|e| ExportError::InvalidConfig(format!("invalid sheet name: {e}")))?;
            Some(requested.to_string())
        } else {
            options
                .table_name
                .as_deref()
                .map(|t| sanitize_sheet_name(t, ""))
                .filter(|s| !s.is_empty())
        };

        let include_headers = options.include_headers;
        let min_rows = if include_headers { 2 } else { 1 };
        let rows_per_sheet = xlsx.rows_per_sheet.clamp(min_rows, EXCEL_MAX_ROWS);

        let mut workbook = Workbook::new();
        if let Some(dir) = &xlsx.temp_dir {
            workbook.set_tempdir(dir).map_err(xlsx_err)?;
        }
        let title = options
            .table_name
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("Query result");
        workbook.set_properties(
            &DocProperties::new()
                .set_title(title)
                .set_comment("Exported by Invoke DB"),
        );

        let mut scratch = String::with_capacity(64);
        let null_text = if options.null_text.is_empty() {
            None
        } else {
            let mut counters = Counters::default();
            let clean = sanitize_cell_text(&options.null_text, &mut scratch, &mut counters);
            Some(clean.to_string())
        };

        let ctx = CellCtx {
            formats: Formats::new(),
            hints: columns
                .iter()
                .map(|c| classify_text_hint(&c.type_name))
                .collect(),
            typed_dates: xlsx.typed_dates,
            null_text,
        };

        let mut exporter = Self {
            workbook,
            target,
            columns: columns.to_vec(),
            ctx,
            include_headers,
            freeze_header: xlsx.freeze_header,
            autofilter: xlsx.autofilter,
            rows_per_sheet,
            sheet_base,
            sheet_idx: 0,
            next_row: 0,
            widths: Vec::new(),
            sheets: Vec::new(),
            rows_written: 0,
            counters: Counters::default(),
            scratch,
        };
        exporter.start_sheet()?;
        Ok(exporter)
    }

    /// Data rows written so far (for progress reporting).
    pub fn rows_written(&self) -> usize {
        self.rows_written
    }

    /// Number of worksheets started so far.
    pub fn sheet_count(&self) -> usize {
        self.sheet_idx + 1
    }

    /// Append a new constant-memory worksheet and write its header row.
    fn start_sheet(&mut self) -> Result<(), ExportError> {
        let index = self.sheets.len() + 1;
        let name = rollover_sheet_name(self.sheet_base.as_deref(), index);
        let worksheet = self
            .workbook
            .add_worksheet_with_constant_memory()
            .map_err(xlsx_err)?;
        worksheet.set_name(&name).map_err(xlsx_err)?;
        self.sheet_idx = index - 1;
        self.next_row = 0;
        self.widths = vec![0; self.columns.len()];
        self.sheets.push(XlsxSheetLayout {
            name,
            rows: 0,
            has_header: self.include_headers,
            frozen_header: false,
            autofilter: None,
            column_widths: Vec::new(),
        });

        if self.include_headers {
            let worksheet = self
                .workbook
                .worksheet_from_index(self.sheet_idx)
                .map_err(xlsx_err)?;
            for (col, meta) in self.columns.iter().enumerate() {
                let text = sanitize_cell_text(&meta.name, &mut self.scratch, &mut self.counters);
                // Room for the bold font and the autofilter drop-down button.
                self.widths[col] = text.chars().count() + if self.autofilter { 3 } else { 1 };
                if !text.is_empty() {
                    worksheet
                        .write_string_with_format(0, col as u16, text, &self.ctx.formats.header)
                        .map_err(xlsx_err)?;
                }
            }
            self.next_row = 1;
        }
        Ok(())
    }

    /// Apply widths, freeze pane and autofilter to the current worksheet.
    fn finalize_sheet(&mut self) -> Result<(), ExportError> {
        let worksheet = self
            .workbook
            .worksheet_from_index(self.sheet_idx)
            .map_err(xlsx_err)?;
        let layout = &mut self.sheets[self.sheet_idx];
        layout.rows = self.next_row;

        let mut widths = Vec::with_capacity(self.widths.len());
        for (col, &chars) in self.widths.iter().enumerate() {
            let width = ((chars + 2) as f64).clamp(MIN_COL_WIDTH, MAX_COL_WIDTH);
            worksheet
                .set_column_width(col as u16, width)
                .map_err(xlsx_err)?;
            widths.push(width);
        }
        layout.column_widths = widths;

        if self.include_headers {
            if self.freeze_header {
                worksheet.set_freeze_panes(1, 0).map_err(xlsx_err)?;
                layout.frozen_header = true;
            }
            if self.autofilter && !self.columns.is_empty() {
                let last_row = self.next_row.saturating_sub(1);
                let last_col = (self.columns.len() - 1) as u16;
                worksheet
                    .autofilter(0, 0, last_row, last_col)
                    .map_err(xlsx_err)?;
                layout.autofilter = Some((0, 0, last_row, last_col));
            }
        }
        Ok(())
    }

    /// Stream all rows of one [`ResultPage`], rolling over to a new worksheet whenever the
    /// per-sheet row limit is reached. Returns the number of rows written from this page.
    pub fn write_page(&mut self, page: &ResultPage) -> Result<usize, ExportError> {
        if page.row_count == 0 && page.columns.is_empty() {
            return Ok(0);
        }
        if page.columns.len() != self.columns.len() {
            return Err(ExportError::ColumnCountMismatch {
                expected: self.columns.len(),
                actual: page.columns.len(),
            });
        }

        let mut row = 0usize;
        while row < page.row_count {
            if self.next_row >= self.rows_per_sheet {
                self.finalize_sheet()?;
                self.start_sheet()?;
            }
            let capacity = (self.rows_per_sheet - self.next_row) as usize;
            let end = page.row_count.min(row + capacity);

            let worksheet = self
                .workbook
                .worksheet_from_index(self.sheet_idx)
                .map_err(xlsx_err)?;
            let data_rows_before = self.next_row - u32::from(self.include_headers);
            for src_row in row..end {
                let sample = data_rows_before + (src_row - row) as u32 <= WIDTH_SAMPLE_ROWS;
                for (col_idx, column) in page.columns.iter().enumerate() {
                    let chars = write_cell(
                        worksheet,
                        self.next_row,
                        col_idx as u16,
                        column,
                        src_row,
                        self.ctx.hints[col_idx],
                        &self.ctx,
                        &mut self.scratch,
                        &mut self.counters,
                    )?;
                    if sample && chars > self.widths[col_idx] {
                        self.widths[col_idx] = chars;
                    }
                }
                self.next_row += 1;
            }
            self.rows_written += end - row;
            row = end;
        }
        Ok(page.row_count)
    }

    /// Finalize the workbook, write the package and return [`ExportStats`]
    /// (`bytes_written` is the size of the `.xlsx` file).
    pub fn finish(self) -> Result<ExportStats, ExportError> {
        self.finish_with_report().map(|report| report.stats)
    }

    /// Like [`Self::finish`] but also returns sheet layouts and data-fidelity counters.
    pub fn finish_with_report(mut self) -> Result<XlsxExportReport, ExportError> {
        self.finalize_sheet()?;
        let bytes_written = match self.target {
            XlsxTarget::Path(ref path) => save_atomically(&mut self.workbook, path)?,
            XlsxTarget::Writer(ref mut writer) => {
                let mut counting = ByteCounter {
                    inner: writer.as_mut(),
                    count: 0,
                };
                self.workbook
                    .save_to_writer(&mut counting)
                    .map_err(xlsx_err)?;
                counting.flush()?;
                counting.count
            }
        };
        Ok(XlsxExportReport {
            stats: ExportStats {
                rows_written: self.rows_written,
                bytes_written,
            },
            sheets: self.sheets,
            truncated_cells: self.counters.truncated,
            sanitized_cells: self.counters.sanitized,
            numbers_as_text: self.counters.numbers_as_text,
            dates_as_text: self.counters.dates_as_text,
        })
    }
}

/// Hidden sibling path used while saving: `dir/.name.partial`.
pub fn partial_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export.xlsx".to_string());
    path.with_file_name(format!(".{name}.partial"))
}

fn save_atomically(workbook: &mut Workbook, path: &Path) -> Result<usize, ExportError> {
    let partial = partial_path_for(path);
    if let Err(err) = workbook.save(&partial) {
        let _ = fs::remove_file(&partial);
        return Err(xlsx_err(err));
    }
    if let Err(err) = fs::rename(&partial, path) {
        let _ = fs::remove_file(&partial);
        return Err(ExportError::Io(err));
    }
    Ok(fs::metadata(path)?.len() as usize)
}

struct ByteCounter<'a> {
    inner: &'a mut (dyn Write + Send),
    count: usize,
}

impl Write for ByteCounter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn xlsx_err(err: XlsxError) -> ExportError {
    match err {
        XlsxError::IoError(io) => ExportError::Io(io),
        other => ExportError::Io(io::Error::other(format!("xlsx: {other}"))),
    }
}

/// Write one cell; returns its approximate display width in characters.
#[allow(clippy::too_many_arguments)]
fn write_cell(
    ws: &mut Worksheet,
    row: u32,
    col: u16,
    column: &ColumnData,
    src_row: usize,
    hint: TextHint,
    ctx: &CellCtx,
    scratch: &mut String,
    counters: &mut Counters,
) -> Result<usize, ExportError> {
    if column.is_null(src_row) {
        return match &ctx.null_text {
            Some(text) => {
                ws.write_string(row, col, text).map_err(xlsx_err)?;
                Ok(text.chars().count())
            }
            None => Ok(0),
        };
    }
    let f = &ctx.formats;
    match column {
        ColumnData::Bool { values, .. } => {
            ws.write_boolean(row, col, values[src_row] != 0)
                .map_err(xlsx_err)?;
            Ok(5)
        }
        ColumnData::Int16 { values, .. } => {
            let v = i64::from(values[src_row]);
            ws.write_number(row, col, v as f64).map_err(xlsx_err)?;
            Ok(int_width(v))
        }
        ColumnData::Int32 { values, .. } => {
            let v = i64::from(values[src_row]);
            ws.write_number(row, col, v as f64).map_err(xlsx_err)?;
            Ok(int_width(v))
        }
        ColumnData::Int64 { values, .. } => {
            let v = values[src_row];
            if v.unsigned_abs() <= EXCEL_MAX_SAFE_INTEGER as u64 {
                ws.write_number(row, col, v as f64).map_err(xlsx_err)?;
            } else {
                counters.numbers_as_text += 1;
                scratch.clear();
                let _ = write!(scratch, "{v}");
                ws.write_string(row, col, scratch.as_str())
                    .map_err(xlsx_err)?;
            }
            Ok(int_width(v))
        }
        ColumnData::Float32 { values, .. } => {
            let v = values[src_row];
            scratch.clear();
            let _ = write!(scratch, "{v}");
            if v.is_finite() {
                // Shortest decimal form avoids 0.1f32 → 0.10000000149011612.
                let as_f64 = scratch.parse::<f64>().unwrap_or(f64::from(v));
                ws.write_number(row, col, as_f64).map_err(xlsx_err)?;
            } else {
                counters.numbers_as_text += 1;
                ws.write_string(row, col, scratch.as_str())
                    .map_err(xlsx_err)?;
            }
            Ok(scratch.len().min(16))
        }
        ColumnData::Float64 { values, .. } => {
            let v = values[src_row];
            if v.is_finite() {
                ws.write_number(row, col, v).map_err(xlsx_err)?;
                Ok(float_width(v))
            } else {
                counters.numbers_as_text += 1;
                scratch.clear();
                let _ = write!(scratch, "{v}");
                ws.write_string(row, col, scratch.as_str())
                    .map_err(xlsx_err)?;
                Ok(scratch.len())
            }
        }
        ColumnData::Timestamp { micros, is_tz, .. } => {
            let pg_micros = micros[src_row];
            if ctx.typed_dates
                && let Some(serial) = pg_micros
                    .checked_add(PG_EPOCH_UNIX_MICROS)
                    .and_then(serial_from_unix_micros)
            {
                let has_frac = pg_micros.rem_euclid(1_000_000) != 0;
                let (fmt, width) = if has_frac {
                    (&f.datetime_ms, FMT_DATETIME_MS.len())
                } else {
                    (&f.datetime, FMT_DATETIME.len())
                };
                ws.write_number_with_format(row, col, serial, fmt)
                    .map_err(xlsx_err)?;
                return Ok(width);
            }
            if ctx.typed_dates {
                counters.dates_as_text += 1;
            }
            scratch.clear();
            format_pg_timestamp(pg_micros, *is_tz, scratch);
            ws.write_string(row, col, scratch.as_str())
                .map_err(xlsx_err)?;
            Ok(scratch.len())
        }
        ColumnData::Uuid { values, .. } => {
            scratch.clear();
            format_uuid(&values[src_row], scratch);
            ws.write_string(row, col, scratch.as_str())
                .map_err(xlsx_err)?;
            Ok(36)
        }
        ColumnData::Text { bytes, offsets, .. } => {
            let slice = &bytes[offsets[src_row] as usize..offsets[src_row + 1] as usize];
            let text = String::from_utf8_lossy(slice);
            write_text_cell(ws, row, col, &text, hint, ctx, scratch, counters)
        }
        ColumnData::Bytes { bytes, offsets, .. } => {
            let slice = &bytes[offsets[src_row] as usize..offsets[src_row + 1] as usize];
            let max_bytes = (EXCEL_MAX_CELL_CHARS - 2) / 2;
            let shown = &slice[..slice.len().min(max_bytes)];
            if shown.len() < slice.len() {
                counters.truncated += 1;
            }
            scratch.clear();
            scratch.reserve(2 + shown.len() * 2);
            scratch.push_str("\\x");
            for byte in shown {
                let _ = write!(scratch, "{byte:02x}");
            }
            ws.write_string(row, col, scratch.as_str())
                .map_err(xlsx_err)?;
            Ok(scratch.len().min(MAX_COL_WIDTH as usize))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_text_cell(
    ws: &mut Worksheet,
    row: u32,
    col: u16,
    text: &str,
    hint: TextHint,
    ctx: &CellCtx,
    scratch: &mut String,
    counters: &mut Counters,
) -> Result<usize, ExportError> {
    let f = &ctx.formats;
    match hint {
        TextHint::Plain => {}
        TextHint::Decimal | TextHint::Number => {
            if let Some(num) = parse_exact_number(text) {
                let scale = num.scale.filter(|_| hint == TextHint::Decimal);
                match scale {
                    Some(s) if (1..=MAX_FORMATTED_SCALE).contains(&s) => ws
                        .write_number_with_format(row, col, num.value, &f.decimals[s])
                        .map_err(xlsx_err)?,
                    _ => ws.write_number(row, col, num.value).map_err(xlsx_err)?,
                };
                return Ok(text.len());
            }
            if looks_numeric(text) {
                counters.numbers_as_text += 1;
            }
        }
        TextHint::DateTime if ctx.typed_dates => {
            if let Some(dt) = parse_iso_datetime(text)
                && let Some(serial) = dt.excel_serial()
            {
                let (fmt, width) = match (dt.has_time, dt.micros != 0) {
                    (false, _) => (&f.date, FMT_DATE.len()),
                    (true, false) => (&f.datetime, FMT_DATETIME.len()),
                    (true, true) => (&f.datetime_ms, FMT_DATETIME_MS.len()),
                };
                ws.write_number_with_format(row, col, serial, fmt)
                    .map_err(xlsx_err)?;
                return Ok(width);
            }
            counters.dates_as_text += 1;
        }
        TextHint::Time if ctx.typed_dates => {
            if let Some(t) = parse_time_of_day(text) {
                let fmt = if t.hours >= 24 {
                    &f.duration
                } else if t.micros != 0 {
                    &f.time_ms
                } else {
                    &f.time
                };
                ws.write_number_with_format(row, col, t.day_fraction(), fmt)
                    .map_err(xlsx_err)?;
                return Ok(text.len().max(8));
            }
            counters.dates_as_text += 1;
        }
        TextHint::DateTime | TextHint::Time => {}
    }
    let clean = sanitize_cell_text(text, scratch, counters);
    let width = clean.len().min(MAX_COL_WIDTH as usize + 1);
    let width = if clean.is_ascii() {
        width
    } else {
        clean.chars().take(MAX_COL_WIDTH as usize + 1).count()
    };
    ws.write_string(row, col, clean).map_err(xlsx_err)?;
    Ok(width)
}

fn int_width(v: i64) -> usize {
    let digits = v
        .unsigned_abs()
        .checked_ilog10()
        .map_or(1, |d| d as usize + 1);
    digits + usize::from(v < 0)
}

fn float_width(v: f64) -> usize {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        int_width(v as i64)
    } else {
        // Excel's General format shows at most ~11 significant characters.
        12
    }
}

/// `true` for characters that may not appear in an XML 1.0 document.
#[inline]
fn is_xml_invalid(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')
}

/// Strip XML-invalid characters and truncate to [`EXCEL_MAX_CELL_CHARS`] UTF-16 units.
/// Returns `text` itself when it is already clean (no copy).
fn sanitize_cell_text<'a>(
    text: &'a str,
    scratch: &'a mut String,
    counters: &mut Counters,
) -> &'a str {
    // UTF-8 length bounds the UTF-16 length, so short strings never need truncation.
    if text.len() <= EXCEL_MAX_CELL_CHARS {
        let has_control = text
            .bytes()
            .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'));
        // U+FFFE/U+FFFF encode as EF BF BE/BF; only scan chars if an 0xEF lead byte exists.
        let has_nonchar = !has_control
            && text.as_bytes().contains(&0xEF)
            && text.contains(['\u{FFFE}', '\u{FFFF}']);
        if !has_control && !has_nonchar {
            return text;
        }
    }

    scratch.clear();
    let mut units = 0usize;
    let mut stripped = false;
    let mut truncated = false;
    for c in text.chars() {
        if is_xml_invalid(c) {
            stripped = true;
            continue;
        }
        let len = c.len_utf16();
        if units + len > EXCEL_MAX_CELL_CHARS {
            truncated = true;
            break;
        }
        units += len;
        scratch.push(c);
    }
    if stripped {
        counters.sanitized += 1;
    }
    if truncated {
        counters.truncated += 1;
    }
    scratch.as_str()
}

/// Exactly representable decimal parsed from text.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ExactNumber {
    value: f64,
    /// Digits after the decimal point when written without an exponent.
    scale: Option<usize>,
}

/// Strict decimal syntax `[+-]digits[.digits][e[+-]digits]`.
fn looks_numeric(text: &str) -> bool {
    scan_number(text.trim()).is_some()
}

/// `(significant_digits, scale_without_exponent)` if `text` is a plain decimal literal.
fn scan_number(text: &str) -> Option<(usize, Option<usize>)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut digits = String::new();
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        digits.push(bytes[i] as char);
        i += 1;
    }
    let int_len = i - int_start;
    let mut frac_len = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            digits.push(bytes[i] as char);
            i += 1;
        }
        frac_len = i - frac_start;
    }
    if int_len + frac_len == 0 {
        return None;
    }
    let mut has_exp = false;
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        has_exp = true;
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    let significant = digits.trim_start_matches('0').trim_end_matches('0').len();
    Some((significant, (!has_exp).then_some(frac_len)))
}

/// Parse `text` as a number only if Excel can hold it without losing digits
/// (≤ 15 significant digits, finite, within Excel's magnitude range).
fn parse_exact_number(text: &str) -> Option<ExactNumber> {
    let (significant, scale) = scan_number(text)?;
    if significant > MAX_EXACT_SIGNIFICANT_DIGITS {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    if !value.is_finite() || (value != 0.0 && !(1e-307..=9.99e307).contains(&value.abs())) {
        return None;
    }
    Some(ExactNumber { value, scale })
}

/// Parsed ISO-8601-ish date/time (`YYYY-MM-DD[( |T)HH:MM[:SS[.f]]][Z|±HH[:MM]]`),
/// normalized to UTC when an offset is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedDateTime {
    unix_days: i64,
    secs_of_day: u32,
    micros: u32,
    has_time: bool,
}

impl ParsedDateTime {
    fn excel_serial(&self) -> Option<f64> {
        let day_serial = excel_day_serial(self.unix_days)?;
        Some(
            day_serial as f64
                + f64::from(self.secs_of_day) / 86_400.0
                + f64::from(self.micros) / MICROS_PER_DAY as f64,
        )
    }
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let slice = bytes.get(start..start + len)?;
    let mut v = 0u32;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u32::from(b - b'0');
    }
    Some(v)
}

/// Parse up to 9 fractional digits at `start` into microseconds; returns `(micros, end)`.
fn parse_fraction(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut i = start;
    let mut micros = 0u32;
    let mut count = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        if count < 6 {
            micros = micros * 10 + u32::from(bytes[i] - b'0');
        }
        count += 1;
        i += 1;
    }
    if count == 0 || count > 9 {
        return None;
    }
    for _ in count..6 {
        micros *= 10;
    }
    Some((micros, i))
}

fn parse_iso_datetime(text: &str) -> Option<ParsedDateTime> {
    let b = text.trim().as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year = parse_digits(b, 0, 4)? as i64;
    let month = parse_digits(b, 5, 2)?;
    let day = parse_digits(b, 8, 2)?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let mut unix_days = days_from_civil(year, month, day);
    if b.len() == 10 {
        return Some(ParsedDateTime {
            unix_days,
            secs_of_day: 0,
            micros: 0,
            has_time: false,
        });
    }
    if !matches!(b[10], b' ' | b'T' | b't') || b.len() < 16 || b[13] != b':' {
        return None;
    }
    let hour = parse_digits(b, 11, 2)?;
    let minute = parse_digits(b, 14, 2)?;
    let mut i = 16;
    let mut second = 0;
    let mut micros = 0;
    if b.get(i) == Some(&b':') {
        second = parse_digits(b, i + 1, 2)?;
        i += 3;
        if b.get(i) == Some(&b'.') {
            let (m, end) = parse_fraction(b, i + 1)?;
            micros = m;
            i = end;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut secs = i64::from(hour * 3600 + minute * 60 + second);

    // Optional UTC designator or numeric offset (normalized to UTC).
    let rest = &b[i..];
    let offset_secs: i64 = match rest {
        [] => 0,
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), tail @ ..] => {
            let (oh, om) = match tail {
                [h1, h2] => (parse_digits(&[*h1, *h2], 0, 2)?, 0),
                [h1, h2, b':', m1, m2] | [h1, h2, m1, m2] => (
                    parse_digits(&[*h1, *h2], 0, 2)?,
                    parse_digits(&[*m1, *m2], 0, 2)?,
                ),
                _ => return None,
            };
            if oh > 18 || om > 59 {
                return None;
            }
            let off = i64::from(oh * 3600 + om * 60);
            if *sign == b'-' { -off } else { off }
        }
        _ => return None,
    };
    secs -= offset_secs;
    unix_days += secs.div_euclid(86_400);
    secs = secs.rem_euclid(86_400);

    Some(ParsedDateTime {
        unix_days,
        secs_of_day: secs as u32,
        micros,
        has_time: true,
    })
}

/// Parsed `HH:MM[:SS[.f]]` (hours may exceed 23 for MySQL `TIME` durations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedTime {
    hours: u32,
    minutes: u32,
    seconds: u32,
    micros: u32,
}

impl ParsedTime {
    fn day_fraction(&self) -> f64 {
        let secs = f64::from(self.hours * 3600 + self.minutes * 60 + self.seconds);
        secs / 86_400.0 + f64::from(self.micros) / MICROS_PER_DAY as f64
    }
}

fn parse_time_of_day(text: &str) -> Option<ParsedTime> {
    let b = text.trim().as_bytes();
    let colon = b.iter().position(|&c| c == b':')?;
    if colon == 0 || colon > 3 {
        return None;
    }
    let hours = parse_digits(b, 0, colon)?;
    let minutes = parse_digits(b, colon + 1, 2)?;
    let mut i = colon + 3;
    let mut seconds = 0;
    let mut micros = 0;
    if b.get(i) == Some(&b':') {
        seconds = parse_digits(b, i + 1, 2)?;
        i += 3;
        if b.get(i) == Some(&b'.') {
            let (m, end) = parse_fraction(b, i + 1)?;
            micros = m;
            i = end;
        }
    }
    if i != b.len() || minutes > 59 || seconds > 59 {
        return None;
    }
    Some(ParsedTime {
        hours,
        minutes,
        seconds,
        micros,
    })
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's days-from-civil (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Excel 1900-system serial for a Unix day number, honouring Excel's fictitious
/// 1900-02-29 (serial 60). `None` outside 1900-01-01..=9999-12-31.
fn excel_day_serial(unix_days: i64) -> Option<i64> {
    if !(EXCEL_MIN_UNIX_DAYS..=EXCEL_MAX_UNIX_DAYS).contains(&unix_days) {
        return None;
    }
    if unix_days >= EXCEL_LEAP_BUG_UNIX_DAYS {
        Some(unix_days + EXCEL_UNIX_EPOCH_SERIAL)
    } else {
        Some(unix_days + EXCEL_UNIX_EPOCH_SERIAL - 1)
    }
}

fn serial_from_unix_micros(unix_micros: i64) -> Option<f64> {
    let days = unix_micros.div_euclid(MICROS_PER_DAY);
    let rem = unix_micros.rem_euclid(MICROS_PER_DAY);
    let day_serial = excel_day_serial(days)?;
    Some(day_serial as f64 + rem as f64 / MICROS_PER_DAY as f64)
}

#[cfg(test)]
mod tests;
