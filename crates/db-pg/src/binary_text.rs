//! PostgreSQL binary values rendered the way the server prints them.
//!
//! `tokio-postgres` always asks for binary results, so every type without a
//! dedicated column kind is turned back into text here. Export and inline edit
//! write that same text, so it has to be valid PostgreSQL input.
//!
//! Known differences from `value::text`: `money` has no currency symbol, `reg*`
//! types show the OID, and timestamps inside arrays and ranges use the grid's
//! own timestamp format.

use std::fmt::Write;

use db_core::storage::format_pg_timestamp;
use fallible_iterator::FallibleIterator;
use postgres_protocol::types as wire;
use postgres_types::{Kind, Type};

use crate::decoder::{decode_pg_date_binary, decode_pg_numeric_binary};

/// Types whose binary form already is the text.
pub(crate) fn is_plain_text(ty: &Type) -> bool {
    matches!(
        *ty,
        Type::TEXT
            | Type::VARCHAR
            | Type::BPCHAR
            | Type::NAME
            | Type::UNKNOWN
            | Type::JSON
            | Type::XML
    )
}

/// Append the text of `raw` to `out`. `None` for a type (or payload) this
/// module does not understand; `out` may then hold a partial value.
pub(crate) fn write_pg_text(ty: &Type, raw: &[u8], out: &mut String) -> Option<()> {
    if is_plain_text(ty) {
        out.push_str(std::str::from_utf8(raw).ok()?);
        return Some(());
    }
    match ty.kind() {
        Kind::Array(element) => return array(element, raw, out),
        Kind::Range(sub) => return range(sub, raw, out),
        Kind::Multirange(sub) => return multirange(sub, raw, out),
        Kind::Domain(base) => return write_pg_text(base, raw, out),
        Kind::Composite(fields) => {
            let types: Vec<&Type> = fields.iter().map(|f| f.type_()).collect();
            return composite(&types, raw, out);
        }
        Kind::Enum(_) => {
            out.push_str(std::str::from_utf8(raw).ok()?);
            return Some(());
        }
        _ => {}
    }
    match *ty {
        Type::BOOL => out.push(if *raw.first()? != 0 { 't' } else { 'f' }),
        Type::INT2 => write!(out, "{}", i16::from_be_bytes(raw.try_into().ok()?)).ok()?,
        Type::INT4 => write!(out, "{}", i32::from_be_bytes(raw.try_into().ok()?)).ok()?,
        Type::INT8 => write!(out, "{}", i64::from_be_bytes(raw.try_into().ok()?)).ok()?,
        Type::FLOAT4 => float(
            f64::from(f32::from_be_bytes(raw.try_into().ok()?)),
            true,
            out,
        ),
        Type::FLOAT8 => float(f64::from_be_bytes(raw.try_into().ok()?), false, out),
        Type::NUMERIC => decode_pg_numeric_binary(raw, out),
        Type::DATE => decode_pg_date_binary(raw, out),
        Type::TIMESTAMP => {
            format_pg_timestamp(i64::from_be_bytes(raw.try_into().ok()?), false, out)
        }
        Type::TIMESTAMPTZ => {
            format_pg_timestamp(i64::from_be_bytes(raw.try_into().ok()?), true, out)
        }
        Type::TIME => time_of_day(i64::from_be_bytes(raw.try_into().ok()?), out),
        Type::TIMETZ => {
            let (time, zone) = raw.split_at_checked(8)?;
            time_of_day(i64::from_be_bytes(time.try_into().ok()?), out);
            utc_offset(i32::from_be_bytes(zone.try_into().ok()?), out);
        }
        Type::INTERVAL => interval(raw, out)?,
        Type::UUID => {
            for (i, byte) in wire::uuid_from_sql(raw).ok()?.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    out.push('-');
                }
                write!(out, "{byte:02x}").ok()?;
            }
        }
        Type::JSONB => out.push_str(std::str::from_utf8(raw.strip_prefix(&[1])?).ok()?),
        Type::BYTEA => {
            out.push_str("\\x");
            for byte in raw {
                write!(out, "{byte:02x}").ok()?;
            }
        }
        Type::CHAR => match raw {
            [] => {}
            [byte] if byte.is_ascii() => out.push(char::from(*byte)),
            _ => return None,
        },
        Type::INET | Type::CIDR => {
            let net = wire::inet_from_sql(raw).ok()?;
            write!(out, "{}", net.addr()).ok()?;
            let host_bits = if net.addr().is_ipv4() { 32 } else { 128 };
            if *ty == Type::CIDR || net.netmask() != host_bits {
                write!(out, "/{}", net.netmask()).ok()?;
            }
        }
        Type::MACADDR | Type::MACADDR8 => {
            for (i, byte) in raw.iter().enumerate() {
                if i > 0 {
                    out.push(':');
                }
                write!(out, "{byte:02x}").ok()?;
            }
        }
        Type::MONEY => {
            let cents = i64::from_be_bytes(raw.try_into().ok()?);
            let abs = cents.unsigned_abs();
            let sign = if cents < 0 { "-" } else { "" };
            write!(out, "{sign}{}.{:02}", abs / 100, abs % 100).ok()?;
        }
        Type::BIT | Type::VARBIT => {
            let bits = wire::varbit_from_sql(raw).ok()?;
            for i in 0..bits.len() {
                let set = bits.bytes().get(i / 8)? & (0x80 >> (i % 8)) != 0;
                out.push(if set { '1' } else { '0' });
            }
        }
        Type::OID
        | Type::XID
        | Type::CID
        | Type::REGPROC
        | Type::REGPROCEDURE
        | Type::REGOPER
        | Type::REGOPERATOR
        | Type::REGCLASS
        | Type::REGTYPE
        | Type::REGROLE
        | Type::REGNAMESPACE
        | Type::REGCONFIG
        | Type::REGDICTIONARY => {
            write!(out, "{}", u32::from_be_bytes(raw.try_into().ok()?)).ok()?
        }
        Type::XID8 => write!(out, "{}", u64::from_be_bytes(raw.try_into().ok()?)).ok()?,
        Type::TID => {
            let (block, offset) = raw.split_at_checked(4)?;
            let block = u32::from_be_bytes(block.try_into().ok()?);
            let offset = u16::from_be_bytes(offset.try_into().ok()?);
            write!(out, "({block},{offset})").ok()?;
        }
        Type::PG_LSN => {
            let lsn = u64::from_be_bytes(raw.try_into().ok()?);
            write!(out, "{:X}/{:X}", lsn >> 32, lsn & 0xFFFF_FFFF).ok()?;
        }
        Type::POINT
        | Type::LSEG
        | Type::BOX
        | Type::LINE
        | Type::CIRCLE
        | Type::PATH
        | Type::POLYGON => geometry(ty, raw, out)?,
        Type::TS_VECTOR => tsvector(raw, out)?,
        Type::VOID => {}
        _ => return extension(ty.name(), raw, out),
    }
    Some(())
}

/// Common extension types, recognised by name (their OIDs vary per database).
fn extension(name: &str, raw: &[u8], out: &mut String) -> Option<()> {
    match name {
        "citext" => out.push_str(std::str::from_utf8(raw).ok()?),
        "ltree" | "lquery" | "ltxtquery" => {
            out.push_str(std::str::from_utf8(raw.strip_prefix(&[1])?).ok()?)
        }
        "hstore" => {
            let mut pairs = wire::hstore_from_sql(raw).ok()?;
            let mut first = true;
            while let Some((key, value)) = pairs.next().ok()? {
                if !first {
                    out.push_str(", ");
                }
                first = false;
                quote_backslash(key, out);
                out.push_str("=>");
                match value {
                    Some(value) => quote_backslash(value, out),
                    None => out.push_str("NULL"),
                }
            }
        }
        // pgvector: u16 dimensions, u16 unused, then f32 elements.
        "vector" => {
            let (header, elements) = raw.split_at_checked(4)?;
            let dims = usize::from(u16::from_be_bytes(header[..2].try_into().ok()?));
            if elements.len() != dims * 4 {
                return None;
            }
            out.push('[');
            for (i, chunk) in elements.as_chunks::<4>().0.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                float(f64::from(f32::from_be_bytes(*chunk)), true, out);
            }
            out.push(']');
        }
        _ => return None,
    }
    Some(())
}

fn text_of(ty: &Type, raw: &[u8]) -> Option<String> {
    let mut text = String::new();
    write_pg_text(ty, raw, &mut text)?;
    Some(text)
}

/// Shortest round-trip form, with PostgreSQL's spelling of special values and
/// exponents.
fn float(value: f64, single: bool, out: &mut String) {
    if value.is_nan() {
        out.push_str("NaN");
    } else if value.is_infinite() {
        out.push_str(if value > 0.0 { "Infinity" } else { "-Infinity" });
    } else {
        let magnitude = value.abs();
        let large = if single { 1e6 } else { 1e15 };
        if magnitude != 0.0 && (magnitude >= large || magnitude < 1e-4) {
            let scientific = if single {
                format!("{:e}", value as f32)
            } else {
                format!("{value:e}")
            };
            let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
            let exponent: i32 = exponent.parse().unwrap_or(0);
            let sign = if exponent < 0 { '-' } else { '+' };
            let _ = write!(out, "{mantissa}e{sign}{:02}", exponent.abs());
        } else if single {
            let _ = write!(out, "{}", value as f32);
        } else {
            let _ = write!(out, "{value}");
        }
    }
}

fn clock(micros: u64, out: &mut String) {
    let seconds = micros / 1_000_000;
    let _ = write!(
        out,
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    let fraction = micros % 1_000_000;
    if fraction != 0 {
        let digits = format!("{fraction:06}");
        out.push('.');
        out.push_str(digits.trim_end_matches('0'));
    }
}

fn time_of_day(micros: i64, out: &mut String) {
    clock(micros.unsigned_abs(), out);
}

/// `timetz` stores the zone as seconds *west* of UTC.
fn utc_offset(seconds_west: i32, out: &mut String) {
    let sign = if seconds_west <= 0 { '+' } else { '-' };
    let abs = seconds_west.unsigned_abs();
    let _ = write!(out, "{sign}{:02}", abs / 3600);
    if !abs.is_multiple_of(3600) {
        let _ = write!(out, ":{:02}", abs / 60 % 60);
        if !abs.is_multiple_of(60) {
            let _ = write!(out, ":{:02}", abs % 60);
        }
    }
}

/// `IntervalStyle = postgres`, the server default.
fn interval(raw: &[u8], out: &mut String) -> Option<()> {
    let micros = i64::from_be_bytes(raw.get(0..8)?.try_into().ok()?);
    let days = i32::from_be_bytes(raw.get(8..12)?.try_into().ok()?);
    let months = i32::from_be_bytes(raw.get(12..16)?.try_into().ok()?);
    match (micros, days, months) {
        (i64::MAX, i32::MAX, i32::MAX) => {
            out.push_str("infinity");
            return Some(());
        }
        (i64::MIN, i32::MIN, i32::MIN) => {
            out.push_str("-infinity");
            return Some(());
        }
        _ => {}
    }
    let mut empty = true;
    let mut after_negative = false;
    for (value, unit) in [(months / 12, "year"), (months % 12, "mon"), (days, "day")] {
        if value == 0 {
            continue;
        }
        let space = if empty { "" } else { " " };
        let plus = if after_negative && value > 0 { "+" } else { "" };
        let plural = if value == 1 { "" } else { "s" };
        let _ = write!(out, "{space}{plus}{value} {unit}{plural}");
        after_negative = value < 0;
        empty = false;
    }
    if empty || micros != 0 {
        if !empty {
            out.push(' ');
        }
        if micros < 0 {
            out.push('-');
        } else if after_negative {
            out.push('+');
        }
        clock(micros.unsigned_abs(), out);
    }
    Some(())
}

/// Array elements are quoted when they could be misread, escaped with `\`.
fn array_element(value: &str, delimiter: char, out: &mut String) {
    let needs_quotes = value.is_empty()
        || value.eq_ignore_ascii_case("null")
        || value
            .chars()
            .any(|c| c.is_whitespace() || c == delimiter || matches!(c, '{' | '}' | '"' | '\\'));
    if needs_quotes {
        quote_backslash(value, out);
    } else {
        out.push_str(value);
    }
}

fn quote_backslash(value: &str, out: &mut String) {
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
}

/// Fields of records and bounds of ranges escape by doubling.
fn record_field(value: &str, out: &mut String) {
    let needs_quotes = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | '"' | '\\'));
    if !needs_quotes {
        out.push_str(value);
        return;
    }
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('"');
}

fn array(element: &Type, raw: &[u8], out: &mut String) -> Option<()> {
    let array = wire::array_from_sql(raw).ok()?;
    let dims: Vec<wire::ArrayDimension> = array.dimensions().collect().ok()?;
    let values: Vec<Option<&[u8]>> = array.values().collect().ok()?;
    if dims.is_empty() || values.is_empty() {
        out.push_str("{}");
        return Some(());
    }
    if dims.iter().any(|d| d.lower_bound != 1) {
        for d in &dims {
            let upper = d.lower_bound + d.len - 1;
            let _ = write!(out, "[{}:{upper}]", d.lower_bound);
        }
        out.push('=');
    }
    let delimiter = if *element == Type::BOX { ';' } else { ',' };
    array_level(element, delimiter, &dims, &mut values.into_iter(), out)
}

fn array_level<'a>(
    element: &Type,
    delimiter: char,
    dims: &[wire::ArrayDimension],
    values: &mut impl Iterator<Item = Option<&'a [u8]>>,
    out: &mut String,
) -> Option<()> {
    let (dim, inner) = dims.split_first()?;
    out.push('{');
    for i in 0..dim.len {
        if i > 0 {
            out.push(delimiter);
        }
        if inner.is_empty() {
            match values.next()? {
                Some(raw) => array_element(&text_of(element, raw)?, delimiter, out),
                None => out.push_str("NULL"),
            }
        } else {
            array_level(element, delimiter, inner, values, out)?;
        }
    }
    out.push('}');
    Some(())
}

fn range(sub: &Type, raw: &[u8], out: &mut String) -> Option<()> {
    let (lower, upper) = match wire::range_from_sql(raw).ok()? {
        wire::Range::Empty => {
            out.push_str("empty");
            return Some(());
        }
        wire::Range::Nonempty(lower, upper) => (lower, upper),
    };
    let bound = |value: Option<&[u8]>, out: &mut String| -> Option<()> {
        if let Some(raw) = value {
            record_field(&text_of(sub, raw)?, out);
        }
        Some(())
    };
    match lower {
        wire::RangeBound::Inclusive(v) => {
            out.push('[');
            bound(v, out)?;
        }
        wire::RangeBound::Exclusive(v) => {
            out.push('(');
            bound(v, out)?;
        }
        wire::RangeBound::Unbounded => out.push('('),
    }
    out.push(',');
    match upper {
        wire::RangeBound::Inclusive(v) => {
            bound(v, out)?;
            out.push(']');
        }
        wire::RangeBound::Exclusive(v) => {
            bound(v, out)?;
            out.push(')');
        }
        wire::RangeBound::Unbounded => out.push(')'),
    }
    Some(())
}

/// Read a big-endian `i32` and advance.
fn take_i32(raw: &mut &[u8]) -> Option<i32> {
    let (head, tail) = raw.split_at_checked(4)?;
    *raw = tail;
    Some(i32::from_be_bytes(head.try_into().ok()?))
}

/// Read a length-prefixed value (`-1` is NULL).
fn take_value<'a>(raw: &mut &'a [u8]) -> Option<Option<&'a [u8]>> {
    let len = take_i32(raw)?;
    let Ok(len) = usize::try_from(len) else {
        return Some(None);
    };
    let (value, tail) = raw.split_at_checked(len)?;
    *raw = tail;
    Some(Some(value))
}

fn multirange(sub: &Type, mut raw: &[u8], out: &mut String) -> Option<()> {
    let count = take_i32(&mut raw)?;
    out.push('{');
    for i in 0..count {
        if i > 0 {
            out.push(',');
        }
        range(sub, take_value(&mut raw)??, out)?;
    }
    out.push('}');
    Some(())
}

fn composite(fields: &[&Type], mut raw: &[u8], out: &mut String) -> Option<()> {
    let count = usize::try_from(take_i32(&mut raw)?).ok()?;
    if count != fields.len() {
        return None;
    }
    out.push('(');
    for (i, ty) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _oid = take_i32(&mut raw)?;
        if let Some(value) = take_value(&mut raw)? {
            record_field(&text_of(ty, value)?, out);
        }
    }
    out.push(')');
    Some(())
}

fn geometry(ty: &Type, mut raw: &[u8], out: &mut String) -> Option<()> {
    fn number(raw: &mut &[u8]) -> Option<f64> {
        let (head, tail) = raw.split_at_checked(8)?;
        *raw = tail;
        Some(f64::from_be_bytes(head.try_into().ok()?))
    }
    fn point(raw: &mut &[u8], out: &mut String) -> Option<()> {
        out.push('(');
        float(number(raw)?, false, out);
        out.push(',');
        float(number(raw)?, false, out);
        out.push(')');
        Some(())
    }
    fn points(raw: &mut &[u8], count: i32, out: &mut String) -> Option<()> {
        for i in 0..count {
            if i > 0 {
                out.push(',');
            }
            point(raw, out)?;
        }
        Some(())
    }
    match *ty {
        Type::POINT => point(&mut raw, out)?,
        Type::BOX => points(&mut raw, 2, out)?,
        Type::LSEG => {
            out.push('[');
            points(&mut raw, 2, out)?;
            out.push(']');
        }
        Type::LINE => {
            out.push('{');
            for i in 0..3 {
                if i > 0 {
                    out.push(',');
                }
                float(number(&mut raw)?, false, out);
            }
            out.push('}');
        }
        Type::CIRCLE => {
            out.push('<');
            point(&mut raw, out)?;
            out.push(',');
            float(number(&mut raw)?, false, out);
            out.push('>');
        }
        Type::PATH => {
            let (closed, tail) = raw.split_first()?;
            raw = tail;
            let count = take_i32(&mut raw)?;
            out.push(if *closed != 0 { '(' } else { '[' });
            points(&mut raw, count, out)?;
            out.push(if *closed != 0 { ')' } else { ']' });
        }
        Type::POLYGON => {
            let count = take_i32(&mut raw)?;
            out.push('(');
            points(&mut raw, count, out)?;
            out.push(')');
        }
        _ => return None,
    }
    raw.is_empty().then_some(())
}

fn tsvector(mut raw: &[u8], out: &mut String) -> Option<()> {
    let count = take_i32(&mut raw)?;
    for i in 0..count {
        if i > 0 {
            out.push(' ');
        }
        let end = raw.iter().position(|&b| b == 0)?;
        let lexeme = std::str::from_utf8(&raw[..end]).ok()?;
        raw = &raw[end + 1..];
        out.push('\'');
        for c in lexeme.chars() {
            if matches!(c, '\'' | '\\') {
                out.push(c);
            }
            out.push(c);
        }
        out.push('\'');
        let (head, tail) = raw.split_at_checked(2)?;
        raw = tail;
        let positions = u16::from_be_bytes(head.try_into().ok()?);
        for p in 0..positions {
            let (head, tail) = raw.split_at_checked(2)?;
            raw = tail;
            let entry = u16::from_be_bytes(head.try_into().ok()?);
            out.push(if p == 0 { ':' } else { ',' });
            let _ = write!(out, "{}", entry & 0x3FFF);
            match entry >> 14 {
                3 => out.push('A'),
                2 => out.push('B'),
                1 => out.push('C'),
                _ => {}
            }
        }
    }
    Some(())
}
