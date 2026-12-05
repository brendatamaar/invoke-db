//! Tests for the streaming XLSX exporter. Produced files are read back with `calamine`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use calamine::{Data, Range, Reader, Xlsx, open_workbook};

use super::*;
use crate::driver::DbEngine;
use crate::export::ExportFormat;
use crate::storage::ColumnData;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Per-test scratch directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("invoke-db-xlsx-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn meta(name: &str, type_name: &str) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        type_name: type_name.to_string(),
        type_oid: 0,
    }
}

fn opts() -> ExportOptions {
    // `ExportFormat::Xlsx` is added by the coordinator; the exporter ignores `format`.
    ExportOptions::for_format(ExportFormat::Csv, DbEngine::Postgres)
}

fn text_col(values: &[Option<&str>]) -> ColumnData {
    let mut c = ColumnData::new_text(values.len());
    for v in values {
        c.push_text(*v);
    }
    c
}

fn page(columns: Vec<ColumnData>) -> ResultPage {
    let row_count = columns.first().map_or(0, ColumnData::len);
    ResultPage { row_count, columns }
}

fn export_to_file(
    path: &Path,
    columns: &[ColumnMeta],
    pages: &[ResultPage],
    options: &ExportOptions,
    xlsx: &XlsxOptions,
) -> XlsxExportReport {
    let mut exporter = XlsxExporter::create(path, columns, options, xlsx).unwrap();
    for p in pages {
        exporter.write_page(p).unwrap();
    }
    exporter.finish_with_report().unwrap()
}

fn read_sheet(path: &Path, name: &str) -> Range<Data> {
    let mut wb: Xlsx<_> = open_workbook(path).unwrap();
    wb.worksheet_range(name).unwrap()
}

fn sheet_names(path: &Path) -> Vec<String> {
    let wb: Xlsx<_> = open_workbook(path).unwrap();
    wb.sheet_names()
}

fn cell(range: &Range<Data>, row: u32, col: u32) -> Data {
    range.get_value((row, col)).cloned().unwrap_or(Data::Empty)
}

fn num(data: &Data) -> f64 {
    match data {
        Data::Float(v) => *v,
        Data::Int(v) => *v as f64,
        Data::DateTime(dt) => dt.as_f64(),
        other => panic!("expected a number, got {other:?}"),
    }
}

fn is_datetime(data: &Data) -> bool {
    matches!(data, Data::DateTime(_))
}

fn string(data: &Data) -> &str {
    match data {
        Data::String(s) => s,
        other => panic!("expected a string, got {other:?}"),
    }
}

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} != {b}");
}

/// `Write` sink shared with the test so bytes can be inspected after `finish`.
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// pure helpers
// ---------------------------------------------------------------------------

#[test]
fn xlsx_sheet_name_rules() {
    assert_eq!(validate_sheet_name("orders"), Ok(()));
    assert_eq!(validate_sheet_name("Pedidos 2026 ☕"), Ok(()));
    assert_eq!(validate_sheet_name(""), Err(SheetNameError::Empty));
    assert_eq!(
        validate_sheet_name(&"x".repeat(32)),
        Err(SheetNameError::TooLong { chars: 32 })
    );
    assert_eq!(validate_sheet_name(&"é".repeat(31)), Ok(()));
    for bad in SHEET_NAME_FORBIDDEN_CHARS {
        assert_eq!(
            validate_sheet_name(&format!("a{bad}b")),
            Err(SheetNameError::ForbiddenChar(bad))
        );
    }
    assert_eq!(
        validate_sheet_name("'quoted"),
        Err(SheetNameError::Apostrophe)
    );
    assert_eq!(
        validate_sheet_name("HISTORY"),
        Err(SheetNameError::Reserved)
    );

    assert_eq!(
        sanitize_sheet_name("sales/2026:Q1", "Sheet"),
        "sales_2026_Q1"
    );
    assert_eq!(sanitize_sheet_name("  'x'  ", "Sheet"), "x");
    assert_eq!(sanitize_sheet_name("'''", "Sheet"), "Sheet");
    assert_eq!(sanitize_sheet_name("history", "Sheet"), "Sheet");
    assert_eq!(sanitize_sheet_name(&"t".repeat(40), "Sheet").len(), 31);

    assert_eq!(rollover_sheet_name(None, 1), "Sheet1");
    assert_eq!(rollover_sheet_name(None, 12), "Sheet12");
    assert_eq!(rollover_sheet_name(Some("orders"), 1), "orders");
    assert_eq!(rollover_sheet_name(Some("orders"), 2), "orders (2)");
    let long = rollover_sheet_name(Some(&"a".repeat(31)), 10);
    assert_eq!(long.chars().count(), 31);
    assert!(long.ends_with(" (10)"));
    assert_eq!(validate_sheet_name(&long), Ok(()));
}

#[test]
fn xlsx_text_hint_classification() {
    assert_eq!(classify_text_hint("numeric"), TextHint::Decimal);
    assert_eq!(classify_text_hint("DECIMAL(10,2)"), TextHint::Decimal);
    assert_eq!(classify_text_hint("BIGINT UNSIGNED"), TextHint::Number);
    assert_eq!(classify_text_hint("INTEGER"), TextHint::Number);
    assert_eq!(classify_text_hint("DATETIME(6)"), TextHint::DateTime);
    assert_eq!(classify_text_hint("date"), TextHint::DateTime);
    assert_eq!(
        classify_text_hint("timestamp with time zone"),
        TextHint::DateTime
    );
    assert_eq!(classify_text_hint("TIME"), TextHint::Time);
    assert_eq!(classify_text_hint("timetz"), TextHint::Plain);
    assert_eq!(classify_text_hint("varchar(20)"), TextHint::Plain);
    assert_eq!(classify_text_hint("money"), TextHint::Plain);
    assert_eq!(classify_text_hint("jsonb"), TextHint::Plain);
}

#[test]
fn xlsx_exact_number_parsing() {
    let n = parse_exact_number("123.45").unwrap();
    assert_eq!(n.value, 123.45);
    assert_eq!(n.scale, Some(2));
    assert_eq!(parse_exact_number("-0.50").unwrap().scale, Some(2));
    assert_eq!(parse_exact_number("42").unwrap().scale, Some(0));
    assert_eq!(parse_exact_number("1.5e3").unwrap().value, 1500.0);
    assert_eq!(parse_exact_number("1.5e3").unwrap().scale, None);
    // 15 significant digits are fine, 16 are not.
    assert!(parse_exact_number("999999999999999").is_some());
    assert!(parse_exact_number("9007199254740993").is_none());
    assert!(parse_exact_number("18446744073709551615").is_none());
    assert!(parse_exact_number("0.1234567890123456").is_none());
    // Trailing/leading zeros are not significant.
    assert!(parse_exact_number("100000000000000000000").is_some());
    assert!(parse_exact_number("0.000000000000000001").is_some());
    for bad in [
        "", "-", ".", "1.2.3", "1e", "NaN", "inf", "0x10", "1,000", " 1", "$5",
    ] {
        assert!(parse_exact_number(bad).is_none(), "{bad:?}");
    }
    assert!(parse_exact_number("1e999").is_none());
}

#[test]
fn xlsx_datetime_parsing_and_serials() {
    assert_eq!(excel_day_serial(days_from_civil(1900, 1, 1)), Some(1));
    assert_eq!(excel_day_serial(days_from_civil(1900, 2, 28)), Some(59));
    assert_eq!(excel_day_serial(days_from_civil(1900, 3, 1)), Some(61));
    assert_eq!(excel_day_serial(days_from_civil(1970, 1, 1)), Some(25_569));
    assert_eq!(excel_day_serial(days_from_civil(2000, 1, 1)), Some(36_526));
    assert_eq!(
        excel_day_serial(days_from_civil(9999, 12, 31)),
        Some(2_958_465)
    );
    assert_eq!(excel_day_serial(days_from_civil(1899, 12, 31)), None);
    assert_eq!(excel_day_serial(days_from_civil(10_000, 1, 1)), None);

    let d = parse_iso_datetime("2024-02-29").unwrap();
    assert!(!d.has_time);
    assert_eq!(d.excel_serial(), Some(45_351.0));
    assert!(parse_iso_datetime("2023-02-29").is_none());
    assert!(parse_iso_datetime("0000-00-00").is_none());
    assert!(parse_iso_datetime("infinity").is_none());
    assert!(parse_iso_datetime("2024-01-01 24:00:00").is_none());
    assert!(parse_iso_datetime("2024-01-01 10:00:00 BC").is_none());

    let t = parse_iso_datetime("2024-01-01T12:00:00.5").unwrap();
    assert_eq!(t.micros, 500_000);
    approx(t.excel_serial().unwrap(), 45_292.5 + 0.5 / 86_400.0);
    // Offsets are normalized to UTC.
    let z = parse_iso_datetime("2024-01-01 07:00:00+07").unwrap();
    approx(z.excel_serial().unwrap(), 45_292.0);
    let z = parse_iso_datetime("2024-01-01 00:30:00-01:00").unwrap();
    approx(z.excel_serial().unwrap(), 45_292.0 + 1.5 / 24.0);
    assert!(parse_iso_datetime("2024-01-01 10:00Z").is_some());

    let tm = parse_time_of_day("10:30:00").unwrap();
    approx(tm.day_fraction(), 0.4375);
    assert_eq!(parse_time_of_day("838:59:59").unwrap().hours, 838);
    assert!(parse_time_of_day("-01:00:00").is_none());
    assert!(parse_time_of_day("10:61").is_none());
    assert!(parse_time_of_day("10:30:00+02").is_none());
}

// ---------------------------------------------------------------------------
// round trips through calamine
// ---------------------------------------------------------------------------

#[test]
fn xlsx_typed_cells_per_kind_round_trip() {
    let dir = TempDir::new("kinds");
    let path = dir.file("kinds.xlsx");
    let columns = vec![
        meta("flag", "bool"),
        meta("small", "int2"),
        meta("medium", "int4"),
        meta("big", "int8"),
        meta("f32", "float4"),
        meta("f64", "float8"),
        meta("ts", "timestamptz"),
        meta("uid", "uuid"),
        meta("zip", "text"),
        meta("amount", "numeric"),
        meta("day", "date"),
        meta("stamp", "DATETIME"),
        meta("clock", "TIME"),
        meta("blob", "bytea"),
        meta("u64", "BIGINT UNSIGNED"),
    ];

    let mut flag = ColumnData::new_bool(2);
    flag.push_bool(Some(true));
    flag.push_bool(Some(false));
    let mut small = ColumnData::new_int16(2);
    small.push_i16(Some(-7));
    small.push_i16(Some(i16::MAX));
    let mut medium = ColumnData::new_int32(2);
    medium.push_i32(Some(123_456));
    medium.push_i32(Some(i32::MIN));
    let mut big = ColumnData::new_int64(2);
    big.push_i64(Some(EXCEL_MAX_SAFE_INTEGER));
    big.push_i64(Some(i64::MAX));
    let mut f32c = ColumnData::new_float32(2);
    f32c.push_f32(Some(0.1));
    f32c.push_f32(Some(f32::INFINITY));
    let mut f64c = ColumnData::new_float64(2);
    f64c.push_f64(Some(-2.5));
    f64c.push_f64(Some(f64::NAN));
    let mut ts = ColumnData::new_timestamp(2, true);
    ts.push_timestamp(Some(0)); // 2000-01-01 00:00:00Z
    ts.push_timestamp(Some(1_500_000)); // 2000-01-01 00:00:01.5Z
    let mut uid = ColumnData::new_uuid(2);
    uid.push_uuid(Some([
        0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00,
        0x00,
    ]));
    uid.push_uuid(Some([0; 16]));
    let zip = text_col(&[Some("00123"), Some("=SUM(A1)")]);
    let amount = text_col(&[Some("123.45"), Some("12345678901234567890.5")]);
    let day = text_col(&[Some("2024-02-29"), Some("0000-00-00")]);
    let stamp = text_col(&[Some("2024-01-01 07:00:00+07"), Some("1899-12-31 00:00:00")]);
    let clock = text_col(&[Some("10:30:00"), Some("838:59:59")]);
    let mut blob = ColumnData::new_bytes(2);
    blob.push_bytes(Some(&[0xDE, 0xAD, 0xBE, 0xEF]));
    blob.push_bytes(Some(&[]));
    let u64c = text_col(&[Some("42"), Some("18446744073709551615")]);

    let report = export_to_file(
        &path,
        &columns,
        &[page(vec![
            flag, small, medium, big, f32c, f64c, ts, uid, zip, amount, day, stamp, clock, blob,
            u64c,
        ])],
        &opts(),
        &XlsxOptions::default(),
    );
    assert_eq!(report.stats.rows_written, 2);
    assert!(report.stats.bytes_written > 0);
    assert_eq!(
        report.stats.bytes_written as u64,
        fs::metadata(&path).unwrap().len()
    );
    // big i64::MAX, f32 inf, f64 NaN, 20-digit numeric, u64::MAX.
    assert_eq!(report.numbers_as_text, 5);
    // 0000-00-00 and 1899-12-31.
    assert_eq!(report.dates_as_text, 2);

    let r = read_sheet(&path, "Sheet1");
    // Header
    for (idx, col) in columns.iter().enumerate() {
        assert_eq!(string(&cell(&r, 0, idx as u32)), col.name);
    }
    // bool
    assert_eq!(cell(&r, 1, 0), Data::Bool(true));
    assert_eq!(cell(&r, 2, 0), Data::Bool(false));
    // ints
    assert_eq!(num(&cell(&r, 1, 1)), -7.0);
    assert_eq!(num(&cell(&r, 2, 1)), 32_767.0);
    assert_eq!(num(&cell(&r, 1, 2)), 123_456.0);
    assert_eq!(num(&cell(&r, 2, 2)), f64::from(i32::MIN));
    assert_eq!(num(&cell(&r, 1, 3)), EXCEL_MAX_SAFE_INTEGER as f64);
    assert_eq!(string(&cell(&r, 2, 3)), i64::MAX.to_string());
    // floats
    assert_eq!(num(&cell(&r, 1, 4)), 0.1);
    assert_eq!(string(&cell(&r, 2, 4)), "inf");
    assert_eq!(num(&cell(&r, 1, 5)), -2.5);
    assert_eq!(string(&cell(&r, 2, 5)), "NaN");
    // native timestamps → datetime cells
    let ts0 = cell(&r, 1, 6);
    assert!(is_datetime(&ts0), "{ts0:?}");
    approx(num(&ts0), 36_526.0);
    approx(num(&cell(&r, 2, 6)), 36_526.0 + 1.5 / 86_400.0);
    // uuid text
    assert_eq!(
        string(&cell(&r, 1, 7)),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    // plain text keeps leading zeros and is never a formula
    assert_eq!(string(&cell(&r, 1, 8)), "00123");
    assert_eq!(string(&cell(&r, 2, 8)), "=SUM(A1)");
    // numeric text
    assert_eq!(num(&cell(&r, 1, 9)), 123.45);
    assert_eq!(string(&cell(&r, 2, 9)), "12345678901234567890.5");
    // date text
    let d = cell(&r, 1, 10);
    assert!(is_datetime(&d));
    assert_eq!(num(&d), 45_351.0);
    assert_eq!(string(&cell(&r, 2, 10)), "0000-00-00");
    // datetime text with offset, normalized to UTC
    approx(num(&cell(&r, 1, 11)), 45_292.0);
    assert_eq!(string(&cell(&r, 2, 11)), "1899-12-31 00:00:00");
    // time text
    approx(num(&cell(&r, 1, 12)), 0.4375);
    approx(
        num(&cell(&r, 2, 12)),
        (838.0 * 3600.0 + 59.0 * 60.0 + 59.0) / 86_400.0,
    );
    // bytes as hex text
    assert_eq!(string(&cell(&r, 1, 13)), "\\xdeadbeef");
    assert_eq!(string(&cell(&r, 2, 13)), "\\x");
    // BIGINT UNSIGNED text
    assert_eq!(num(&cell(&r, 1, 14)), 42.0);
    assert_eq!(string(&cell(&r, 2, 14)), u64::MAX.to_string());

    let mut wb: Xlsx<_> = open_workbook(&path).unwrap();
    let props = wb.workbook_properties().unwrap();
    assert_eq!(props.title.as_deref(), Some("Query result"));
}

#[test]
fn xlsx_typed_dates_off_writes_iso_text() {
    let dir = TempDir::new("nodates");
    let path = dir.file("t.xlsx");
    let columns = vec![meta("ts", "timestamp"), meta("day", "date")];
    let mut ts = ColumnData::new_timestamp(1, false);
    ts.push_timestamp(Some(0));
    let day = text_col(&[Some("2024-02-29")]);
    let xlsx = XlsxOptions {
        typed_dates: false,
        ..XlsxOptions::default()
    };
    let report = export_to_file(&path, &columns, &[page(vec![ts, day])], &opts(), &xlsx);
    assert_eq!(report.dates_as_text, 0);
    let r = read_sheet(&path, "Sheet1");
    assert_eq!(string(&cell(&r, 1, 0)), "2000-01-01 00:00:00");
    assert_eq!(string(&cell(&r, 1, 1)), "2024-02-29");
}

#[test]
fn xlsx_nulls_blank_or_null_text() {
    let dir = TempDir::new("nulls");
    let columns = vec![meta("id", "int8"), meta("name", "text"), meta("ts", "date")];
    let make_page = || {
        let mut id = ColumnData::new_int64(2);
        id.push_i64(None);
        id.push_i64(Some(2));
        let name = text_col(&[Some("a"), None]);
        let ts = text_col(&[None, Some("2024-01-01")]);
        page(vec![id, name, ts])
    };

    let blank = dir.file("blank.xlsx");
    export_to_file(
        &blank,
        &columns,
        &[make_page()],
        &opts(),
        &XlsxOptions::default(),
    );
    let r = read_sheet(&blank, "Sheet1");
    assert_eq!(cell(&r, 1, 0), Data::Empty);
    assert_eq!(string(&cell(&r, 1, 1)), "a");
    assert_eq!(cell(&r, 1, 2), Data::Empty);
    assert_eq!(num(&cell(&r, 2, 0)), 2.0);
    assert_eq!(cell(&r, 2, 1), Data::Empty);

    let labeled = dir.file("labeled.xlsx");
    let mut o = opts();
    o.null_text = "NULL".to_string();
    export_to_file(
        &labeled,
        &columns,
        &[make_page()],
        &o,
        &XlsxOptions::default(),
    );
    let r = read_sheet(&labeled, "Sheet1");
    assert_eq!(string(&cell(&r, 1, 0)), "NULL");
    assert_eq!(string(&cell(&r, 2, 1)), "NULL");
    assert_eq!(string(&cell(&r, 1, 2)), "NULL");
}

#[test]
fn xlsx_header_freeze_autofilter_and_widths() {
    let dir = TempDir::new("header");
    let columns = vec![meta("id", "int4"), meta("description", "text")];
    let make_page = || {
        let mut id = ColumnData::new_int32(3);
        let mut desc = ColumnData::new_text(3);
        for i in 0..3 {
            id.push_i32(Some(i));
            desc.push_text(Some(&"x".repeat(10 + i as usize * 100)));
        }
        page(vec![id, desc])
    };

    let path = dir.file("with_header.xlsx");
    let mut o = opts();
    o.table_name = Some("orders".to_string());
    let report = export_to_file(&path, &columns, &[make_page()], &o, &XlsxOptions::default());
    assert_eq!(report.sheets.len(), 1);
    let layout = &report.sheets[0];
    assert_eq!(layout.name, "orders");
    assert_eq!(layout.rows, 4);
    assert!(layout.has_header);
    assert!(layout.frozen_header);
    assert_eq!(layout.autofilter, Some((0, 0, 3, 1)));
    assert_eq!(layout.column_widths.len(), 2);
    assert!(layout.column_widths[0] >= MIN_COL_WIDTH);
    assert_eq!(layout.column_widths[1], MAX_COL_WIDTH);
    assert_eq!(sheet_names(&path), vec!["orders".to_string()]);
    let r = read_sheet(&path, "orders");
    assert_eq!(string(&cell(&r, 0, 0)), "id");
    assert_eq!(string(&cell(&r, 0, 1)), "description");
    assert_eq!(num(&cell(&r, 3, 0)), 2.0);
    let mut wb: Xlsx<_> = open_workbook(&path).unwrap();
    assert_eq!(
        wb.workbook_properties().unwrap().title.as_deref(),
        Some("orders")
    );

    // Toggles off.
    let path = dir.file("no_freeze.xlsx");
    let xlsx = XlsxOptions {
        freeze_header: false,
        autofilter: false,
        sheet_name: "Custom Sheet".to_string(),
        ..XlsxOptions::default()
    };
    let report = export_to_file(&path, &columns, &[make_page()], &o, &xlsx);
    assert!(!report.sheets[0].frozen_header);
    assert_eq!(report.sheets[0].autofilter, None);
    assert_eq!(sheet_names(&path), vec!["Custom Sheet".to_string()]);

    // No headers: data starts at row 0, no freeze or filter.
    let path = dir.file("no_header.xlsx");
    let mut o = opts();
    o.include_headers = false;
    let report = export_to_file(&path, &columns, &[make_page()], &o, &XlsxOptions::default());
    let layout = &report.sheets[0];
    assert_eq!(layout.rows, 3);
    assert!(!layout.has_header && !layout.frozen_header);
    assert_eq!(layout.autofilter, None);
    let r = read_sheet(&path, "Sheet1");
    assert_eq!(num(&cell(&r, 0, 0)), 0.0);
    assert_eq!(r.height(), 3);
}

#[test]
fn xlsx_unicode_round_trip() {
    let dir = TempDir::new("unicode");
    let path = dir.file("unicode.xlsx");
    let samples = [
        "Café ☕",
        "日本語テキスト",
        "emoji 🚀👩‍💻",
        "RTL مرحبا",
        "_x0041_ literal",
        "tab\tand\nnewline",
    ];
    let columns = vec![meta("名前 🚀", "text")];
    let values: Vec<Option<&str>> = samples.iter().map(|s| Some(*s)).collect();
    let mut o = opts();
    o.table_name = Some("Données".to_string());
    let report = export_to_file(
        &path,
        &columns,
        &[page(vec![text_col(&values)])],
        &o,
        &XlsxOptions::default(),
    );
    assert_eq!(report.sanitized_cells, 0);
    assert_eq!(sheet_names(&path), vec!["Données".to_string()]);
    let r = read_sheet(&path, "Données");
    assert_eq!(string(&cell(&r, 0, 0)), "名前 🚀");
    for (i, s) in samples.iter().enumerate() {
        assert_eq!(string(&cell(&r, i as u32 + 1, 0)), *s);
    }
}

#[test]
fn xlsx_truncates_at_excel_cell_limit() {
    let dir = TempDir::new("trunc");
    let path = dir.file("trunc.xlsx");
    let long_ascii = "a".repeat(40_000);
    let exact = "b".repeat(EXCEL_MAX_CELL_CHARS);
    let long_emoji = "🚀".repeat(20_000); // 40,000 UTF-16 units
    let columns = vec![meta("txt", "text"), meta("blob", "bytea")];
    let txt = text_col(&[Some(&long_ascii), Some(&exact), Some(&long_emoji)]);
    let mut blob = ColumnData::new_bytes(3);
    blob.push_bytes(Some(&vec![0xAB; 20_000]));
    blob.push_bytes(Some(&[1]));
    blob.push_bytes(None);
    let report = export_to_file(
        &path,
        &columns,
        &[page(vec![txt, blob])],
        &opts(),
        &XlsxOptions::default(),
    );
    assert_eq!(report.truncated_cells, 3);
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.contains("3 cell(s) truncated"))
    );

    let r = read_sheet(&path, "Sheet1");
    assert_eq!(string(&cell(&r, 1, 0)), "a".repeat(EXCEL_MAX_CELL_CHARS));
    assert_eq!(string(&cell(&r, 2, 0)), exact);
    let emoji = cell(&r, 3, 0);
    let emoji = string(&emoji);
    assert_eq!(emoji.chars().count(), EXCEL_MAX_CELL_CHARS / 2);
    assert!(emoji.encode_utf16().count() <= EXCEL_MAX_CELL_CHARS);
    let hex = cell(&r, 1, 1);
    let hex = string(&hex);
    assert!(hex.starts_with("\\xabab"));
    assert!(hex.len() <= EXCEL_MAX_CELL_CHARS);
}

#[test]
fn xlsx_strips_invalid_xml_characters() {
    let dir = TempDir::new("xmlchars");
    let path = dir.file("xml.xlsx");
    let columns = vec![meta("bad\u{1}header", "text")];
    let txt = text_col(&[
        Some("a\u{1}b\u{0}c\u{1F}d"),
        Some("keep\ttab\nnewline\rcr"),
        Some("non\u{FFFE}char\u{FFFF}s \u{F8FF}"),
    ]);
    let mut o = opts();
    o.null_text = "\u{7}NULL".to_string();
    let report = export_to_file(
        &path,
        &columns,
        &[page(vec![txt])],
        &o,
        &XlsxOptions::default(),
    );
    // Header + rows 1 and 3 (null_text is sanitized once at construction, not counted).
    assert_eq!(report.sanitized_cells, 3);
    let r = read_sheet(&path, "Sheet1");
    assert_eq!(string(&cell(&r, 0, 0)), "badheader");
    assert_eq!(string(&cell(&r, 1, 0)), "abcd");
    assert_eq!(string(&cell(&r, 2, 0)), "keep\ttab\nnewline\rcr");
    assert_eq!(string(&cell(&r, 3, 0)), "nonchars \u{F8FF}");
}

#[test]
fn xlsx_sheet_rollover_with_small_limit() {
    let dir = TempDir::new("rollover");
    let columns = vec![meta("n", "int8"), meta("label", "text")];
    let make_pages = || -> Vec<ResultPage> {
        // 10 rows in pages of 4, 4, 2.
        let mut pages = Vec::new();
        let mut next = 0i64;
        for size in [4, 4, 2] {
            let mut n = ColumnData::new_int64(size);
            let mut label = ColumnData::new_text(size);
            for _ in 0..size {
                n.push_i64(Some(next));
                label.push_text(Some(&format!("row {next}")));
                next += 1;
            }
            pages.push(page(vec![n, label]));
        }
        pages
    };

    // Header + 3 data rows per sheet → 4 sheets (3, 3, 3, 1).
    let path = dir.file("roll.xlsx");
    let xlsx = XlsxOptions {
        rows_per_sheet: 4,
        ..XlsxOptions::default()
    };
    let report = export_to_file(&path, &columns, &make_pages(), &opts(), &xlsx);
    assert_eq!(report.stats.rows_written, 10);
    let names: Vec<_> = report.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, ["Sheet1", "Sheet2", "Sheet3", "Sheet4"]);
    assert_eq!(
        report.sheets.iter().map(|s| s.rows).collect::<Vec<_>>(),
        [4, 4, 4, 2]
    );
    assert_eq!(report.sheets[3].autofilter, Some((0, 0, 1, 1)));
    assert!(report.sheets.iter().all(|s| s.frozen_header));
    assert!(report.warnings()[0].contains("4 worksheets"));
    assert_eq!(sheet_names(&path), names);
    let mut expected = 0i64;
    for name in &names {
        let r = read_sheet(&path, name);
        assert_eq!(string(&cell(&r, 0, 0)), "n", "header repeated on {name}");
        for row in 1..r.height() as u32 {
            assert_eq!(num(&cell(&r, row, 0)), expected as f64);
            assert_eq!(string(&cell(&r, row, 1)), format!("row {expected}"));
            expected += 1;
        }
    }
    assert_eq!(expected, 10);

    // Named base and no headers: 3 rows per sheet → 4 sheets, names "orders (n)".
    let path = dir.file("roll_named.xlsx");
    let mut o = opts();
    o.include_headers = false;
    let xlsx = XlsxOptions {
        rows_per_sheet: 3,
        sheet_name: "orders".to_string(),
        ..XlsxOptions::default()
    };
    let report = export_to_file(&path, &columns, &make_pages(), &o, &xlsx);
    let names: Vec<_> = report.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, ["orders", "orders (2)", "orders (3)", "orders (4)"]);
    assert_eq!(sheet_names(&path), names);
    let r = read_sheet(&path, "orders (4)");
    assert_eq!(num(&cell(&r, 0, 0)), 9.0);

    // Exactly filling a sheet does not create an empty extra sheet.
    let path = dir.file("roll_exact.xlsx");
    let xlsx = XlsxOptions {
        rows_per_sheet: 11,
        ..XlsxOptions::default()
    };
    let report = export_to_file(&path, &columns, &make_pages(), &opts(), &xlsx);
    assert_eq!(report.sheets.len(), 1);
    assert_eq!(report.sheets[0].rows, 11);
}

#[test]
fn xlsx_empty_results() {
    let dir = TempDir::new("empty");
    // Columns but no rows → header only.
    let path = dir.file("header_only.xlsx");
    let columns = vec![meta("a", "int4"), meta("b", "text")];
    let mut exporter =
        XlsxExporter::create(&path, &columns, &opts(), &XlsxOptions::default()).unwrap();
    assert_eq!(
        exporter
            .write_page(&page(vec![
                ColumnData::new_int32(0),
                ColumnData::new_text(0)
            ]))
            .unwrap(),
        0
    );
    assert_eq!(exporter.write_page(&ResultPage::default()).unwrap(), 0);
    let report = exporter.finish_with_report().unwrap();
    assert_eq!(report.stats.rows_written, 0);
    assert_eq!(report.sheets[0].autofilter, Some((0, 0, 0, 1)));
    assert!(report.warnings().is_empty());
    let r = read_sheet(&path, "Sheet1");
    assert_eq!(r.height(), 1);
    assert_eq!(string(&cell(&r, 0, 1)), "b");

    // No columns at all → still a valid workbook with one empty sheet.
    let path = dir.file("nothing.xlsx");
    let report = export_to_file(&path, &[], &[], &opts(), &XlsxOptions::default());
    assert_eq!(report.stats.rows_written, 0);
    assert_eq!(report.sheets[0].autofilter, None);
    assert!(read_sheet(&path, "Sheet1").is_empty());
}

#[test]
fn xlsx_many_pages_streamed_to_writer() {
    let columns = vec![
        meta("id", "int8"),
        meta("name", "text"),
        meta("score", "float8"),
    ];
    let sink = SharedBuf::default();
    let mut exporter =
        XlsxExporter::to_writer(sink.clone(), &columns, &opts(), &XlsxOptions::default()).unwrap();
    let pages = 50;
    let rows_per_page = 200;
    for p in 0..pages {
        let mut id = ColumnData::new_int64(rows_per_page);
        let mut name = ColumnData::new_text(rows_per_page);
        let mut score = ColumnData::new_float64(rows_per_page);
        for r in 0..rows_per_page {
            let n = (p * rows_per_page + r) as i64;
            id.push_i64(Some(n));
            name.push_text(Some(&format!("name-{n}")));
            score.push_f64(Some(n as f64 / 4.0));
        }
        assert_eq!(
            exporter.write_page(&page(vec![id, name, score])).unwrap(),
            rows_per_page
        );
        assert_eq!(exporter.rows_written(), (p + 1) * rows_per_page);
    }
    // Nothing reaches the writer before `finish`.
    assert!(sink.0.lock().unwrap().is_empty());
    let stats = exporter.finish().unwrap();
    let total = pages * rows_per_page;
    assert_eq!(stats.rows_written, total);
    let bytes = sink.0.lock().unwrap().clone();
    assert_eq!(stats.bytes_written, bytes.len());

    let mut wb = Xlsx::new(Cursor::new(bytes)).unwrap();
    let r = wb.worksheet_range("Sheet1").unwrap();
    assert_eq!(r.height(), total + 1);
    for n in [0usize, 1, 199, 200, 5_000, total - 1] {
        let row = n as u32 + 1;
        assert_eq!(num(&cell(&r, row, 0)), n as f64);
        assert_eq!(string(&cell(&r, row, 1)), format!("name-{n}"));
        assert_eq!(num(&cell(&r, row, 2)), n as f64 / 4.0);
    }
}

#[test]
fn xlsx_errors_and_cancel_leave_destination_untouched() {
    let dir = TempDir::new("cancel");
    let columns = vec![meta("a", "int4")];

    // Invalid sheet name is rejected up front.
    let err = XlsxExporter::create(
        dir.file("x.xlsx"),
        &columns,
        &opts(),
        &XlsxOptions {
            sheet_name: "bad/name".to_string(),
            ..XlsxOptions::default()
        },
    )
    .err()
    .unwrap();
    assert!(matches!(err, ExportError::InvalidConfig(_)), "{err}");

    // Too many columns.
    let wide: Vec<_> = (0..=EXCEL_MAX_COLS)
        .map(|i| meta(&format!("c{i}"), "int4"))
        .collect();
    assert!(matches!(
        XlsxExporter::create(dir.file("w.xlsx"), &wide, &opts(), &XlsxOptions::default()),
        Err(ExportError::InvalidConfig(_))
    ));

    // Column mismatch mid-stream, then the exporter is dropped (cancel).
    let path = dir.file("existing.xlsx");
    fs::write(&path, b"previous contents").unwrap();
    let mut exporter =
        XlsxExporter::create(&path, &columns, &opts(), &XlsxOptions::default()).unwrap();
    let mut a = ColumnData::new_int32(1);
    a.push_i32(Some(1));
    exporter.write_page(&page(vec![a])).unwrap();
    let mismatch = page(vec![ColumnData::new_int32(0), ColumnData::new_int32(0)]);
    assert!(matches!(
        exporter.write_page(&mismatch),
        Err(ExportError::ColumnCountMismatch {
            expected: 1,
            actual: 2
        })
    ));
    drop(exporter);
    assert_eq!(fs::read(&path).unwrap(), b"previous contents");
    assert!(!partial_path_for(&path).exists());

    // A fresh path that is cancelled is never created.
    let fresh = dir.file("nested/dir/fresh.xlsx");
    let exporter =
        XlsxExporter::create(&fresh, &columns, &opts(), &XlsxOptions::default()).unwrap();
    drop(exporter);
    assert!(!fresh.exists());
    assert!(!partial_path_for(&fresh).exists());

    // A finished export replaces the existing file atomically.
    let exporter = XlsxExporter::create(&path, &columns, &opts(), &XlsxOptions::default()).unwrap();
    exporter.finish().unwrap();
    assert!(!partial_path_for(&path).exists());
    assert_eq!(sheet_names(&path), vec!["Sheet1".to_string()]);
}

#[test]
fn xlsx_custom_temp_dir() {
    let dir = TempDir::new("tempdir");
    let path = dir.file("t.xlsx");
    let xlsx = XlsxOptions {
        temp_dir: Some(dir.0.clone()),
        ..XlsxOptions::default()
    };
    export_to_file(&path, &[meta("a", "text")], &[], &opts(), &xlsx);
    assert!(path.exists());

    let missing = XlsxOptions {
        temp_dir: Some(dir.file("does-not-exist")),
        ..XlsxOptions::default()
    };
    assert!(XlsxExporter::create(&path, &[meta("a", "text")], &opts(), &missing).is_err());
}

/// Resident set size in bytes (Linux only).
fn rss_bytes() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// Performance budget: 200,000 rows × 6 columns (~1.2 M cells) in 1,000-row pages.
///
/// * Memory: constant-memory mode keeps only the current row in RAM, so RSS growth
///   between 10 % and 100 % of the rows must stay under 48 MiB (a non-streaming workbook
///   would hold all ~1.2 M cells, well over 150 MiB). Measured on Linux only; the bound is
///   loose because other tests run concurrently in the same process.
/// * Time: < 15 s in release, < 120 s in debug (unoptimized zip/deflate is slow).
#[test]
fn xlsx_200k_rows_stays_within_memory_and_time_budget() {
    const ROWS: usize = 200_000;
    const PAGE: usize = 1_000;
    let dir = TempDir::new("perf");
    let path = dir.file("perf.xlsx");
    let columns = vec![
        meta("id", "int8"),
        meta("name", "text"),
        meta("score", "float8"),
        meta("active", "bool"),
        meta("created", "timestamptz"),
        meta("amount", "numeric"),
    ];

    let started = Instant::now();
    let mut exporter =
        XlsxExporter::create(&path, &columns, &opts(), &XlsxOptions::default()).unwrap();
    let mut rss_at_10 = None;
    for p in 0..ROWS / PAGE {
        let mut id = ColumnData::new_int64(PAGE);
        let mut name = ColumnData::new_text(PAGE);
        let mut score = ColumnData::new_float64(PAGE);
        let mut active = ColumnData::new_bool(PAGE);
        let mut created = ColumnData::new_timestamp(PAGE, true);
        let mut amount = ColumnData::new_text(PAGE);
        for r in 0..PAGE {
            let n = (p * PAGE + r) as i64;
            id.push_i64(Some(n));
            name.push_text(Some(&format!("customer number {n}")));
            score.push_f64(Some(n as f64 * 0.25));
            active.push_bool(Some(n % 2 == 0));
            created.push_timestamp(Some(n * 1_000_000));
            amount.push_text(Some(&format!("{}.{:02}", n / 7, n % 100)));
        }
        exporter
            .write_page(&page(vec![id, name, score, active, created, amount]))
            .unwrap();
        if p == ROWS / PAGE / 10 {
            rss_at_10 = rss_bytes();
        }
    }
    let rss_at_100 = rss_bytes();
    let stream_elapsed = started.elapsed();
    let report = exporter.finish_with_report().unwrap();
    let total_elapsed = started.elapsed();

    assert_eq!(report.stats.rows_written, ROWS);
    assert_eq!(report.numbers_as_text, 0);
    let file_mb = report.stats.bytes_written as f64 / (1024.0 * 1024.0);
    let growth_mb = match (rss_at_10, rss_at_100) {
        (Some(a), Some(b)) => Some((b.saturating_sub(a)) as f64 / (1024.0 * 1024.0)),
        _ => None,
    };
    eprintln!(
        "xlsx perf: {ROWS} rows streamed in {stream_elapsed:?}, total with save {total_elapsed:?}, \
         file {file_mb:.1} MiB, RSS growth 10%→100%: {growth_mb:?} MiB"
    );

    if let Some(growth) = growth_mb {
        assert!(growth < 48.0, "RSS grew {growth:.1} MiB while streaming");
    }
    let budget = if cfg!(debug_assertions) {
        Duration::from_secs(120)
    } else {
        Duration::from_secs(15)
    };
    assert!(
        total_elapsed < budget,
        "export took {total_elapsed:?} (budget {budget:?})"
    );

    // Spot-check the last row without loading the whole sheet into the assertion.
    let r = read_sheet(&path, "Sheet1");
    assert_eq!(r.height(), ROWS + 1);
    let last = ROWS as u32;
    assert_eq!(num(&cell(&r, last, 0)), (ROWS - 1) as f64);
    assert_eq!(
        string(&cell(&r, last, 1)),
        format!("customer number {}", ROWS - 1)
    );
}
