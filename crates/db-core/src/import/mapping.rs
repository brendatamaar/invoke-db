//! Source → target column mapping: auto-map, validation, and compilation
//! into a ready-to-run plan.

use crate::driver::DbEngine;
use crate::schema::ColumnInfo;

use super::sql::insert_prefix;
use super::types::{CoerceOptions, SqlValue, TargetType, coerce};

/// Where a target column's value comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ValueSource {
    /// Source column by index into the source column list.
    Column(usize),
    /// The same text for every row (coerced like a source cell).
    Constant(String),
    /// SQL NULL for every row.
    Null,
    /// Omit the column from the `INSERT` so the server applies its default
    /// (or NULL / auto-increment / identity).
    Default,
}

/// Mapping for one target column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMapping {
    pub target: String,
    pub source: ValueSource,
}

/// Lowercase, keep only alphanumerics: `"Order ID"`, `order_id`, `ORDER-ID`
/// all normalise to `orderid`.
pub fn normalize_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Build one mapping per target column: exact (case-insensitive) name match
/// first, then normalised-name match; each source column is used at most
/// once. Unmatched target columns get [`ValueSource::Default`].
pub fn auto_map(source_columns: &[String], target_columns: &[ColumnInfo]) -> Vec<ColumnMapping> {
    let mut used = vec![false; source_columns.len()];
    let mut out: Vec<ColumnMapping> = target_columns
        .iter()
        .map(|c| ColumnMapping {
            target: c.name.clone(),
            source: ValueSource::Default,
        })
        .collect();
    fn exact(s: &str, t: &str) -> bool {
        s.trim().eq_ignore_ascii_case(t)
    }
    fn normalized(s: &str, t: &str) -> bool {
        let n = normalize_name(s);
        !n.is_empty() && n == normalize_name(t)
    }
    let passes: [fn(&str, &str) -> bool; 2] = [exact, normalized];
    for pass in passes {
        for m in out.iter_mut() {
            if m.source != ValueSource::Default {
                continue;
            }
            if let Some(i) = source_columns
                .iter()
                .enumerate()
                .position(|(i, s)| !used[i] && pass(s, &m.target))
            {
                used[i] = true;
                m.source = ValueSource::Column(i);
            }
        }
    }
    out
}

/// Severity of a mapping problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IssueLevel {
    /// Blocks the import.
    Error,
    /// Shown, but the import may run.
    Warning,
}

/// A mapping problem found before any row is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingIssue {
    pub level: IssueLevel,
    /// Target column, when the issue is about one.
    pub column: Option<String>,
    pub message: String,
}

impl MappingIssue {
    fn error(column: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            level: IssueLevel::Error,
            column: column.map(str::to_string),
            message: message.into(),
        }
    }

    fn warning(column: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            level: IssueLevel::Warning,
            column: column.map(str::to_string),
            message: message.into(),
        }
    }
}

/// One inserted column of a compiled plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledColumn {
    pub name: String,
    pub ty: TargetType,
    pub source: CompiledSource,
}

/// Resolved per-row value source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledSource {
    Column(usize),
    /// Pre-coerced constant (or NULL).
    Fixed(SqlValue),
}

/// Validated mapping ready for the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledMapping {
    pub columns: Vec<CompiledColumn>,
    pub insert_prefix: String,
    pub warnings: Vec<MappingIssue>,
}

/// Validate `mapping` against the target table and source columns.
///
/// Errors: unknown / duplicate target columns, a source index out of range,
/// a NOT NULL column without default that is unmapped (or mapped to NULL),
/// a constant that fails type validation, an identifier that cannot be
/// quoted, and a mapping that inserts nothing.
///
/// A NOT NULL integer primary key without default is only a warning: it is
/// usually `AUTO_INCREMENT`, an identity column or SQLite's rowid alias.
pub fn validate_mapping(
    engine: DbEngine,
    target_columns: &[ColumnInfo],
    source_columns: &[String],
    mapping: &[ColumnMapping],
    opts: &CoerceOptions,
) -> Vec<MappingIssue> {
    let mut issues = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for m in mapping {
        if seen.contains(&m.target.as_str()) {
            issues.push(MappingIssue::error(
                Some(&m.target),
                "target column is mapped twice",
            ));
        }
        seen.push(&m.target);
        if !target_columns.iter().any(|c| c.name == m.target) {
            issues.push(MappingIssue::error(
                Some(&m.target),
                "column does not exist in the target table",
            ));
        }
    }

    let mut mapped_any = false;
    for col in target_columns {
        let source = mapping
            .iter()
            .find(|m| m.target == col.name)
            .map_or(&ValueSource::Default, |m| &m.source);
        let ty = TargetType::parse(engine, &col.data_type);
        let required = !col.nullable && col.default_expr.is_none();
        let name = Some(col.name.as_str());
        match source {
            ValueSource::Column(i) => {
                mapped_any = true;
                if *i >= source_columns.len() {
                    issues.push(MappingIssue::error(name, "source column no longer exists"));
                }
            }
            ValueSource::Constant(text) => {
                mapped_any = true;
                match coerce(engine, &ty, Some(text), opts) {
                    Err(e) => {
                        issues.push(MappingIssue::error(name, format!("constant {text:?}: {e}")))
                    }
                    Ok(SqlValue::Null) if !col.nullable => issues.push(MappingIssue::error(
                        name,
                        "constant is NULL but the column is NOT NULL",
                    )),
                    Ok(_) => {}
                }
            }
            ValueSource::Null => {
                mapped_any = true;
                if !col.nullable {
                    issues.push(MappingIssue::error(name, "column is NOT NULL"));
                }
            }
            ValueSource::Default if required => {
                if col.is_primary_key && ty.is_integer() {
                    issues.push(MappingIssue::warning(
                        name,
                        "not mapped; assumed to be auto-generated (auto-increment / identity)",
                    ));
                } else {
                    issues.push(MappingIssue::error(
                        name,
                        "NOT NULL column without a default must be mapped",
                    ));
                }
            }
            ValueSource::Default => {}
        }
    }
    if !mapped_any {
        issues.push(MappingIssue::error(None, "no column is mapped"));
    }
    issues
}

/// Validate and compile. On error returns every issue (errors and warnings).
pub fn compile_mapping(
    engine: DbEngine,
    schema: Option<&str>,
    table: &str,
    target_columns: &[ColumnInfo],
    source_columns: &[String],
    mapping: &[ColumnMapping],
    opts: &CoerceOptions,
) -> Result<CompiledMapping, Vec<MappingIssue>> {
    let mut issues = validate_mapping(engine, target_columns, source_columns, mapping, opts);
    if issues.iter().any(|i| i.level == IssueLevel::Error) {
        return Err(issues);
    }
    let mut columns = Vec::new();
    for col in target_columns {
        let Some(m) = mapping.iter().find(|m| m.target == col.name) else {
            continue;
        };
        let ty = TargetType::parse(engine, &col.data_type);
        let source = match &m.source {
            ValueSource::Default => continue,
            ValueSource::Column(i) => CompiledSource::Column(*i),
            ValueSource::Null => CompiledSource::Fixed(SqlValue::Null),
            ValueSource::Constant(text) => CompiledSource::Fixed(
                coerce(engine, &ty, Some(text), opts).unwrap_or(SqlValue::Null),
            ),
        };
        columns.push(CompiledColumn {
            name: col.name.clone(),
            ty,
            source,
        });
    }
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    let insert_prefix = match insert_prefix(engine, schema, table, &names) {
        Ok(p) => p,
        Err(e) => {
            issues.push(MappingIssue::error(None, e));
            return Err(issues);
        }
    };
    Ok(CompiledMapping {
        columns,
        insert_prefix,
        warnings: issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn target() -> Vec<ColumnInfo> {
        vec![
            col("id", "integer", false, None, true),
            col("order_id", "integer", false, None, false),
            col("Customer Name", "text", true, None, false),
            col("status", "text", false, Some("'new'"), false),
            col("amount", "numeric(6,2)", true, None, false),
        ]
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn auto_map_exact_then_normalized_each_source_once() {
        let src = s(&["ORDER-ID", "customer_name", "Amount", "order_id", "unused"]);
        let m = auto_map(&src, &target());
        let get = |t: &str| m.iter().find(|x| x.target == t).unwrap().source.clone();
        // Exact (case-insensitive) beats normalised.
        assert_eq!(get("order_id"), ValueSource::Column(3));
        assert_eq!(get("Customer Name"), ValueSource::Column(1));
        assert_eq!(get("amount"), ValueSource::Column(2));
        assert_eq!(get("id"), ValueSource::Default);
        assert_eq!(get("status"), ValueSource::Default);
        assert_eq!(normalize_name("Ünïcode Name_1"), "ünïcodename1");
    }

    #[test]
    fn validation_required_columns_and_pk_warning() {
        let src = s(&["order_id"]);
        let mut m = auto_map(&src, &target());
        let issues = validate_mapping(
            DbEngine::Postgres,
            &target(),
            &src,
            &m,
            &CoerceOptions::default(),
        );
        assert!(
            issues.iter().all(|i| i.level == IssueLevel::Warning),
            "{issues:?}"
        );
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].column.as_deref(), Some("id"));

        // Unmapping a required non-PK column is an error.
        m.iter_mut()
            .find(|x| x.target == "order_id")
            .unwrap()
            .source = ValueSource::Default;
        let issues = validate_mapping(
            DbEngine::Postgres,
            &target(),
            &src,
            &m,
            &CoerceOptions::default(),
        );
        assert!(
            issues
                .iter()
                .any(|i| i.level == IssueLevel::Error && i.column.as_deref() == Some("order_id"))
        );
        assert!(
            issues
                .iter()
                .any(|i| i.column.is_none() && i.message.contains("no column"))
        );

        // NULL into NOT NULL, bad constant, out-of-range source.
        m.iter_mut()
            .find(|x| x.target == "order_id")
            .unwrap()
            .source = ValueSource::Null;
        m.iter_mut().find(|x| x.target == "amount").unwrap().source =
            ValueSource::Constant("99999".into());
        m.iter_mut()
            .find(|x| x.target == "Customer Name")
            .unwrap()
            .source = ValueSource::Column(7);
        let issues = validate_mapping(
            DbEngine::Postgres,
            &target(),
            &src,
            &m,
            &CoerceOptions::default(),
        );
        let errs: Vec<_> = issues
            .iter()
            .filter(|i| i.level == IssueLevel::Error)
            .collect();
        assert_eq!(errs.len(), 3, "{errs:?}");
    }

    #[test]
    fn unknown_and_duplicate_targets() {
        let m = vec![
            ColumnMapping {
                target: "nope".into(),
                source: ValueSource::Column(0),
            },
            ColumnMapping {
                target: "order_id".into(),
                source: ValueSource::Column(0),
            },
            ColumnMapping {
                target: "order_id".into(),
                source: ValueSource::Column(0),
            },
        ];
        let issues = validate_mapping(
            DbEngine::MySql,
            &target(),
            &s(&["a"]),
            &m,
            &CoerceOptions::default(),
        );
        assert!(issues.iter().any(|i| i.message.contains("does not exist")));
        assert!(issues.iter().any(|i| i.message.contains("twice")));
    }

    #[test]
    fn compile_orders_columns_and_omits_defaults() {
        let src = s(&["amount", "order_id"]);
        let mut m = auto_map(&src, &target());
        m.iter_mut().find(|x| x.target == "status").unwrap().source =
            ValueSource::Constant("paid".into());
        let c = compile_mapping(
            DbEngine::Postgres,
            Some("public"),
            "orders",
            &target(),
            &src,
            &m,
            &CoerceOptions::default(),
        )
        .unwrap();
        let names: Vec<_> = c.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["order_id", "status", "amount"]);
        assert_eq!(c.columns[0].source, CompiledSource::Column(1));
        assert_eq!(
            c.columns[1].source,
            CompiledSource::Fixed(SqlValue::Text("paid".into()))
        );
        assert_eq!(
            c.insert_prefix,
            r#"INSERT INTO "public"."orders" ("order_id", "status", "amount") VALUES "#
        );
        assert_eq!(c.warnings.len(), 1);
    }
}
