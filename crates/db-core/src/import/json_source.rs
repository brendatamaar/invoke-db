//! Streaming JSON source: a top-level array of objects, or JSON Lines
//! (one object per line / whitespace-separated objects).
//!
//! A small byte-level scanner walks the stream so only one row object is ever
//! materialised. Numbers keep their exact source text (no `f64` round trip),
//! strings are decoded by `serde_json`, and nested objects / arrays are kept as
//! their (validated) raw JSON text.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ImportError;
use super::source::{CountingReader, ReadError, ResolvedFormat, RowSource, SourceRow, skip_bom};

/// Container layout of a JSON file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonLayout {
    Array,
    Lines,
}

/// Scalar or raw value of one object member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonCell {
    Null,
    /// Decoded string, number text, `true` / `false`, or raw nested JSON.
    Text(String),
}

type ScanResult<T> = Result<T, String>;

/// Byte-level JSON scanner over a buffered reader.
struct Scanner<R: BufRead> {
    r: R,
    line: u64,
}

impl<R: BufRead> Scanner<R> {
    fn peek(&mut self) -> ScanResult<Option<u8>> {
        let buf = self.r.fill_buf().map_err(|e| e.to_string())?;
        Ok(buf.first().copied())
    }

    fn bump(&mut self) -> ScanResult<Option<u8>> {
        let b = self.peek()?;
        if let Some(b) = b {
            if b == b'\n' {
                self.line += 1;
            }
            self.r.consume(1);
        }
        Ok(b)
    }

    fn skip_ws(&mut self) -> ScanResult<()> {
        while let Some(b) = self.peek()? {
            if !b.is_ascii_whitespace() {
                break;
            }
            self.bump()?;
        }
        Ok(())
    }

    fn expect(&mut self, want: u8) -> ScanResult<()> {
        match self.bump()? {
            Some(b) if b == want => Ok(()),
            Some(b) => Err(format!(
                "line {}: expected '{}', found '{}'",
                self.line, want as char, b as char
            )),
            None => Err(format!(
                "unexpected end of input, expected '{}'",
                want as char
            )),
        }
    }

    /// Raw bytes of a string token including quotes.
    fn raw_string(&mut self, out: &mut Vec<u8>) -> ScanResult<()> {
        self.expect(b'"')?;
        out.push(b'"');
        loop {
            match self.bump()? {
                None => return Err("unterminated string".into()),
                Some(b'\\') => {
                    out.push(b'\\');
                    match self.bump()? {
                        Some(b) => out.push(b),
                        None => return Err("unterminated string".into()),
                    }
                }
                Some(b'"') => {
                    out.push(b'"');
                    return Ok(());
                }
                Some(b) => out.push(b),
            }
        }
    }

    fn string(&mut self) -> ScanResult<String> {
        let mut raw = Vec::new();
        self.raw_string(&mut raw)?;
        if !raw.contains(&b'\\') {
            let inner = &raw[1..raw.len() - 1];
            if let Ok(s) = std::str::from_utf8(inner)
                && !s.bytes().any(|b| b < 0x20)
            {
                return Ok(s.to_owned());
            }
        }
        serde_json::from_slice::<String>(&raw)
            .map_err(|e| format!("line {}: invalid string: {e}", self.line))
    }

    /// Raw text of any value (used for nested values, numbers, literals).
    fn raw_value(&mut self, out: &mut Vec<u8>) -> ScanResult<()> {
        self.skip_ws()?;
        match self.peek()? {
            Some(b'"') => self.raw_string(out),
            Some(open @ (b'{' | b'[')) => {
                let mut depth = 0usize;
                loop {
                    match self.peek()? {
                        None => return Err(format!("unterminated '{}'", open as char)),
                        Some(b'"') => self.raw_string(out)?,
                        Some(b) => {
                            self.bump()?;
                            out.push(b);
                            match b {
                                b'{' | b'[' => depth += 1,
                                b'}' | b']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        return Ok(());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Some(_) => {
                while let Some(b) = self.peek()? {
                    if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                        out.push(b);
                        self.bump()?;
                    } else {
                        break;
                    }
                }
                if out.is_empty() {
                    let found = self
                        .peek()?
                        .map_or("end of input".to_string(), |b| format!("'{}'", b as char));
                    return Err(format!(
                        "line {}: expected a value, found {found}",
                        self.line
                    ));
                }
                Ok(())
            }
            None => Err("unexpected end of input, expected a value".into()),
        }
    }

    fn cell(&mut self) -> ScanResult<JsonCell> {
        self.skip_ws()?;
        if self.peek()? == Some(b'"') {
            return self.string().map(JsonCell::Text);
        }
        let mut raw = Vec::new();
        self.raw_value(&mut raw)?;
        let line = self.line;
        serde_json::from_slice::<serde::de::IgnoredAny>(&raw)
            .map_err(|e| format!("line {line}: invalid JSON value: {e}"))?;
        if raw == b"null" {
            return Ok(JsonCell::Null);
        }
        String::from_utf8(raw)
            .map(JsonCell::Text)
            .map_err(|_| format!("line {line}: invalid UTF-8"))
    }

    /// Parse one object (cursor at `{`) into ordered members.
    fn object(&mut self) -> ScanResult<Vec<(String, JsonCell)>> {
        self.expect(b'{')?;
        let mut members = Vec::new();
        self.skip_ws()?;
        if self.peek()? == Some(b'}') {
            self.bump()?;
            return Ok(members);
        }
        loop {
            self.skip_ws()?;
            let key = self.string()?;
            self.skip_ws()?;
            self.expect(b':')?;
            let value = self.cell()?;
            members.push((key, value));
            self.skip_ws()?;
            match self.bump()? {
                Some(b',') => continue,
                Some(b'}') => return Ok(members),
                Some(b) => {
                    return Err(format!(
                        "line {}: expected ',' or '}}' in object, found '{}'",
                        self.line, b as char
                    ));
                }
                None => return Err("unterminated object".into()),
            }
        }
    }
}

/// One item of the stream: an object, or a non-object value (row error).
enum Item {
    Object(Vec<(String, JsonCell)>),
    NotObject,
}

struct JsonStream<R: BufRead> {
    sc: Scanner<R>,
    layout: JsonLayout,
    started: bool,
    finished: bool,
}

impl<R: BufRead> JsonStream<R> {
    fn new(mut r: R, layout: JsonLayout) -> ScanResult<Self> {
        skip_bom(&mut r).map_err(|e| e.to_string())?;
        Ok(Self {
            sc: Scanner { r, line: 1 },
            layout,
            started: false,
            finished: false,
        })
    }

    fn next_item(&mut self) -> ScanResult<Option<Item>> {
        if self.finished {
            return Ok(None);
        }
        self.sc.skip_ws()?;
        match self.layout {
            JsonLayout::Array => {
                if !self.started {
                    self.started = true;
                    self.sc.expect(b'[')?;
                    self.sc.skip_ws()?;
                    if self.sc.peek()? == Some(b']') {
                        self.sc.bump()?;
                        return self.finish();
                    }
                } else {
                    match self.sc.bump()? {
                        Some(b',') => {}
                        Some(b']') => return self.finish(),
                        Some(b) => {
                            return Err(format!(
                                "line {}: expected ',' or ']' after array element, found '{}'",
                                self.sc.line, b as char
                            ));
                        }
                        None => return Err("unterminated top-level array".into()),
                    }
                    self.sc.skip_ws()?;
                }
            }
            JsonLayout::Lines => {
                if self.sc.peek()?.is_none() {
                    self.finished = true;
                    return Ok(None);
                }
            }
        }
        let item = if self.sc.peek()? == Some(b'{') {
            Item::Object(self.sc.object()?)
        } else {
            let mut sink = Vec::new();
            self.sc.raw_value(&mut sink)?;
            Item::NotObject
        };
        if self.layout == JsonLayout::Array {
            self.sc.skip_ws()?;
        }
        Ok(Some(item))
    }

    fn finish(&mut self) -> ScanResult<Option<Item>> {
        self.finished = true;
        self.sc.skip_ws()?;
        if let Some(b) = self.sc.peek()? {
            return Err(format!(
                "line {}: unexpected '{}' after the top-level array",
                self.sc.line, b as char
            ));
        }
        Ok(None)
    }
}

/// Streaming JSON row source projecting objects onto a fixed column list.
pub struct JsonSource {
    stream: JsonStream<BufReader<CountingReader<Box<dyn Read + Send>>>>,
    columns: Vec<String>,
    index: HashMap<String, usize>,
    format: ResolvedFormat,
    row: u64,
    bytes: Arc<AtomicU64>,
    total: Option<u64>,
    failed: bool,
}

fn buffered<R: Read + Send + 'static>(
    input: R,
) -> (
    BufReader<CountingReader<Box<dyn Read + Send>>>,
    Arc<AtomicU64>,
) {
    let (counting, bytes) = CountingReader::new(Box::new(input) as Box<dyn Read + Send>);
    (BufReader::with_capacity(64 * 1024, counting), bytes)
}

impl JsonSource {
    pub fn new<R: Read + Send + 'static>(
        input: R,
        layout: JsonLayout,
        columns: Vec<String>,
        total: Option<u64>,
    ) -> Result<Self, ImportError> {
        let (r, bytes) = buffered(input);
        let stream =
            JsonStream::new(r, layout).map_err(|e| ImportError::Read(ReadError::fatal(None, e)))?;
        let index = columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.clone(), i))
            .collect();
        Ok(Self {
            stream,
            columns,
            index,
            format: match layout {
                JsonLayout::Array => ResolvedFormat::JsonArray,
                JsonLayout::Lines => ResolvedFormat::JsonLines,
            },
            row: 0,
            bytes,
            total,
            failed: false,
        })
    }

    /// Union of object keys (first-seen order) over the first `max_rows` rows.
    pub fn infer_columns<R: Read + Send + 'static>(
        input: R,
        layout: JsonLayout,
        max_rows: usize,
    ) -> Result<Vec<String>, ImportError> {
        let (r, _) = buffered(input);
        let mut stream =
            JsonStream::new(r, layout).map_err(|e| ImportError::Read(ReadError::fatal(None, e)))?;
        let mut cols: Vec<String> = Vec::new();
        let mut seen: HashMap<String, ()> = HashMap::new();
        let mut n = 0usize;
        while n < max_rows.max(1) {
            match stream.next_item() {
                Ok(Some(Item::Object(members))) => {
                    for (k, _) in members {
                        if seen.insert(k.clone(), ()).is_none() {
                            cols.push(k);
                        }
                    }
                }
                Ok(Some(Item::NotObject)) => {}
                Ok(None) => break,
                Err(e) => {
                    // Columns from the rows read so far are still useful; the
                    // error resurfaces with a row number while streaming.
                    if cols.is_empty() {
                        return Err(ImportError::Read(ReadError::fatal(Some(n as u64 + 1), e)));
                    }
                    break;
                }
            }
            n += 1;
        }
        Ok(cols)
    }
}

impl RowSource for JsonSource {
    fn columns(&self) -> &[String] {
        &self.columns
    }

    fn next_row(&mut self) -> Option<Result<SourceRow, ReadError>> {
        if self.failed {
            return None;
        }
        match self.stream.next_item() {
            Ok(None) => None,
            Ok(Some(item)) => {
                self.row += 1;
                let row = self.row;
                Some(match item {
                    Item::NotObject => Err(ReadError::row(row, "element is not a JSON object")),
                    Item::Object(members) => {
                        let mut cells = vec![None; self.columns.len()];
                        for (k, v) in members {
                            if let Some(&i) = self.index.get(&k) {
                                cells[i] = match v {
                                    JsonCell::Null => None,
                                    JsonCell::Text(s) => Some(s),
                                };
                            }
                        }
                        Ok(SourceRow { row, cells })
                    }
                })
            }
            Err(e) => {
                self.failed = true;
                Some(Err(ReadError::fatal(Some(self.row + 1), e)))
            }
        }
    }

    fn bytes_read(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn total_bytes(&self) -> Option<u64> {
        self.total
    }

    fn format(&self) -> ResolvedFormat {
        self.format
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(data: &str, layout: JsonLayout) -> JsonSource {
        let cols =
            JsonSource::infer_columns(std::io::Cursor::new(data.as_bytes().to_vec()), layout, 100)
                .unwrap();
        JsonSource::new(
            std::io::Cursor::new(data.as_bytes().to_vec()),
            layout,
            cols,
            None,
        )
        .unwrap()
    }

    fn all(s: &mut JsonSource) -> Vec<Result<SourceRow, ReadError>> {
        std::iter::from_fn(|| s.next_row()).collect()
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
    fn array_of_objects_with_types_and_order() {
        let data = "\u{FEFF} [ {\"id\": 1, \"name\": \"A\\\"lice\", \"ok\": true, \"n\": null},\n\
                    {\"name\": \"Bob\", \"id\": 12345678901234567890123, \"extra\": {\"k\": [1, 2]}, \"f\": 1.10} ] \n";
        let mut s = src(data, JsonLayout::Array);
        assert_eq!(s.columns(), ["id", "name", "ok", "n", "extra", "f"]);
        let rows = all(&mut s);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            cells(&rows[0]),
            [Some("1"), Some("A\"lice"), Some("true"), None, None, None]
        );
        assert_eq!(
            cells(&rows[1]),
            [
                Some("12345678901234567890123"),
                Some("Bob"),
                None,
                None,
                Some("{\"k\": [1, 2]}"),
                Some("1.10")
            ]
        );
        assert!(s.bytes_read() > 0);
    }

    #[test]
    fn ndjson_lines_and_unicode_escapes() {
        let data = "{\"a\": \"\\u00e9\\ud83c\\udf89\", \"b\": -2.5e3}\n\n{\"b\": 3, \"a\": \"x,y\\n\"}\r\n";
        let mut s = src(data, JsonLayout::Lines);
        assert_eq!(s.columns(), ["a", "b"]);
        let rows = all(&mut s);
        assert_eq!(cells(&rows[0]), [Some("é🎉"), Some("-2.5e3")]);
        assert_eq!(cells(&rows[1]), [Some("x,y\n"), Some("3")]);
    }

    #[test]
    fn non_object_elements_are_row_errors() {
        let mut s = src("[{\"a\": 1}, 5, \"x\", [1], {\"a\": 2}]", JsonLayout::Array);
        let rows = all(&mut s);
        assert_eq!(rows.len(), 5);
        assert!(
            rows[1]
                .as_ref()
                .is_err_and(|e| !e.fatal && e.row == Some(2))
        );
        assert!(rows[3].is_err());
        assert_eq!(cells(&rows[4]), [Some("2")]);
    }

    #[test]
    fn malformed_json_is_fatal() {
        let data = "[{\"a\": 1}, {\"a\": tru}]";
        let mut s = JsonSource::new(
            std::io::Cursor::new(data.as_bytes().to_vec()),
            JsonLayout::Array,
            vec!["a".into()],
            None,
        )
        .unwrap();
        assert!(s.next_row().unwrap().is_ok());
        let err = s.next_row().unwrap().unwrap_err();
        assert!(err.fatal);
        assert_eq!(err.row, Some(2));
        assert!(s.next_row().is_none());

        let mut s = JsonSource::new(
            std::io::Cursor::new(b"[{\"a\": 1} {\"a\": 2}]".to_vec()),
            JsonLayout::Array,
            vec!["a".into()],
            None,
        )
        .unwrap();
        assert!(s.next_row().unwrap().is_ok());
        assert!(s.next_row().unwrap().unwrap_err().fatal);

        let mut s = JsonSource::new(
            std::io::Cursor::new(b"[{\"a\": 1}] trailing".to_vec()),
            JsonLayout::Array,
            vec!["a".into()],
            None,
        )
        .unwrap();
        assert!(s.next_row().unwrap().is_ok());
        assert!(s.next_row().unwrap().unwrap_err().fatal);
    }

    #[test]
    fn empty_inputs() {
        let mut s = src("[ ]", JsonLayout::Array);
        assert!(s.columns().is_empty());
        assert!(s.next_row().is_none());
        let mut s = src("\n\n", JsonLayout::Lines);
        assert!(s.next_row().is_none());
    }

    #[test]
    fn duplicate_keys_last_wins_and_unknown_keys_ignored() {
        let mut s = JsonSource::new(
            std::io::Cursor::new(b"{\"a\": 1, \"zz\": 9, \"a\": 2}".to_vec()),
            JsonLayout::Lines,
            vec!["a".into()],
            None,
        )
        .unwrap();
        assert_eq!(cells(&s.next_row().unwrap()), [Some("2")]);
    }
}
