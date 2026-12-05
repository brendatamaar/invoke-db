//! Target column type classification and raw-cell coercion.
//!
//! Every source cell arrives as text (`Option<String>`). [`TargetType::parse`]
//! classifies the target column's declared type (as reported by the engine's
//! metadata: Postgres `format_type`, MySQL `COLUMN_TYPE`, SQLite declared type)
//! and [`coerce`] validates + normalises one cell into a [`SqlValue`] that the
//! SQL generator renders safely.

use crate::driver::DbEngine;

/// Order of day / month / year in ambiguous all-numeric dates such as
/// `05/04/2024`. ISO forms (`YYYY-MM-DD`, `YYYY/MM/DD`, `YYYYMMDD`) are always
/// accepted regardless of this setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DateOrder {
    /// Only year-first dates are accepted.
    #[default]
    YearFirst,
    /// `DD/MM/YYYY`, `DD-MM-YYYY`, `DD.MM.YYYY`.
    DayFirst,
    /// `MM/DD/YYYY`, `MM-DD-YYYY`, `MM.DD.YYYY`.
    MonthFirst,
}

/// Classified target column type driving validation and literal rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetType {
    /// Integer with inclusive range.
    Integer {
        min: i128,
        max: i128,
    },
    /// Exact decimal; `precision`/`scale` are enforced for the integer part
    /// only (extra fractional digits are rounded by the server).
    Decimal {
        precision: Option<u32>,
        scale: Option<u32>,
    },
    /// Binary floating point.
    Float,
    Boolean,
    Date,
    Time,
    Timestamp {
        with_tz: bool,
    },
    Uuid,
    Json,
    /// Character data; `max_chars` when the engine enforces a declared length.
    Text {
        max_chars: Option<usize>,
    },
    /// MySQL `ENUM('a','b')`.
    Enum(Vec<String>),
    /// Anything else: the text is passed through and the server validates it.
    Other(String),
}

/// A validated, normalised cell ready for SQL rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlValue {
    Null,
    /// Canonical numeric literal (digits, optional sign / point / exponent).
    Number(String),
    Bool(bool),
    /// Any other value, rendered as an escaped string literal.
    Text(String),
}

/// Options influencing how raw cells become values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoerceOptions {
    /// Treat an empty string as SQL NULL.
    pub empty_as_null: bool,
    /// A cell exactly equal to this marker is SQL NULL (e.g. `NULL`, `\N`).
    pub null_marker: Option<String>,
    pub date_order: DateOrder,
    /// Trim surrounding whitespace from text values too (typed values are
    /// always trimmed before parsing).
    pub trim_text: bool,
}

impl Default for CoerceOptions {
    fn default() -> Self {
        Self {
            empty_as_null: true,
            null_marker: None,
            date_order: DateOrder::YearFirst,
            trim_text: false,
        }
    }
}

impl CoerceOptions {
    /// Whether `raw` must be read as SQL NULL under these options.
    pub fn is_null(&self, raw: &str) -> bool {
        (self.empty_as_null && raw.is_empty())
            || self.null_marker.as_deref().is_some_and(|m| m == raw)
    }
}

fn int_range(bits: u32, unsigned: bool) -> (i128, i128) {
    if unsigned {
        (0, (1i128 << bits) - 1)
    } else {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    }
}

/// Split `name(args) suffix` into `(name, Some(args), suffix)`.
fn split_parens(s: &str) -> (&str, Option<&str>, &str) {
    match (s.find('('), s.rfind(')')) {
        (Some(open), Some(close)) if close > open => (
            s[..open].trim(),
            Some(s[open + 1..close].trim()),
            s[close + 1..].trim(),
        ),
        _ => (s.trim(), None, ""),
    }
}

fn parse_num_args(args: Option<&str>) -> (Option<u32>, Option<u32>) {
    let Some(args) = args else {
        return (None, None);
    };
    let mut it = args.split(',').map(|p| p.trim().parse::<u32>().ok());
    (it.next().flatten(), it.next().flatten())
}

/// Parse MySQL enum members: `'a','b''c'` → `["a", "b'c"]`.
fn parse_enum_members(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut cur = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    cur.push('\'');
                }
                '\'' => break,
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                other => cur.push(other),
            }
        }
        out.push(cur);
    }
    out
}

impl TargetType {
    /// Classify a declared column type for `engine`.
    pub fn parse(engine: DbEngine, data_type: &str) -> Self {
        let lower = data_type.trim().to_ascii_lowercase();
        match engine {
            DbEngine::Postgres => Self::parse_pg(&lower, data_type),
            DbEngine::MySql => Self::parse_mysql(&lower, data_type),
            DbEngine::Sqlite => Self::parse_sqlite(&lower, data_type),
        }
    }

    fn parse_pg(lower: &str, raw: &str) -> Self {
        if lower.ends_with("[]") {
            return Self::Other(raw.to_string());
        }
        let (name, args, suffix) = split_parens(lower);
        let with_tz = lower.contains("with time zone");
        match name {
            "smallint" | "int2" | "smallserial" => {
                let (min, max) = int_range(16, false);
                Self::Integer { min, max }
            }
            "integer" | "int" | "int4" | "serial" => {
                let (min, max) = int_range(32, false);
                Self::Integer { min, max }
            }
            "bigint" | "int8" | "bigserial" => {
                let (min, max) = int_range(64, false);
                Self::Integer { min, max }
            }
            "numeric" | "decimal" => {
                let (precision, scale) = parse_num_args(args);
                Self::Decimal {
                    precision,
                    scale: scale.or(precision.map(|_| 0)),
                }
            }
            "real" | "float4" | "double precision" | "float8" | "float" => Self::Float,
            "boolean" | "bool" => Self::Boolean,
            "date" => Self::Date,
            "uuid" => Self::Uuid,
            "json" | "jsonb" => Self::Json,
            "text" | "citext" | "name" => Self::Text { max_chars: None },
            "character varying" | "varchar" | "character" | "char" | "bpchar" => Self::Text {
                max_chars: parse_num_args(args).0.map(|n| n as usize),
            },
            _ if name.starts_with("timestamp") => Self::Timestamp {
                with_tz: with_tz || name == "timestamptz",
            },
            "timestamptz" => Self::Timestamp { with_tz: true },
            _ if name.starts_with("time")
                && (suffix.is_empty() || suffix.contains("time zone")) =>
            {
                Self::Time
            }
            "timetz" => Self::Time,
            _ => Self::Other(raw.to_string()),
        }
    }

    fn parse_mysql(lower: &str, raw: &str) -> Self {
        let (name, args, suffix) = split_parens(lower);
        let unsigned = suffix.contains("unsigned") || name.contains("unsigned");
        let name = name.split_whitespace().next().unwrap_or(name);
        let int = |bits: u32| {
            let (min, max) = int_range(bits, unsigned);
            Self::Integer { min, max }
        };
        match name {
            "tinyint" if args == Some("1") && !unsigned => Self::Boolean,
            "bool" | "boolean" => Self::Boolean,
            "tinyint" => int(8),
            "smallint" => int(16),
            "mediumint" => int(24),
            "int" | "integer" => int(32),
            "bigint" => int(64),
            "year" => Self::Integer { min: 0, max: 2155 },
            "decimal" | "numeric" | "dec" | "fixed" => {
                let (precision, scale) = parse_num_args(args);
                Self::Decimal {
                    precision: precision.or(Some(10)),
                    scale: scale.or(Some(0)),
                }
            }
            "float" | "double" | "real" => Self::Float,
            "date" => Self::Date,
            "time" => Self::Time,
            "datetime" => Self::Timestamp { with_tz: false },
            "timestamp" => Self::Timestamp { with_tz: true },
            "json" => Self::Json,
            "varchar" | "char" | "nvarchar" | "nchar" => Self::Text {
                max_chars: parse_num_args(args).0.map(|n| n as usize),
            },
            "text" | "tinytext" | "mediumtext" | "longtext" => Self::Text { max_chars: None },
            "enum" => Self::Enum(parse_enum_members(args.unwrap_or(""))),
            _ => Self::Other(raw.to_string()),
        }
    }

    fn parse_sqlite(lower: &str, raw: &str) -> Self {
        let (name, args, _) = split_parens(lower);
        match name {
            "boolean" | "bool" => return Self::Boolean,
            "date" => return Self::Date,
            "datetime" | "timestamp" => return Self::Timestamp { with_tz: false },
            "time" => return Self::Time,
            "uuid" | "guid" => return Self::Uuid,
            "json" | "jsonb" => return Self::Json,
            "decimal" | "numeric" => {
                // SQLite does not enforce precision; validate the format only.
                let _ = args;
                return Self::Decimal {
                    precision: None,
                    scale: None,
                };
            }
            _ => {}
        }
        // SQLite type affinity rules (datatype3 §3.1), in order.
        if name.contains("int") {
            let (min, max) = int_range(64, false);
            Self::Integer { min, max }
        } else if name.contains("char") || name.contains("clob") || name.contains("text") {
            Self::Text { max_chars: None }
        } else if name.is_empty() || name.contains("blob") {
            Self::Other(raw.to_string())
        } else if name.contains("real") || name.contains("floa") || name.contains("doub") {
            Self::Float
        } else {
            Self::Other(raw.to_string())
        }
    }

    /// Short label for the UI (`int`, `decimal`, `text(20)`, ...).
    pub fn label(&self) -> String {
        match self {
            Self::Integer { .. } => "integer".into(),
            Self::Decimal { .. } => "decimal".into(),
            Self::Float => "float".into(),
            Self::Boolean => "boolean".into(),
            Self::Date => "date".into(),
            Self::Time => "time".into(),
            Self::Timestamp { with_tz: true } => "timestamptz".into(),
            Self::Timestamp { with_tz: false } => "timestamp".into(),
            Self::Uuid => "uuid".into(),
            Self::Json => "json".into(),
            Self::Text { max_chars: Some(n) } => format!("text({n})"),
            Self::Text { max_chars: None } => "text".into(),
            Self::Enum(_) => "enum".into(),
            Self::Other(raw) => raw.clone(),
        }
    }

    /// Whether this looks like an integer type (used for the "probably
    /// auto-generated primary key" heuristic).
    pub fn is_integer(&self) -> bool {
        matches!(self, Self::Integer { .. })
    }
}

/// Coerce one raw cell into a [`SqlValue`] for a column of type `ty`.
///
/// `None` (absent JSON key / missing CSV field / JSON `null`) is SQL NULL. The
/// returned error is a human-readable reason; callers attach row / column.
pub fn coerce(
    engine: DbEngine,
    ty: &TargetType,
    raw: Option<&str>,
    opts: &CoerceOptions,
) -> Result<SqlValue, String> {
    let Some(raw) = raw else {
        return Ok(SqlValue::Null);
    };
    if opts.is_null(raw) {
        return Ok(SqlValue::Null);
    }
    if raw.contains('\0') {
        return Err("contains a NUL byte".into());
    }
    let t = raw.trim();
    match ty {
        Type::Integer { min, max } => coerce_integer(t, *min, *max),
        Type::Decimal { precision, scale } => coerce_decimal(t, *precision, *scale),
        Type::Float => coerce_float(engine, t),
        Type::Boolean => parse_bool(t)
            .map(SqlValue::Bool)
            .ok_or_else(|| "not a boolean (expected true/false, yes/no, 1/0)".into()),
        Type::Date => coerce_date(t, opts.date_order),
        Type::Time => parse_time(t).map(|(time, off)| {
            SqlValue::Text(match off {
                Some(o) if engine == DbEngine::Postgres => format!("{time}{o}"),
                _ => time,
            })
        }),
        Type::Timestamp { with_tz } => coerce_timestamp(engine, t, *with_tz, opts.date_order),
        Type::Uuid => parse_uuid(t)
            .map(SqlValue::Text)
            .ok_or_else(|| "not a valid UUID".into()),
        Type::Json => match serde_json::from_str::<serde::de::IgnoredAny>(t) {
            Ok(_) => Ok(SqlValue::Text(t.to_string())),
            Err(e) => Err(format!("invalid JSON: {e}")),
        },
        Type::Text { max_chars } => {
            let s = if opts.trim_text { t } else { raw };
            if let Some(max) = max_chars
                && engine != DbEngine::Sqlite
            {
                let n = s.chars().count();
                if n > *max {
                    return Err(format!("text too long ({n} > {max} characters)"));
                }
            }
            Ok(SqlValue::Text(s.to_string()))
        }
        Type::Enum(members) => members
            .iter()
            .find(|m| m.eq_ignore_ascii_case(t))
            .map(|m| SqlValue::Text(m.clone()))
            .ok_or_else(|| format!("not one of the allowed values ({})", members.join(", "))),
        Type::Other(_) => Ok(SqlValue::Text(
            if opts.trim_text { t } else { raw }.to_string(),
        )),
    }
}

use TargetType as Type;

fn coerce_integer(t: &str, min: i128, max: i128) -> Result<SqlValue, String> {
    let (neg, body) = split_sign(t);
    // Accept `12.000` (spreadsheet exports) but nothing with a real fraction.
    let int_part = match body.split_once('.') {
        Some((i, f)) if !i.is_empty() && f.bytes().all(|b| b == b'0') => i,
        Some(_) => return Err("not an integer".into()),
        None => body,
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err("not an integer".into());
    }
    let digits = int_part.trim_start_matches('0');
    if digits.len() > 38 {
        return Err(format!("integer out of range [{min}, {max}]"));
    }
    let mag: i128 = if digits.is_empty() {
        0
    } else {
        digits.parse().map_err(|_| "not an integer".to_string())?
    };
    let v = if neg { -mag } else { mag };
    if v < min || v > max {
        return Err(format!("integer out of range [{min}, {max}]"));
    }
    Ok(SqlValue::Number(v.to_string()))
}

fn split_sign(t: &str) -> (bool, &str) {
    if let Some(rest) = t.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = t.strip_prefix('+') {
        (false, rest)
    } else {
        (false, t)
    }
}

/// Parse a decimal (optional exponent) into canonical `[-]int[.frac]`.
fn normalize_decimal(t: &str) -> Option<(bool, String, String)> {
    let (neg, body) = split_sign(t);
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => {
            let e: i64 = body[i + 1..].parse().ok()?;
            (&body[..i], e)
        }
        None => (body, 0),
    };
    let (ip, fp) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (ip.is_empty() && fp.is_empty())
        || !ip.bytes().all(|b| b.is_ascii_digit())
        || !fp.bytes().all(|b| b.is_ascii_digit())
        || exp.abs() > 1000
    {
        return None;
    }
    let mut digits: String = format!("{ip}{fp}");
    let mut point = ip.len() as i64 + exp;
    if point < 0 {
        digits = format!("{}{digits}", "0".repeat((-point) as usize));
        point = 0;
    }
    if point as usize > digits.len() {
        let pad = point as usize - digits.len();
        digits.push_str(&"0".repeat(pad));
    }
    let (i, f) = digits.split_at(point as usize);
    let i = i.trim_start_matches('0');
    let f = f.trim_end_matches('0');
    Some((neg, i.to_string(), f.to_string()))
}

fn coerce_decimal(t: &str, precision: Option<u32>, scale: Option<u32>) -> Result<SqlValue, String> {
    let (neg, i, f) = normalize_decimal(t).ok_or_else(|| "not a decimal number".to_string())?;
    if let Some(p) = precision {
        let s = scale.unwrap_or(0).min(p);
        let allowed = (p - s) as usize;
        if i.len() > allowed {
            return Err(format!(
                "numeric overflow: at most {allowed} digits before the decimal point (precision {p}, scale {s})"
            ));
        }
    }
    let int = if i.is_empty() { "0" } else { i.as_str() };
    let zero = i.is_empty() && f.is_empty();
    let sign = if neg && !zero { "-" } else { "" };
    Ok(SqlValue::Number(if f.is_empty() {
        format!("{sign}{int}")
    } else {
        format!("{sign}{int}.{f}")
    }))
}

fn coerce_float(engine: DbEngine, t: &str) -> Result<SqlValue, String> {
    let lower = t.to_ascii_lowercase();
    let special = match lower.as_str() {
        "nan" => Some("NaN"),
        "inf" | "+inf" | "infinity" | "+infinity" => Some("Infinity"),
        "-inf" | "-infinity" => Some("-Infinity"),
        _ => None,
    };
    if let Some(s) = special {
        return if engine == DbEngine::Postgres {
            Ok(SqlValue::Text(s.to_string()))
        } else {
            Err(format!("{s} is not supported by this engine"))
        };
    }
    // Only plain decimal syntax (Rust's parser also accepts words like `inf`).
    if !t
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return Err("not a number".into());
    }
    match t.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(SqlValue::Number(format!("{v:?}"))),
        Ok(_) => Err("number out of range".into()),
        Err(_) => Err("not a number".into()),
    }
}

/// Parse common boolean spellings.
pub fn parse_bool(t: &str) -> Option<bool> {
    match t.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "1" | "on" => Some(true),
        "false" | "f" | "no" | "n" | "0" | "off" => Some(false),
        _ => None,
    }
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parse a date into `YYYY-MM-DD`.
pub fn parse_date(t: &str, order: DateOrder) -> Option<String> {
    let (y, m, d) = if t.len() == 8 && all_digits(t) {
        (
            t[..4].parse().ok()?,
            t[4..6].parse().ok()?,
            t[6..].parse().ok()?,
        )
    } else {
        let sep = t.bytes().find(|b| matches!(b, b'-' | b'/' | b'.'))? as char;
        let parts: Vec<&str> = t.split(sep).collect();
        if parts.len() != 3 || !parts.iter().all(|p| all_digits(p)) {
            return None;
        }
        if parts[0].len() == 4 {
            (
                parts[0].parse().ok()?,
                parts[1].parse().ok()?,
                parts[2].parse().ok()?,
            )
        } else if parts[2].len() == 4 && parts[0].len() <= 2 && parts[1].len() <= 2 {
            let a: u32 = parts[0].parse().ok()?;
            let b: u32 = parts[1].parse().ok()?;
            let y: i32 = parts[2].parse().ok()?;
            match order {
                DateOrder::YearFirst => return None,
                DateOrder::DayFirst => (y, b, a),
                DateOrder::MonthFirst => (y, a, b),
            }
        } else {
            return None;
        }
    };
    let (y, m, d): (i32, u32, u32) = (y, m, d);
    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// Parse `HH:MM[:SS[.frac]]` with an optional zone suffix (`Z`, `±HH`,
/// `±HHMM`, `±HH:MM`). Returns `(HH:MM:SS[.frac], Some(±HH:MM))`.
pub fn parse_time(t: &str) -> Result<(String, Option<String>), String> {
    let bad = || format!("not a valid time: {t:?}");
    let (clock, zone) = split_zone(t);
    let zone = match zone {
        Some(z) => Some(parse_zone(z).ok_or_else(bad)?),
        None => None,
    };
    let (hms, frac) = match clock.split_once('.') {
        Some((a, f)) if all_digits(f) && f.len() <= 9 => (a, Some(f)),
        Some(_) => return Err(bad()),
        None => (clock, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if !(2..=3).contains(&parts.len()) || !parts.iter().all(|p| all_digits(p) && p.len() <= 2) {
        return Err(bad());
    }
    let h: u32 = parts[0].parse().map_err(|_| bad())?;
    let m: u32 = parts[1].parse().map_err(|_| bad())?;
    let s: u32 = parts
        .get(2)
        .map_or(Ok(0), |p| p.parse())
        .map_err(|_| bad())?;
    let midnight24 =
        h == 24 && m == 0 && s == 0 && frac.is_none_or(|f| f.bytes().all(|b| b == b'0'));
    if (h > 23 && !midnight24) || m > 59 || s > 60 {
        return Err(bad());
    }
    let mut out = format!("{h:02}:{m:02}:{s:02}");
    if let Some(f) = frac
        && !f.is_empty()
    {
        out.push('.');
        out.push_str(f);
    }
    Ok((out, zone))
}

/// Split a trailing zone designator off a time string.
fn split_zone(t: &str) -> (&str, Option<&str>) {
    if let Some(rest) = t.strip_suffix(['Z', 'z']) {
        return (rest.trim_end(), Some("Z"));
    }
    if let Some(i) = t.rfind(['+', '-']) {
        // Only after the clock (`HH:MM...`), never a date separator.
        if i >= 4 && t[..i].contains(':') {
            return (t[..i].trim_end(), Some(&t[i..]));
        }
    }
    (t, None)
}

fn parse_zone(z: &str) -> Option<String> {
    if z == "Z" {
        return Some("+00:00".into());
    }
    let sign = &z[..1];
    let body = z[1..].replace(':', "");
    if !all_digits(&body) {
        return None;
    }
    let (h, m) = match body.len() {
        2 => (body.parse::<u32>().ok()?, 0),
        4 => (
            body[..2].parse::<u32>().ok()?,
            body[2..].parse::<u32>().ok()?,
        ),
        _ => return None,
    };
    if h > 15 || m > 59 {
        return None;
    }
    Some(format!("{sign}{h:02}:{m:02}"))
}

fn coerce_date(t: &str, order: DateOrder) -> Result<SqlValue, String> {
    if let Some(d) = parse_date(t, order) {
        return Ok(SqlValue::Text(d));
    }
    // A timestamp at exactly midnight is accepted for a DATE column.
    if let Some((date, time, _)) = split_timestamp(t, order)
        && time.trim_start_matches(['0', ':', '.']).is_empty()
    {
        return Ok(SqlValue::Text(date));
    }
    Err(format!("not a valid date: {t:?}"))
}

/// `(YYYY-MM-DD, HH:MM:SS[.frac], Some(±HH:MM))` from a date+time string.
fn split_timestamp(t: &str, order: DateOrder) -> Option<(String, String, Option<String>)> {
    let idx = t.find(['T', 't', ' '])?;
    let date = parse_date(&t[..idx], order)?;
    let (time, zone) = parse_time(t[idx + 1..].trim()).ok()?;
    Some((date, time, zone))
}

fn coerce_timestamp(
    engine: DbEngine,
    t: &str,
    with_tz: bool,
    order: DateOrder,
) -> Result<SqlValue, String> {
    if let Some(d) = parse_date(t, order) {
        return Ok(SqlValue::Text(format!("{d} 00:00:00")));
    }
    let (date, time, zone) =
        split_timestamp(t, order).ok_or_else(|| format!("not a valid timestamp: {t:?}"))?;
    // Postgres `timestamp without time zone` ignores an offset; drop it so the
    // stored wall-clock time is exactly what the file says.
    let keep_zone = with_tz || engine != DbEngine::Postgres;
    Ok(SqlValue::Text(match zone {
        Some(z) if keep_zone => format!("{date} {time}{z}"),
        _ => format!("{date} {time}"),
    }))
}

/// Canonical lowercase hyphenated UUID from hyphenated, plain, braced or
/// `urn:uuid:` forms.
pub fn parse_uuid(t: &str) -> Option<String> {
    let lower = t.to_ascii_lowercase();
    let s = lower.strip_prefix("urn:uuid:").unwrap_or(&lower);
    let s = s
        .strip_prefix('{')
        .and_then(|x| x.strip_suffix('}'))
        .unwrap_or(s);
    let hex: String = if s.len() == 36 {
        let b = s.as_bytes();
        if b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
            return None;
        }
        s.replace('-', "")
    } else {
        s.to_string()
    };
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(engine: DbEngine, ty: &str, raw: &str) -> Result<SqlValue, String> {
        coerce(
            engine,
            &TargetType::parse(engine, ty),
            Some(raw),
            &CoerceOptions::default(),
        )
    }
    fn num(s: &str) -> Result<SqlValue, String> {
        Ok(SqlValue::Number(s.into()))
    }
    fn text(s: &str) -> Result<SqlValue, String> {
        Ok(SqlValue::Text(s.into()))
    }

    #[test]
    fn parse_pg_types() {
        use DbEngine::Postgres as P;
        assert_eq!(
            TargetType::parse(P, "smallint"),
            TargetType::Integer {
                min: -32768,
                max: 32767
            }
        );
        assert!(
            matches!(TargetType::parse(P, "integer"), TargetType::Integer { max, .. } if max == i32::MAX as i128)
        );
        assert!(
            matches!(TargetType::parse(P, "bigint"), TargetType::Integer { max, .. } if max == i64::MAX as i128)
        );
        assert_eq!(
            TargetType::parse(P, "numeric(10,2)"),
            TargetType::Decimal {
                precision: Some(10),
                scale: Some(2)
            }
        );
        assert_eq!(
            TargetType::parse(P, "character varying(20)"),
            TargetType::Text {
                max_chars: Some(20)
            }
        );
        assert_eq!(
            TargetType::parse(P, "timestamp(3) with time zone"),
            TargetType::Timestamp { with_tz: true }
        );
        assert_eq!(
            TargetType::parse(P, "timestamp without time zone"),
            TargetType::Timestamp { with_tz: false }
        );
        assert_eq!(
            TargetType::parse(P, "time without time zone"),
            TargetType::Time
        );
        assert_eq!(TargetType::parse(P, "jsonb"), TargetType::Json);
        assert_eq!(TargetType::parse(P, "uuid"), TargetType::Uuid);
        assert_eq!(TargetType::parse(P, "double precision"), TargetType::Float);
        assert!(matches!(
            TargetType::parse(P, "integer[]"),
            TargetType::Other(_)
        ));
        assert!(matches!(
            TargetType::parse(P, "public.mood"),
            TargetType::Other(_)
        ));
    }

    #[test]
    fn parse_mysql_types() {
        use DbEngine::MySql as M;
        assert_eq!(TargetType::parse(M, "tinyint(1)"), TargetType::Boolean);
        assert_eq!(
            TargetType::parse(M, "tinyint unsigned"),
            TargetType::Integer { min: 0, max: 255 }
        );
        assert_eq!(
            TargetType::parse(M, "int(10) unsigned"),
            TargetType::Integer {
                min: 0,
                max: u32::MAX as i128
            }
        );
        assert_eq!(
            TargetType::parse(M, "mediumint"),
            TargetType::Integer {
                min: -8_388_608,
                max: 8_388_607
            }
        );
        assert_eq!(
            TargetType::parse(M, "enum('a','b''c')"),
            TargetType::Enum(vec!["a".into(), "b'c".into()])
        );
        assert_eq!(
            TargetType::parse(M, "datetime(6)"),
            TargetType::Timestamp { with_tz: false }
        );
        assert_eq!(
            TargetType::parse(M, "varchar(5)"),
            TargetType::Text { max_chars: Some(5) }
        );
        assert_eq!(
            TargetType::parse(M, "decimal(8,3)"),
            TargetType::Decimal {
                precision: Some(8),
                scale: Some(3)
            }
        );
        assert!(matches!(TargetType::parse(M, "blob"), TargetType::Other(_)));
    }

    #[test]
    fn parse_sqlite_affinity() {
        use DbEngine::Sqlite as S;
        assert!(TargetType::parse(S, "INTEGER").is_integer());
        assert!(TargetType::parse(S, "BIGINT").is_integer());
        assert_eq!(
            TargetType::parse(S, "VARCHAR(10)"),
            TargetType::Text { max_chars: None }
        );
        assert_eq!(TargetType::parse(S, "REAL"), TargetType::Float);
        assert_eq!(TargetType::parse(S, "BOOLEAN"), TargetType::Boolean);
        assert_eq!(
            TargetType::parse(S, "DATETIME"),
            TargetType::Timestamp { with_tz: false }
        );
        assert!(matches!(TargetType::parse(S, ""), TargetType::Other(_)));
        assert!(matches!(TargetType::parse(S, "BLOB"), TargetType::Other(_)));
    }

    #[test]
    fn integers_with_range() {
        let pg = DbEngine::Postgres;
        assert_eq!(c(pg, "smallint", " 42 "), num("42"));
        assert_eq!(c(pg, "smallint", "-32768"), num("-32768"));
        assert!(
            c(pg, "smallint", "32768")
                .unwrap_err()
                .contains("out of range")
        );
        assert_eq!(c(pg, "integer", "+7"), num("7"));
        assert_eq!(c(pg, "integer", "007"), num("7"));
        assert_eq!(c(pg, "integer", "12.000"), num("12"));
        assert!(c(pg, "integer", "12.5").is_err());
        assert!(c(pg, "integer", "1e3").is_err());
        assert!(c(pg, "integer", "abc").is_err());
        assert!(c(pg, "integer", "").is_ok()); // empty → NULL by default
        assert_eq!(
            c(pg, "bigint", "9223372036854775807"),
            num("9223372036854775807")
        );
        assert!(c(pg, "bigint", "9223372036854775808").is_err());
        assert!(c(pg, "bigint", "999999999999999999999999999999999999999999").is_err());
        assert!(c(DbEngine::MySql, "int unsigned", "-1").is_err());
        assert_eq!(c(DbEngine::MySql, "year", "2024"), num("2024"));
    }

    #[test]
    fn decimals() {
        let pg = DbEngine::Postgres;
        assert_eq!(c(pg, "numeric(10,2)", "1234.5"), num("1234.5"));
        assert_eq!(c(pg, "numeric(10,2)", "-0.50"), num("-0.5"));
        assert_eq!(c(pg, "numeric(10,2)", "1.5e2"), num("150"));
        assert_eq!(c(pg, "numeric(10,2)", "15e-3"), num("0.015"));
        assert_eq!(c(pg, "numeric(10,2)", "-0"), num("0"));
        assert_eq!(c(pg, "numeric(10,2)", ".25"), num("0.25"));
        assert!(
            c(pg, "numeric(4,2)", "123.4")
                .unwrap_err()
                .contains("overflow")
        );
        assert_eq!(c(pg, "numeric(4,2)", "12.345"), num("12.345"));
        assert_eq!(
            c(pg, "numeric", "123456789012345678901234567890"),
            num("123456789012345678901234567890")
        );
        assert!(c(pg, "numeric", "1,5").is_err());
        assert!(c(pg, "numeric", ".").is_err());
    }

    #[test]
    fn floats() {
        assert_eq!(c(DbEngine::Postgres, "real", "1.5"), num("1.5"));
        assert_eq!(c(DbEngine::Postgres, "real", "1e300"), num("1e300"));
        assert_eq!(
            c(DbEngine::Postgres, "double precision", "NaN"),
            text("NaN")
        );
        assert_eq!(
            c(DbEngine::Postgres, "double precision", "-inf"),
            text("-Infinity")
        );
        assert!(c(DbEngine::MySql, "double", "NaN").is_err());
        assert!(c(DbEngine::Sqlite, "REAL", "1,5").is_err());
        assert!(c(DbEngine::Sqlite, "REAL", "1e999").is_err());
    }

    #[test]
    fn booleans() {
        for t in ["true", "T", "yes", "Y", "1", "on"] {
            assert_eq!(
                c(DbEngine::Postgres, "boolean", t),
                Ok(SqlValue::Bool(true)),
                "{t}"
            );
        }
        for f in ["false", "F", "no", "n", "0", "OFF"] {
            assert_eq!(
                c(DbEngine::MySql, "tinyint(1)", f),
                Ok(SqlValue::Bool(false)),
                "{f}"
            );
        }
        assert!(c(DbEngine::Sqlite, "BOOLEAN", "maybe").is_err());
    }

    #[test]
    fn dates_and_times() {
        let pg = DbEngine::Postgres;
        assert_eq!(c(pg, "date", "2024-02-29"), text("2024-02-29"));
        assert_eq!(c(pg, "date", "2024/2/9"), text("2024-02-09"));
        assert_eq!(c(pg, "date", "20240105"), text("2024-01-05"));
        assert_eq!(c(pg, "date", "2024-01-05T00:00:00Z"), text("2024-01-05"));
        assert!(c(pg, "date", "2024-01-05 10:00").is_err());
        assert!(c(pg, "date", "2023-02-29").is_err());
        assert!(c(pg, "date", "05/04/2024").is_err());
        let day_first = CoerceOptions {
            date_order: DateOrder::DayFirst,
            ..CoerceOptions::default()
        };
        assert_eq!(
            coerce(pg, &TargetType::Date, Some("05/04/2024"), &day_first),
            text("2024-04-05")
        );
        let month_first = CoerceOptions {
            date_order: DateOrder::MonthFirst,
            ..CoerceOptions::default()
        };
        assert_eq!(
            coerce(pg, &TargetType::Date, Some("05.04.2024"), &month_first),
            text("2024-05-04")
        );
        assert_eq!(c(pg, "time without time zone", "9:05"), text("09:05:00"));
        assert_eq!(
            c(pg, "time without time zone", "23:59:59.123"),
            text("23:59:59.123")
        );
        assert!(c(pg, "time without time zone", "25:00").is_err());
        assert_eq!(
            c(
                pg,
                "timestamp without time zone",
                "2024-01-05T10:20:30.5+07:00"
            ),
            text("2024-01-05 10:20:30.5")
        );
        assert_eq!(
            c(pg, "timestamp with time zone", "2024-01-05T10:20:30Z"),
            text("2024-01-05 10:20:30+00:00")
        );
        assert_eq!(
            c(pg, "timestamp with time zone", "2024-01-05 10:20:30 -0530"),
            text("2024-01-05 10:20:30-05:30")
        );
        assert_eq!(
            c(DbEngine::MySql, "datetime", "2024-01-05"),
            text("2024-01-05 00:00:00")
        );
        assert_eq!(
            c(DbEngine::Sqlite, "DATETIME", "2024-01-05 10:20"),
            text("2024-01-05 10:20:00")
        );
        assert!(c(pg, "timestamp without time zone", "yesterday").is_err());
        assert!(c(pg, "timestamp without time zone", "2024-13-01 00:00").is_err());
    }

    #[test]
    fn uuid_json_text_enum() {
        let pg = DbEngine::Postgres;
        let u = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
        assert_eq!(
            c(pg, "uuid", u),
            text("6f9619ff-8b86-d011-b42d-00c04fc964ff")
        );
        assert_eq!(
            c(pg, "uuid", "{6f9619ff8b86d011b42d00c04fc964ff}"),
            text("6f9619ff-8b86-d011-b42d-00c04fc964ff")
        );
        assert!(c(pg, "uuid", "6f9619ff-8b86-d011-b42d").is_err());
        assert_eq!(
            c(pg, "jsonb", r#" {"a": [1, 2]} "#),
            text(r#"{"a": [1, 2]}"#)
        );
        assert!(
            c(pg, "jsonb", "{a:1}")
                .unwrap_err()
                .contains("invalid JSON")
        );
        assert_eq!(c(pg, "character varying(3)", "héé"), text("héé"));
        assert!(
            c(pg, "character varying(3)", "héééé")
                .unwrap_err()
                .contains("too long")
        );
        // SQLite does not enforce declared lengths.
        assert_eq!(c(DbEngine::Sqlite, "VARCHAR(2)", "abcdef"), text("abcdef"));
        assert_eq!(c(pg, "text", "  keep  "), text("  keep  "));
        assert!(c(pg, "text", "a\0b").unwrap_err().contains("NUL"));
        assert_eq!(
            c(DbEngine::MySql, "enum('small','large')", "LARGE"),
            text("large")
        );
        assert!(c(DbEngine::MySql, "enum('small','large')", "medium").is_err());
    }

    #[test]
    fn null_handling() {
        let ty = TargetType::Text { max_chars: None };
        let mut o = CoerceOptions::default();
        assert_eq!(
            coerce(DbEngine::Postgres, &ty, None, &o),
            Ok(SqlValue::Null)
        );
        assert_eq!(
            coerce(DbEngine::Postgres, &ty, Some(""), &o),
            Ok(SqlValue::Null)
        );
        o.empty_as_null = false;
        assert_eq!(coerce(DbEngine::Postgres, &ty, Some(""), &o), text(""));
        o.null_marker = Some("\\N".into());
        assert_eq!(
            coerce(DbEngine::Postgres, &ty, Some("\\N"), &o),
            Ok(SqlValue::Null)
        );
        assert_eq!(
            coerce(DbEngine::Postgres, &ty, Some("NULL"), &o),
            text("NULL")
        );
    }
}
