//! Streaming row sources (CSV / JSON array / NDJSON), format detection and
//! preview.
//!
//! Every source is a pull iterator over [`SourceRow`]s backed by a buffered
//! reader: memory use is bounded by the largest single row, never the file.

use std::fs::File;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ImportError;
use super::csv_source::{CsvOptions, CsvSource, detect_delimiter};
use super::json_source::{JsonLayout, JsonSource};

/// Format selection in the dialog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FormatChoice {
    /// Decide from the extension, then from the first non-blank byte.
    #[default]
    Auto,
    Csv,
    Json,
}

/// The concrete layout of a file after detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolvedFormat {
    Csv {
        delimiter: u8,
    },
    /// A top-level JSON array of objects.
    JsonArray,
    /// One JSON object per line (JSON Lines / NDJSON).
    JsonLines,
}

impl ResolvedFormat {
    pub fn label(self) -> String {
        match self {
            Self::Csv { delimiter } => format!("CSV ({})", delimiter_label(delimiter)),
            Self::JsonArray => "JSON array".into(),
            Self::JsonLines => "JSON Lines".into(),
        }
    }
}

/// Human label for a delimiter byte.
pub fn delimiter_label(d: u8) -> String {
    match d {
        b',' => "comma".into(),
        b';' => "semicolon".into(),
        b'\t' => "tab".into(),
        b'|' => "pipe".into(),
        b' ' => "space".into(),
        other => format!("{:?}", other as char),
    }
}

/// Text encoding of CSV files (JSON is always UTF-8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TextEncoding {
    /// UTF-8, with or without BOM.
    #[default]
    Utf8,
    /// Windows-1252 (Excel "CSV" on Western Windows locales; a Latin-1 superset).
    Windows1252,
}

/// Reader configuration chosen in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceOptions {
    pub format: FormatChoice,
    pub csv: CsvOptions,
    /// JSON rows scanned to infer the key list when none is given.
    pub json_infer_rows: usize,
}

impl Default for SourceOptions {
    fn default() -> Self {
        Self {
            format: FormatChoice::Auto,
            csv: CsvOptions::default(),
            json_infer_rows: 1000,
        }
    }
}

/// One data row: 1-based row number (header excluded) and one cell per source
/// column (`None` = JSON null / absent key / missing trailing CSV field).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRow {
    pub row: u64,
    pub cells: Vec<Option<String>>,
}

/// A reader problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
    /// 1-based data row, when known.
    pub row: Option<u64>,
    /// `false`: only this row is bad (the policy may skip it);
    /// `true`: the stream cannot continue.
    pub fatal: bool,
    pub message: String,
}

impl ReadError {
    pub fn fatal(row: Option<u64>, message: impl Into<String>) -> Self {
        Self {
            row,
            fatal: true,
            message: message.into(),
        }
    }

    pub fn row(row: u64, message: impl Into<String>) -> Self {
        Self {
            row: Some(row),
            fatal: false,
            message: message.into(),
        }
    }
}

/// A streaming source of rows.
pub trait RowSource: Send {
    /// Source column names in file order.
    fn columns(&self) -> &[String];
    /// Next row, `None` at end of input.
    fn next_row(&mut self) -> Option<Result<SourceRow, ReadError>>;
    /// Bytes consumed from the file so far (approximate, buffer granularity).
    fn bytes_read(&self) -> u64;
    /// Total file size when known.
    fn total_bytes(&self) -> Option<u64>;
    fn format(&self) -> ResolvedFormat;
}

/// `Read` wrapper counting consumed bytes into a shared counter.
pub(crate) struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    pub(crate) fn new(inner: R) -> (Self, Arc<AtomicU64>) {
        let count = Arc::new(AtomicU64::new(0));
        (
            Self {
                inner,
                count: Arc::clone(&count),
            },
            count,
        )
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

pub(crate) const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// Skip a leading UTF-8 BOM; returns whether one was present.
pub(crate) fn skip_bom<R: BufRead>(r: &mut R) -> io::Result<bool> {
    let buf = r.fill_buf()?;
    if buf.starts_with(UTF8_BOM) {
        r.consume(3);
        return Ok(true);
    }
    // A short first read may split the BOM; fall back to byte-wise peeking.
    if !buf.is_empty() && buf.len() < 3 && UTF8_BOM.starts_with(buf) {
        let mut got = [0u8; 3];
        r.read_exact(&mut got)?;
        if got != UTF8_BOM {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected bytes at start of file",
            ));
        }
        return Ok(true);
    }
    Ok(false)
}

/// Read up to `limit` bytes from the start of `path` (BOM included).
fn sample(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(limit.min(1 << 16));
    File::open(path)?.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Resolve the concrete layout of `path` (extension, then content sniffing).
pub fn detect_format(path: &Path, opts: &SourceOptions) -> Result<ResolvedFormat, ImportError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let head = sample(path, 64 * 1024).map_err(|e| ImportError::io(path, e))?;
    let body = head.strip_prefix(UTF8_BOM).unwrap_or(&head);
    let first = body.iter().copied().find(|b| !b.is_ascii_whitespace());

    let is_json = match opts.format {
        FormatChoice::Csv => false,
        FormatChoice::Json => true,
        FormatChoice::Auto => match ext.as_str() {
            "json" | "ndjson" | "jsonl" => true,
            "csv" | "tsv" | "txt" | "tab" => false,
            _ => matches!(first, Some(b'[' | b'{')),
        },
    };
    if is_json {
        return Ok(match first {
            Some(b'[') => ResolvedFormat::JsonArray,
            _ => ResolvedFormat::JsonLines,
        });
    }
    let delimiter = match opts.csv.delimiter {
        Some(d) => d,
        None if ext == "tsv" || ext == "tab" => b'\t',
        None => detect_delimiter(body, opts.csv.quote),
    };
    Ok(ResolvedFormat::Csv { delimiter })
}

/// Open a streaming source for `path`.
///
/// `json_columns`: the key list to project JSON objects onto (normally the
/// columns shown in the preview). `None` infers it from the first
/// `opts.json_infer_rows` rows (an extra bounded pre-scan).
pub fn open_source(
    path: &Path,
    opts: &SourceOptions,
    json_columns: Option<&[String]>,
) -> Result<Box<dyn RowSource>, ImportError> {
    let format = detect_format(path, opts)?;
    let total = std::fs::metadata(path).ok().map(|m| m.len());
    let open = || File::open(path).map_err(|e| ImportError::io(path, e));
    match format {
        ResolvedFormat::Csv { delimiter } => {
            let mut csv = opts.csv.clone();
            csv.delimiter = Some(delimiter);
            Ok(Box::new(CsvSource::new(open()?, &csv, total)?))
        }
        ResolvedFormat::JsonArray | ResolvedFormat::JsonLines => {
            let layout = if format == ResolvedFormat::JsonArray {
                JsonLayout::Array
            } else {
                JsonLayout::Lines
            };
            let columns = match json_columns {
                Some(c) => c.to_vec(),
                None => JsonSource::infer_columns(open()?, layout, opts.json_infer_rows)?,
            };
            Ok(Box::new(JsonSource::new(open()?, layout, columns, total)?))
        }
    }
}

/// First rows of a file for the dialog preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPreview {
    pub format: ResolvedFormat,
    pub columns: Vec<String>,
    pub rows: Vec<SourceRow>,
    /// Read problems seen while previewing (a fatal one ends the preview).
    pub problems: Vec<ReadError>,
    pub total_bytes: Option<u64>,
    /// `true` when the file has more rows than were previewed.
    pub truncated: bool,
}

/// Read the first `max_rows` rows of `path`.
pub fn preview_file(
    path: &Path,
    opts: &SourceOptions,
    max_rows: usize,
) -> Result<ImportPreview, ImportError> {
    let mut src = open_source(path, opts, None)?;
    let mut rows = Vec::new();
    let mut problems = Vec::new();
    let mut truncated = false;
    while let Some(next) = src.next_row() {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        match next {
            Ok(r) => rows.push(r),
            // Keep what was read so far; the dialog shows the problem.
            Err(e) if e.fatal && (!rows.is_empty() || !src.columns().is_empty()) => {
                problems.push(e);
                break;
            }
            Err(e) if e.fatal => return Err(ImportError::Read(e)),
            Err(e) => {
                if problems.len() < 100 {
                    problems.push(e);
                }
            }
        }
    }
    Ok(ImportPreview {
        format: src.format(),
        columns: src.columns().to_vec(),
        rows,
        problems,
        total_bytes: src.total_bytes(),
        truncated,
    })
}
