//! Streaming CSV source (delimiter auto-detect, quotes, header on/off, UTF-8
//! with/without BOM or Windows-1252, CRLF, embedded newlines, ragged rows).

use std::io::{BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ImportError;
use super::source::{
    CountingReader, ReadError, ResolvedFormat, RowSource, SourceRow, TextEncoding, skip_bom,
};

/// CSV reader options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvOptions {
    /// `None` = auto-detect among `,` `;` tab `|`.
    pub delimiter: Option<u8>,
    pub quote: u8,
    /// First record holds column names.
    pub has_header: bool,
    pub encoding: TextEncoding,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: None,
            quote: b'"',
            has_header: true,
            encoding: TextEncoding::Utf8,
        }
    }
}

const CANDIDATES: [u8; 4] = *b",;\t|";

/// Pick the delimiter whose per-line count (outside quotes) is most
/// consistent and non-zero across the sampled lines. Defaults to `,`.
pub fn detect_delimiter(sample: &[u8], quote: u8) -> u8 {
    // Split the sample into logical lines, honouring quoted newlines.
    let mut lines: Vec<[usize; 4]> = Vec::new();
    let mut counts = [0usize; 4];
    let mut in_quotes = false;
    let mut any = false;
    for &b in sample {
        if b == quote {
            in_quotes = !in_quotes;
            any = true;
            continue;
        }
        if in_quotes {
            continue;
        }
        if b == b'\n' {
            if any {
                lines.push(counts);
            }
            counts = [0; 4];
            any = false;
            if lines.len() >= 50 {
                break;
            }
            continue;
        }
        if b != b'\r' {
            any = true;
        }
        if let Some(i) = CANDIDATES.iter().position(|&c| c == b) {
            counts[i] += 1;
        }
    }
    // A trailing partial line only counts if the sample ended the file.
    if any && lines.is_empty() {
        lines.push(counts);
    }
    let mut best = (b',', 0usize, 0usize); // (delimiter, consistent lines, field count)
    for (i, &cand) in CANDIDATES.iter().enumerate() {
        let mut freq: Vec<(usize, usize)> = Vec::new();
        for l in &lines {
            let n = l[i];
            if n == 0 {
                continue;
            }
            match freq.iter_mut().find(|(v, _)| *v == n) {
                Some(f) => f.1 += 1,
                None => freq.push((n, 1)),
            }
        }
        let Some(&(mode, hits)) = freq.iter().max_by_key(|(v, c)| (*c, *v)) else {
            continue;
        };
        if (hits, mode) > (best.1, best.2) {
            best = (cand, hits, mode);
        }
    }
    best.0
}

const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
];

/// Decode Windows-1252 bytes.
pub fn decode_cp1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => CP1252_HIGH[(b - 0x80) as usize],
            _ => b as char,
        })
        .collect()
}

fn decode(bytes: &[u8], enc: TextEncoding) -> Result<String, String> {
    match enc {
        TextEncoding::Utf8 => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| format!("invalid UTF-8 ({e}); try the Windows-1252 encoding")),
        TextEncoding::Windows1252 => Ok(decode_cp1252(bytes)),
    }
}

/// Streaming CSV row source.
pub struct CsvSource {
    reader: csv::Reader<BufReader<CountingReader<Box<dyn Read + Send>>>>,
    columns: Vec<String>,
    delimiter: u8,
    encoding: TextEncoding,
    record: csv::ByteRecord,
    /// The first data row when `has_header == false` (already read to size
    /// the column list).
    pending: Option<csv::ByteRecord>,
    row: u64,
    bytes: Arc<AtomicU64>,
    total: Option<u64>,
    done: bool,
}

impl CsvSource {
    /// Build from any reader. `opts.delimiter` must be resolved by the caller
    /// (falls back to `,`).
    pub fn new<R: Read + Send + 'static>(
        input: R,
        opts: &CsvOptions,
        total: Option<u64>,
    ) -> Result<Self, ImportError> {
        let (counting, bytes) = CountingReader::new(Box::new(input) as Box<dyn Read + Send>);
        let mut buffered = BufReader::with_capacity(64 * 1024, counting);
        skip_bom(&mut buffered)
            .map_err(|e| ImportError::Read(ReadError::fatal(None, e.to_string())))?;
        let delimiter = opts.delimiter.unwrap_or(b',');
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .quote(opts.quote)
            .has_headers(false)
            .flexible(true)
            .from_reader(buffered);

        let mut first = csv::ByteRecord::new();
        let has_first = reader
            .read_byte_record(&mut first)
            .map_err(|e| ImportError::Read(ReadError::fatal(Some(1), e.to_string())))?;
        let (columns, pending) = if !has_first {
            (Vec::new(), None)
        } else if opts.has_header {
            let mut cols = Vec::with_capacity(first.len());
            for (i, f) in first.iter().enumerate() {
                let name = decode(f, opts.encoding).map_err(|e| {
                    ImportError::Read(ReadError::fatal(None, format!("header: {e}")))
                })?;
                let name = name.trim().to_string();
                cols.push(if name.is_empty() {
                    format!("column_{}", i + 1)
                } else {
                    name
                });
            }
            (cols, None)
        } else {
            let cols = (1..=first.len()).map(|i| format!("column_{i}")).collect();
            (cols, Some(first))
        };
        Ok(Self {
            reader,
            columns,
            delimiter,
            encoding: opts.encoding,
            record: csv::ByteRecord::new(),
            pending,
            row: 0,
            bytes,
            total,
            done: !has_first,
        })
    }

    fn convert(&self, rec: &csv::ByteRecord, row: u64) -> Result<SourceRow, ReadError> {
        let width = self.columns.len();
        if rec.len() > width && rec.iter().skip(width).any(|f| !f.is_empty()) {
            return Err(ReadError::row(
                row,
                format!("row has {} fields, expected {width}", rec.len()),
            ));
        }
        let mut cells = Vec::with_capacity(width);
        for f in rec.iter().take(width) {
            cells.push(Some(
                decode(f, self.encoding).map_err(|e| ReadError::row(row, e))?,
            ));
        }
        // Short (ragged) rows: missing trailing fields are NULL.
        cells.resize(width, None);
        Ok(SourceRow { row, cells })
    }
}

impl RowSource for CsvSource {
    fn columns(&self) -> &[String] {
        &self.columns
    }

    fn next_row(&mut self) -> Option<Result<SourceRow, ReadError>> {
        if let Some(rec) = self.pending.take() {
            self.row += 1;
            return Some(self.convert(&rec, self.row));
        }
        if self.done {
            return None;
        }
        let mut rec = std::mem::take(&mut self.record);
        let res = match self.reader.read_byte_record(&mut rec) {
            Ok(false) => {
                self.done = true;
                None
            }
            Ok(true) => {
                self.row += 1;
                Some(self.convert(&rec, self.row))
            }
            Err(e) => {
                self.done = true;
                Some(Err(ReadError::fatal(Some(self.row + 1), e.to_string())))
            }
        };
        self.record = rec;
        res
    }

    fn bytes_read(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn total_bytes(&self) -> Option<u64> {
        self.total
    }

    fn format(&self) -> ResolvedFormat {
        ResolvedFormat::Csv {
            delimiter: self.delimiter,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(data: &[u8], opts: CsvOptions) -> (Vec<String>, Vec<Result<SourceRow, ReadError>>) {
        let mut src = CsvSource::new(std::io::Cursor::new(data.to_vec()), &opts, None).unwrap();
        let mut rows = Vec::new();
        while let Some(r) = src.next_row() {
            rows.push(r);
        }
        (src.columns().to_vec(), rows)
    }

    fn cells(r: &Result<SourceRow, ReadError>) -> Vec<Option<&str>> {
        r.as_ref()
            .unwrap()
            .cells
            .iter()
            .map(|c| c.as_deref())
            .collect()
    }

    #[test]
    fn bom_crlf_and_header() {
        let data = b"\xEF\xBB\xBFid,name\r\n1,Alice\r\n2,Bob\r\n";
        let (cols, rows) = read_all(data, CsvOptions::default());
        assert_eq!(cols, ["id", "name"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(cells(&rows[0]), [Some("1"), Some("Alice")]);
        assert_eq!(rows[1].as_ref().unwrap().row, 2);
    }

    #[test]
    fn quoting_embedded_newlines_and_delimiters() {
        let data = "a;b\n\"x;y\";\"line1\nline2 \"\"q\"\"\"\n".as_bytes();
        let opts = CsvOptions {
            delimiter: Some(b';'),
            ..CsvOptions::default()
        };
        let (_, rows) = read_all(data, opts);
        assert_eq!(rows.len(), 1);
        assert_eq!(cells(&rows[0]), [Some("x;y"), Some("line1\nline2 \"q\"")]);
    }

    #[test]
    fn custom_quote_char() {
        let opts = CsvOptions {
            delimiter: Some(b','),
            quote: b'\'',
            ..CsvOptions::default()
        };
        let (_, rows) = read_all(b"a,b\n'x,y',2\n", opts);
        assert_eq!(cells(&rows[0]), [Some("x,y"), Some("2")]);
    }

    #[test]
    fn no_header_names_columns() {
        let opts = CsvOptions {
            has_header: false,
            ..CsvOptions::default()
        };
        let (cols, rows) = read_all(b"1,2,3\n4,5,6\n", opts);
        assert_eq!(cols, ["column_1", "column_2", "column_3"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].as_ref().unwrap().row, 1);
        assert_eq!(cells(&rows[1]), [Some("4"), Some("5"), Some("6")]);
    }

    #[test]
    fn ragged_rows() {
        let (cols, rows) = read_all(b"a,b,c\n1,2\n1,2,3,\n1,2,3,4\n", CsvOptions::default());
        assert_eq!(cols.len(), 3);
        assert_eq!(cells(&rows[0]), [Some("1"), Some("2"), None]);
        // Extra *empty* trailing field is tolerated.
        assert_eq!(cells(&rows[1]), [Some("1"), Some("2"), Some("3")]);
        let err = rows[2].as_ref().unwrap_err();
        assert!(!err.fatal);
        assert_eq!(err.row, Some(3));
        assert!(err.message.contains("4 fields"));
    }

    #[test]
    fn encodings() {
        let (_, rows) = read_all(b"a\ncaf\xE9\n", CsvOptions::default());
        let err = rows[0].as_ref().unwrap_err();
        assert!(!err.fatal && err.message.contains("UTF-8"));
        let opts = CsvOptions {
            encoding: TextEncoding::Windows1252,
            ..CsvOptions::default()
        };
        let (_, rows) = read_all(b"a\ncaf\xE9 \x80\n", opts);
        assert_eq!(cells(&rows[0]), [Some("café €")]);
    }

    #[test]
    fn empty_file_and_header_only() {
        let (cols, rows) = read_all(b"", CsvOptions::default());
        assert!(cols.is_empty() && rows.is_empty());
        let (cols, rows) = read_all(b"x,y\n", CsvOptions::default());
        assert_eq!(cols, ["x", "y"]);
        assert!(rows.is_empty());
    }

    #[test]
    fn delimiter_detection() {
        assert_eq!(detect_delimiter(b"a,b,c\n1,2,3\n", b'"'), b',');
        assert_eq!(detect_delimiter(b"a;b;c\n1;2,5;3\n4;5;6\n", b'"'), b';');
        assert_eq!(detect_delimiter(b"a\tb\n1\t2\n", b'"'), b'\t');
        assert_eq!(detect_delimiter(b"a|b\n\"x,y,z\"|2\n", b'"'), b'|');
        assert_eq!(detect_delimiter(b"single\nvalue\n", b'"'), b',');
        assert_eq!(detect_delimiter(b"a;b", b'"'), b';');
    }

    #[test]
    fn cp1252_table() {
        assert_eq!(
            decode_cp1252(b"\x93q\x94 \x99"),
            "\u{201C}q\u{201D} \u{2122}"
        );
    }
}
