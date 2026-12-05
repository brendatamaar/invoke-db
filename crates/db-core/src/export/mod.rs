//! Streaming data export (CSV with optional UTF-8 BOM, JSON, SQL `INSERT`, and Markdown table)
//! from query results or schema browser tables.

mod formatters;
pub mod xlsx;

use std::io::Write;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::driver::DbEngine;
use crate::storage::{ColumnMeta, ResultPage, ResultTable};

use self::formatters::{
    CountingWriter, build_sql_insert_prefix, write_csv_preamble, write_csv_row,
    write_json_epilogue, write_json_row, write_markdown_preamble, write_markdown_row,
    write_sql_insert_row,
};

/// Standard UTF-8 Byte Order Mark (`\u{FEFF}`) prepended to CSV files when
/// Excel UTF-8 compatibility is enabled.
pub const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// Supported MVP streaming export formats (PRD).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExportFormat {
    Csv,
    Json,
    SqlInsert,
    Markdown,
    /// Excel workbook, written by [`xlsx::XlsxExporter`] (Phase 8).
    Xlsx,
}

impl ExportFormat {
    /// Human-readable label shown in the Export modal.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::SqlInsert => "SQL INSERT",
            Self::Markdown => "Markdown",
            Self::Xlsx => "Excel (XLSX)",
        }
    }

    /// Canonical lowercase file extension without a leading dot.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::SqlInsert => "sql",
            Self::Markdown => "md",
            Self::Xlsx => "xlsx",
        }
    }

    /// All supported export formats in UI display order.
    pub const fn all() -> [Self; 5] {
        [
            Self::Csv,
            Self::Xlsx,
            Self::Json,
            Self::SqlInsert,
            Self::Markdown,
        ]
    }

    /// Text formats are produced by [`StreamingExporter`]; XLSX by [`xlsx::XlsxExporter`].
    pub const fn is_text(self) -> bool {
        !matches!(self, Self::Xlsx)
    }
}

/// Origin of rows being exported: either an active query result grid or a table
/// selected in the Schema Browser.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExportSource {
    QueryResult,
    Table { schema: String, table: String },
}

/// Configuration controlling how [`StreamingExporter`] formats pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub include_bom: bool,
    pub csv_delimiter: u8,
    pub include_headers: bool,
    pub schema_name: Option<String>,
    pub table_name: Option<String>,
    pub engine: DbEngine,
    pub null_text: String,
    pub pretty_json: bool,
    /// Workbook options, used only by [`ExportFormat::Xlsx`].
    #[serde(default)]
    pub xlsx: xlsx::XlsxOptions,
}

impl ExportOptions {
    /// Construct sensible defaults for a given [`ExportFormat`] and [`DbEngine`].
    pub fn for_format(format: ExportFormat, engine: DbEngine) -> Self {
        let null_text = match format {
            ExportFormat::Markdown => "NULL".to_string(),
            ExportFormat::Csv
            | ExportFormat::Json
            | ExportFormat::SqlInsert
            | ExportFormat::Xlsx => String::new(),
        };
        Self {
            format,
            include_bom: false,
            csv_delimiter: b',',
            include_headers: true,
            schema_name: None,
            table_name: None,
            engine,
            null_text,
            pretty_json: true,
            xlsx: xlsx::XlsxOptions::default(),
        }
    }
}

/// Summary statistics returned when [`StreamingExporter::finish`] completes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStats {
    pub rows_written: usize,
    pub bytes_written: usize,
}

/// Errors produced during streaming export configuration or execution.
#[derive(Debug, Error)]
pub enum ExportError {
    #[error("export I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid export configuration: {0}")]
    InvalidConfig(String),
    #[error("column count mismatch: expected {expected}, got {actual}")]
    ColumnCountMismatch { expected: usize, actual: usize },
}

/// Quote a single SQL identifier according to the target database engine's dialect
/// (`"..."` escaping `"` -> `""` for Postgres/SQLite; `` `...` `` escaping `` ` `` -> `` `` `` for MySQL).
pub fn quote_identifier_for_engine(engine: DbEngine, ident: &str) -> Result<String, ExportError> {
    if ident.is_empty() {
        return Err(ExportError::InvalidConfig(
            "SQL identifier must not be empty".to_string(),
        ));
    }
    if ident.contains('\0') {
        return Err(ExportError::InvalidConfig(
            "SQL identifier must not contain NUL bytes".to_string(),
        ));
    }
    let delim = match engine {
        DbEngine::Postgres | DbEngine::Sqlite => '"',
        DbEngine::MySql => '`',
    };
    let mut out = String::with_capacity(ident.len() + 2);
    out.push(delim);
    for ch in ident.chars() {
        if ch == delim {
            out.push(delim);
        }
        out.push(ch);
    }
    out.push(delim);
    Ok(out)
}

/// Build a dialect-quoted `SELECT * FROM [<schema>.]<table>` statement for streaming
/// full-table exports triggered from the Schema Browser.
pub fn build_table_export_select_sql(
    engine: DbEngine,
    schema: Option<&str>,
    table: &str,
) -> Result<String, ExportError> {
    let quoted_table = quote_identifier_for_engine(engine, table)?;
    match schema {
        Some(s) if !s.is_empty() => {
            let quoted_schema = quote_identifier_for_engine(engine, s)?;
            Ok(format!("SELECT * FROM {quoted_schema}.{quoted_table}"))
        }
        _ => Ok(format!("SELECT * FROM {quoted_table}")),
    }
}

/// Exporter writing any [`ExportFormat`] to a file: text formats stream through
/// [`StreamingExporter`], XLSX through [`xlsx::XlsxExporter`].
///
/// Dropping it before [`Self::finish`] (cancel / error) leaves an XLSX
/// destination untouched; a text file may be left partially written.
pub enum FileExporter {
    Text(Box<StreamingExporter<std::io::BufWriter<std::fs::File>>>),
    Xlsx(Box<xlsx::XlsxExporter>),
}

impl FileExporter {
    /// Create the exporter for `options.format`; parent directories are created.
    pub fn create(
        path: &std::path::Path,
        columns: Vec<ColumnMeta>,
        options: ExportOptions,
    ) -> Result<Self, ExportError> {
        if !options.format.is_text() {
            let xlsx = options.xlsx.clone();
            return Ok(Self::Xlsx(Box::new(xlsx::XlsxExporter::create(
                path, &columns, &options, &xlsx,
            )?)));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::File::create(path)?;
        Ok(Self::Text(Box::new(StreamingExporter::new(
            std::io::BufWriter::new(file),
            columns,
            options,
        )?)))
    }

    pub fn write_page(&mut self, page: &ResultPage) -> Result<usize, ExportError> {
        match self {
            Self::Text(e) => e.write_page(page),
            Self::Xlsx(e) => e.write_page(page),
        }
    }

    pub fn finish(self) -> Result<ExportStats, ExportError> {
        match self {
            Self::Text(e) => e.finish(),
            Self::Xlsx(e) => e.finish(),
        }
    }
}

/// Incremental, constant-memory multi-format exporter that streams [`ResultPage`] chunks
/// directly into any [`std::io::Write`] sink without buffering the full dataset.
pub struct StreamingExporter<W: Write> {
    writer: CountingWriter<W>,
    columns: Vec<ColumnMeta>,
    options: ExportOptions,
    sql_insert_prefix: Option<String>,
    rows_written: usize,
    scratch: String,
}

impl<W: Write> StreamingExporter<W> {
    /// Initialize a streaming exporter, validate configuration, and emit any format preamble
    /// (such as UTF-8 BOM, CSV headers, or Markdown table headers).
    pub fn new(
        writer: W,
        columns: Vec<ColumnMeta>,
        options: ExportOptions,
    ) -> Result<Self, ExportError> {
        if !options.format.is_text() {
            return Err(ExportError::InvalidConfig(format!(
                "{} is not a streaming text format; use FileExporter",
                options.format.label()
            )));
        }
        if options.format == ExportFormat::Csv
            && matches!(options.csv_delimiter, b'"' | b'\r' | b'\n')
        {
            return Err(ExportError::InvalidConfig(
                "CSV delimiter cannot be a quote or newline character".to_string(),
            ));
        }

        let sql_insert_prefix = if options.format == ExportFormat::SqlInsert {
            Some(build_sql_insert_prefix(&columns, &options)?)
        } else {
            None
        };

        let mut counting = CountingWriter::new(writer);
        match options.format {
            ExportFormat::Csv => write_csv_preamble(&mut counting, &columns, &options)?,
            ExportFormat::Markdown => write_markdown_preamble(&mut counting, &columns)?,
            ExportFormat::Json | ExportFormat::SqlInsert | ExportFormat::Xlsx => {}
        }

        Ok(Self {
            writer: counting,
            columns,
            options,
            sql_insert_prefix,
            rows_written: 0,
            scratch: String::with_capacity(64),
        })
    }

    /// Stream all rows from a single [`ResultPage`] into the underlying writer.
    ///
    /// Returns the number of rows written from this page.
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
        if page.row_count == 0 {
            return Ok(0);
        }

        for row in 0..page.row_count {
            match self.options.format {
                ExportFormat::Csv => {
                    write_csv_row(
                        &mut self.writer,
                        &page.columns,
                        row,
                        &self.options,
                        &mut self.scratch,
                    )?;
                }
                ExportFormat::Json => {
                    let is_first = self.rows_written == 0;
                    write_json_row(
                        &mut self.writer,
                        &self.columns,
                        &page.columns,
                        row,
                        is_first,
                        self.options.pretty_json,
                        &mut self.scratch,
                    )?;
                }
                ExportFormat::SqlInsert => {
                    let prefix = self.sql_insert_prefix.as_deref().unwrap_or_default();
                    write_sql_insert_row(
                        &mut self.writer,
                        prefix,
                        &page.columns,
                        row,
                        self.options.engine,
                        &mut self.scratch,
                    )?;
                }
                ExportFormat::Xlsx => unreachable!("rejected in StreamingExporter::new"),
                ExportFormat::Markdown => {
                    write_markdown_row(
                        &mut self.writer,
                        &page.columns,
                        row,
                        &self.options,
                        &mut self.scratch,
                    )?;
                }
            }
            self.rows_written += 1;
        }

        Ok(page.row_count)
    }

    /// Finalize the stream (emitting any format epilogue such as closing JSON brackets),
    /// flush the writer, and return total [`ExportStats`].
    pub fn finish(mut self) -> Result<ExportStats, ExportError> {
        if self.options.format == ExportFormat::Json {
            write_json_epilogue(
                &mut self.writer,
                self.rows_written,
                self.options.pretty_json,
            )?;
        }
        self.writer.flush_inner()?;
        Ok(ExportStats {
            rows_written: self.rows_written,
            bytes_written: self.writer.bytes_written(),
        })
    }
}

/// Convenience helper that streams every page of a [`ResultTable`] into `writer`.
pub fn export_result_table<W: Write>(
    writer: W,
    table: &ResultTable,
    options: ExportOptions,
) -> Result<ExportStats, ExportError> {
    let mut exporter = StreamingExporter::new(writer, table.columns().to_vec(), options)?;
    for page in table.pages() {
        exporter.write_page(page)?;
    }
    exporter.finish()
}

/// Convenience helper that streams `pages` into a UTF-8 `String`.
pub fn export_pages_to_string(
    columns: &[ColumnMeta],
    pages: &[ResultPage],
    options: ExportOptions,
) -> Result<String, ExportError> {
    let mut buf = Vec::new();
    let mut exporter = StreamingExporter::new(&mut buf, columns.to_vec(), options)?;
    for page in pages {
        exporter.write_page(page)?;
    }
    exporter.finish()?;
    String::from_utf8(buf)
        .map_err(|err| ExportError::InvalidConfig(format!("exported output was not UTF-8: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ColumnData;

    fn col_meta(name: &str, type_name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.to_string(),
            type_name: type_name.to_string(),
            type_oid: 0,
        }
    }

    fn rich_columns() -> Vec<ColumnMeta> {
        vec![
            col_meta("id", "int8"),
            col_meta("name", "text"),
            col_meta("active", "bool"),
            col_meta("score", "float8"),
            col_meta("payload", "bytea"),
        ]
    }

    fn sample_page_1() -> ResultPage {
        let mut id = ColumnData::new_int64(2);
        id.push_i64(Some(1));
        id.push_i64(Some(2));

        let mut name = ColumnData::new_text(2);
        name.push_text(Some("Alice, \"The Boss\"\nLine2"));
        name.push_text(None);

        let mut active = ColumnData::new_bool(2);
        active.push_bool(Some(true));
        active.push_bool(Some(false));

        let mut score = ColumnData::new_float64(2);
        score.push_f64(Some(98.5));
        score.push_f64(None);

        let mut payload = ColumnData::new_bytes(2);
        payload.push_bytes(Some(&[0xDE, 0xAD, 0xBE, 0xEF]));
        payload.push_bytes(None);

        ResultPage {
            row_count: 2,
            columns: vec![id, name, active, score, payload],
        }
    }

    fn sample_page_2() -> ResultPage {
        let mut id = ColumnData::new_int64(1);
        id.push_i64(Some(3));

        let mut name = ColumnData::new_text(1);
        name.push_text(Some("O'Reilly | Café"));

        let mut active = ColumnData::new_bool(1);
        active.push_bool(None);

        let mut score = ColumnData::new_float64(1);
        score.push_f64(Some(-4.25));

        let mut payload = ColumnData::new_bytes(1);
        payload.push_bytes(Some(&[0x00, 0xFF]));

        ResultPage {
            row_count: 1,
            columns: vec![id, name, active, score, payload],
        }
    }

    #[test]
    fn export_format_metadata_is_complete() {
        let all = ExportFormat::all();
        assert_eq!(ExportFormat::Xlsx.extension(), "xlsx");
        assert!(!ExportFormat::Xlsx.is_text());
        assert_eq!(all.len(), 5);
        assert_eq!(ExportFormat::Csv.label(), "CSV");
        assert_eq!(ExportFormat::Csv.extension(), "csv");
        assert_eq!(ExportFormat::Json.label(), "JSON");
        assert_eq!(ExportFormat::Json.extension(), "json");
        assert_eq!(ExportFormat::SqlInsert.label(), "SQL INSERT");
        assert_eq!(ExportFormat::SqlInsert.extension(), "sql");
        assert_eq!(ExportFormat::Markdown.label(), "Markdown");
        assert_eq!(ExportFormat::Markdown.extension(), "md");
    }

    #[test]
    fn csv_without_and_with_utf8_bom_and_rfc4180_escaping() {
        let cols = rich_columns();
        let pages = vec![sample_page_1(), sample_page_2()];

        // Without BOM
        let opts_no_bom = ExportOptions::for_format(ExportFormat::Csv, DbEngine::Postgres);
        let mut raw_no_bom = Vec::new();
        let mut exp = StreamingExporter::new(&mut raw_no_bom, cols.clone(), opts_no_bom).unwrap();
        for p in &pages {
            exp.write_page(p).unwrap();
        }
        let stats = exp.finish().unwrap();
        assert_eq!(stats.rows_written, 3);
        assert_eq!(stats.bytes_written, raw_no_bom.len());
        assert!(!raw_no_bom.starts_with(UTF8_BOM));

        let csv_no_bom = String::from_utf8(raw_no_bom).unwrap();
        assert!(csv_no_bom.starts_with("id,name,active,score,payload\r\n"));
        assert!(csv_no_bom.contains("1,\"Alice, \"\"The Boss\"\"\nLine2\",true,98.5,\\xdeadbeef\r\n"));
        assert!(csv_no_bom.contains("2,,false,,\r\n"));
        assert!(csv_no_bom.contains("3,O'Reilly | Café,,-4.25,\\x00ff\r\n"));

        // With UTF-8 BOM for Excel
        let mut opts_bom = ExportOptions::for_format(ExportFormat::Csv, DbEngine::Postgres);
        opts_bom.include_bom = true;
        let mut raw_bom = Vec::new();
        let mut exp_bom = StreamingExporter::new(&mut raw_bom, cols, opts_bom).unwrap();
        for p in &pages {
            exp_bom.write_page(p).unwrap();
        }
        let stats_bom = exp_bom.finish().unwrap();
        assert_eq!(stats_bom.rows_written, 3);
        assert_eq!(&raw_bom[..3], &[0xEF, 0xBB, 0xBF]);
        assert_eq!(stats_bom.bytes_written, raw_bom.len());
        let csv_bom = String::from_utf8(raw_bom).unwrap();
        assert!(csv_bom.starts_with('\u{FEFF}'));
        assert_eq!(csv_bom.trim_start_matches('\u{FEFF}'), csv_no_bom);
    }

    #[test]
    fn csv_supports_custom_delimiter_null_text_and_no_headers() {
        let cols = vec![col_meta("a", "text"), col_meta("b", "text")];
        let mut c0 = ColumnData::new_text(1);
        c0.push_text(Some("semi;colon"));
        let mut c1 = ColumnData::new_text(1);
        c1.push_text(None);
        let page = ResultPage {
            row_count: 1,
            columns: vec![c0, c1],
        };

        let mut opts = ExportOptions::for_format(ExportFormat::Csv, DbEngine::Sqlite);
        opts.csv_delimiter = b';';
        opts.include_headers = false;
        opts.null_text = "NULL".to_string();

        let rendered = export_pages_to_string(&cols, &[page], opts).unwrap();
        assert_eq!(rendered, "\"semi;colon\";NULL\r\n");

        // Invalid delimiter rejected
        let mut bad_opts = ExportOptions::for_format(ExportFormat::Csv, DbEngine::Sqlite);
        bad_opts.csv_delimiter = b'"';
        let err = StreamingExporter::new(Vec::new(), cols, bad_opts)
            .err()
            .expect("quote delimiter must fail");
        assert!(matches!(err, ExportError::InvalidConfig(_)));
    }

    #[test]
    fn json_streaming_across_multiple_pages_preserves_native_types() {
        let cols = rich_columns();
        let pages = vec![sample_page_1(), sample_page_2()];
        let opts = ExportOptions::for_format(ExportFormat::Json, DbEngine::Postgres);
        let json = export_pages_to_string(&cols, &pages, opts).unwrap();

        let expected = concat!(
            "[\n",
            "  {\"id\": 1, \"name\": \"Alice, \\\"The Boss\\\"\\nLine2\", \"active\": true, \"score\": 98.5, \"payload\": \"deadbeef\"},\n",
            "  {\"id\": 2, \"name\": null, \"active\": false, \"score\": null, \"payload\": null},\n",
            "  {\"id\": 3, \"name\": \"O'Reilly | Café\", \"active\": null, \"score\": -4.25, \"payload\": \"00ff\"}\n",
            "]"
        );
        assert_eq!(json, expected);

        // Compact JSON mode
        let mut compact_opts = ExportOptions::for_format(ExportFormat::Json, DbEngine::Postgres);
        compact_opts.pretty_json = false;
        let compact = export_pages_to_string(&cols, &pages, compact_opts).unwrap();
        assert!(compact.starts_with("[{\"id\":1,"));
        assert!(compact.ends_with("}]"));
        assert!(!compact.contains('\n'));
    }

    #[test]
    fn json_handles_non_finite_floats_and_control_characters() {
        let cols = vec![
            col_meta("f32_col", "float4"),
            col_meta("f64_col", "float8"),
            col_meta("txt", "text"),
        ];
        let mut c0 = ColumnData::new_float32(2);
        c0.push_f32(Some(f32::NAN));
        c0.push_f32(Some(f32::INFINITY));

        let mut c1 = ColumnData::new_float64(2);
        c1.push_f64(Some(f64::NEG_INFINITY));
        c1.push_f64(Some(2.5));

        let mut c2 = ColumnData::new_text(2);
        c2.push_text(Some("tab\tcr\rctrl\x01\\"));
        c2.push_text(Some("ok"));

        let page = ResultPage {
            row_count: 2,
            columns: vec![c0, c1, c2],
        };
        let opts = ExportOptions::for_format(ExportFormat::Json, DbEngine::Postgres);
        let json = export_pages_to_string(&cols, &[page], opts).unwrap();
        assert!(json.contains("\"f32_col\": null, \"f64_col\": null, \"txt\": \"tab\\tcr\\rctrl\\u0001\\\\\""));
        assert!(json.contains("\"f32_col\": null, \"f64_col\": 2.5, \"txt\": \"ok\""));
    }

    #[test]
    fn sql_insert_across_postgres_mysql_and_sqlite_with_blobs_quotes_and_nan() {
        let cols = vec![
            col_meta("id", "int4"),
            col_meta("note\"`col", "text"),
            col_meta("flag", "bool"),
            col_meta("metric", "float8"),
            col_meta("raw", "bytea"),
        ];

        let mut id = ColumnData::new_int32(2);
        id.push_i32(Some(10));
        id.push_i32(None);

        let mut note = ColumnData::new_text(2);
        note.push_text(Some("it's a 'test'"));
        note.push_text(None);

        let mut flag = ColumnData::new_bool(2);
        flag.push_bool(Some(true));
        flag.push_bool(Some(false));

        let mut metric = ColumnData::new_float64(2);
        metric.push_f64(Some(f64::NAN));
        metric.push_f64(Some(f64::INFINITY));

        let mut raw = ColumnData::new_bytes(2);
        raw.push_bytes(Some(&[0xCA, 0xFE]));
        raw.push_bytes(None);

        let page = ResultPage {
            row_count: 2,
            columns: vec![id, note, flag, metric, raw],
        };

        // Postgres
        let mut pg_opts = ExportOptions::for_format(ExportFormat::SqlInsert, DbEngine::Postgres);
        pg_opts.schema_name = Some("public".to_string());
        pg_opts.table_name = Some("user\"data".to_string());
        let pg_sql =
            export_pages_to_string(&cols, std::slice::from_ref(&page), pg_opts).unwrap();
        assert_eq!(
            pg_sql,
            concat!(
                "INSERT INTO \"public\".\"user\"\"data\" (\"id\", \"note\"\"`col\", \"flag\", \"metric\", \"raw\") VALUES (10, 'it''s a ''test''', TRUE, NULL, E'\\\\xcafe');\n",
                "INSERT INTO \"public\".\"user\"\"data\" (\"id\", \"note\"\"`col\", \"flag\", \"metric\", \"raw\") VALUES (NULL, NULL, FALSE, NULL, NULL);\n"
            )
        );

        // MySQL
        let mut my_opts = ExportOptions::for_format(ExportFormat::SqlInsert, DbEngine::MySql);
        my_opts.schema_name = Some("app_db".to_string());
        my_opts.table_name = Some("user`data".to_string());
        let my_sql =
            export_pages_to_string(&cols, std::slice::from_ref(&page), my_opts).unwrap();
        assert_eq!(
            my_sql,
            concat!(
                "INSERT INTO `app_db`.`user``data` (`id`, `note\"``col`, `flag`, `metric`, `raw`) VALUES (10, 'it''s a ''test''', TRUE, NULL, X'cafe');\n",
                "INSERT INTO `app_db`.`user``data` (`id`, `note\"``col`, `flag`, `metric`, `raw`) VALUES (NULL, NULL, FALSE, NULL, NULL);\n"
            )
        );

        // SQLite
        let mut sq_opts = ExportOptions::for_format(ExportFormat::SqlInsert, DbEngine::Sqlite);
        sq_opts.table_name = Some("events".to_string());
        let sq_sql = export_pages_to_string(&cols, &[page], sq_opts).unwrap();
        assert_eq!(
            sq_sql,
            concat!(
                "INSERT INTO \"events\" (\"id\", \"note\"\"`col\", \"flag\", \"metric\", \"raw\") VALUES (10, 'it''s a ''test''', TRUE, NULL, X'cafe');\n",
                "INSERT INTO \"events\" (\"id\", \"note\"\"`col\", \"flag\", \"metric\", \"raw\") VALUES (NULL, NULL, FALSE, NULL, NULL);\n"
            )
        );
    }

    #[test]
    fn markdown_table_escaping_pipes_newlines_and_nulls() {
        let cols = vec![col_meta("k|ey", "text"), col_meta("val", "text")];
        let mut c0 = ColumnData::new_text(2);
        c0.push_text(Some("a|b"));
        c0.push_text(None);

        let mut c1 = ColumnData::new_text(2);
        c1.push_text(Some("line1\nline2\r\nline3"));
        c1.push_text(Some("plain"));

        let page = ResultPage {
            row_count: 2,
            columns: vec![c0, c1],
        };
        let opts = ExportOptions::for_format(ExportFormat::Markdown, DbEngine::Postgres);
        let md = export_pages_to_string(&cols, &[page], opts).unwrap();

        assert_eq!(
            md,
            concat!(
                "| k\\|ey | val |\n",
                "| --- | --- |\n",
                "| a\\|b | line1<br>line2<br>line3 |\n",
                "| NULL | plain |\n",
            )
        );
    }

    #[test]
    fn empty_result_set_produces_valid_output_in_all_four_formats() {
        let cols = vec![col_meta("id", "int4"), col_meta("name", "text")];
        let empty_table = {
            let mut t = ResultTable::new();
            t.set_schema(cols.clone());
            t
        };

        // CSV
        let mut csv_buf = Vec::new();
        let csv_stats = export_result_table(
            &mut csv_buf,
            &empty_table,
            ExportOptions::for_format(ExportFormat::Csv, DbEngine::Postgres),
        )
        .unwrap();
        assert_eq!(csv_stats.rows_written, 0);
        assert_eq!(String::from_utf8(csv_buf).unwrap(), "id,name\r\n");

        // JSON
        let mut json_buf = Vec::new();
        let json_stats = export_result_table(
            &mut json_buf,
            &empty_table,
            ExportOptions::for_format(ExportFormat::Json, DbEngine::Postgres),
        )
        .unwrap();
        assert_eq!(json_stats.rows_written, 0);
        assert_eq!(String::from_utf8(json_buf).unwrap(), "[]");

        // SQL INSERT
        let mut sql_buf = Vec::new();
        let mut sql_opts = ExportOptions::for_format(ExportFormat::SqlInsert, DbEngine::Postgres);
        sql_opts.table_name = Some("users".to_string());
        let sql_stats = export_result_table(&mut sql_buf, &empty_table, sql_opts).unwrap();
        assert_eq!(sql_stats.rows_written, 0);
        assert_eq!(sql_stats.bytes_written, 0);
        assert!(sql_buf.is_empty());

        // Markdown
        let mut md_buf = Vec::new();
        let md_stats = export_result_table(
            &mut md_buf,
            &empty_table,
            ExportOptions::for_format(ExportFormat::Markdown, DbEngine::Postgres),
        )
        .unwrap();
        assert_eq!(md_stats.rows_written, 0);
        assert_eq!(
            String::from_utf8(md_buf).unwrap(),
            "| id | name |\n| --- | --- |\n"
        );
    }

    #[test]
    fn build_table_export_select_sql_handles_all_three_engines() {
        assert_eq!(
            build_table_export_select_sql(DbEngine::Postgres, Some("public"), "orders").unwrap(),
            "SELECT * FROM \"public\".\"orders\""
        );
        assert_eq!(
            build_table_export_select_sql(DbEngine::Postgres, Some("my\"schema"), "ord\"ers")
                .unwrap(),
            "SELECT * FROM \"my\"\"schema\".\"ord\"\"ers\""
        );
        assert_eq!(
            build_table_export_select_sql(DbEngine::MySql, Some("shop"), "order`items").unwrap(),
            "SELECT * FROM `shop`.`order``items`"
        );
        assert_eq!(
            build_table_export_select_sql(DbEngine::Sqlite, None, "events").unwrap(),
            "SELECT * FROM \"events\""
        );
        assert_eq!(
            build_table_export_select_sql(DbEngine::Sqlite, Some(""), "events").unwrap(),
            "SELECT * FROM \"events\""
        );
        assert_eq!(
            build_table_export_select_sql(DbEngine::Sqlite, Some("main"), "events").unwrap(),
            "SELECT * FROM \"main\".\"events\""
        );

        assert!(matches!(
            build_table_export_select_sql(DbEngine::Postgres, Some("public"), ""),
            Err(ExportError::InvalidConfig(_))
        ));
        assert!(matches!(
            build_table_export_select_sql(DbEngine::MySql, Some("bad\0db"), "users"),
            Err(ExportError::InvalidConfig(_))
        ));
    }

    #[test]
    fn column_count_mismatch_returns_error() {
        let cols = vec![col_meta("id", "int4"), col_meta("name", "text")];
        let mut only_one = ColumnData::new_int32(1);
        only_one.push_i32(Some(1));
        let bad_page = ResultPage {
            row_count: 1,
            columns: vec![only_one],
        };
        let mut exporter = StreamingExporter::new(
            Vec::new(),
            cols,
            ExportOptions::for_format(ExportFormat::Csv, DbEngine::Postgres),
        )
        .unwrap();
        let err = exporter.write_page(&bad_page).unwrap_err();
        assert!(matches!(
            err,
            ExportError::ColumnCountMismatch {
                expected: 2,
                actual: 1
            }
        ));
    }

    #[test]
    fn timestamp_uuid_and_int_variants_export_cleanly_across_formats() {
        let cols = vec![
            col_meta("i16", "int2"),
            col_meta("ts", "timestamptz"),
            col_meta("uid", "uuid"),
        ];
        let mut c0 = ColumnData::new_int16(1);
        c0.push_i16(Some(-7));

        let mut c1 = ColumnData::new_timestamp(1, true);
        c1.push_timestamp(Some(0)); // 2000-01-01 00:00:00Z

        let mut c2 = ColumnData::new_uuid(1);
        c2.push_uuid(Some([
            0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44,
            0x00, 0x00,
        ]));

        let mut table = ResultTable::new();
        table.set_schema(cols);
        table.push_page(ResultPage {
            row_count: 1,
            columns: vec![c0, c1, c2],
        });

        let mut json_buf = Vec::new();
        export_result_table(
            &mut json_buf,
            &table,
            ExportOptions::for_format(ExportFormat::Json, DbEngine::Postgres),
        )
        .unwrap();
        let json = String::from_utf8(json_buf).unwrap();
        assert!(json.contains("\"i16\": -7"));
        assert!(json.contains("\"ts\": \"2000-01-01 00:00:00Z\""));
        assert!(json.contains("\"uid\": \"550e8400-e29b-41d4-a716-446655440000\""));

        let mut sql_buf = Vec::new();
        let mut sql_opts = ExportOptions::for_format(ExportFormat::SqlInsert, DbEngine::Postgres);
        sql_opts.table_name = Some("audit".to_string());
        export_result_table(&mut sql_buf, &table, sql_opts).unwrap();
        let sql = String::from_utf8(sql_buf).unwrap();
        assert_eq!(
            sql,
            "INSERT INTO \"audit\" (\"i16\", \"ts\", \"uid\") VALUES (-7, '2000-01-01 00:00:00Z', '550e8400-e29b-41d4-a716-446655440000');\n"
        );
    }
}
