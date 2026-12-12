//! Endpoint Schema Drift Detective (FST-008): compares a table's Delta log
//! schema with what the SQL analytics endpoint reports, and explains each
//! difference without claiming a cause it cannot see.

use chrono::{DateTime, Utc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeltaColumn {
    pub name: String,
    /// Delta type string: `long`, `string`, `decimal(18,2)`, `struct<…>`, …
    pub data_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeltaSchema {
    pub table: String,
    pub version: u64,
    pub committed_at: DateTime<Utc>,
    pub columns: Vec<DeltaColumn>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlColumn {
    pub name: String,
    /// SQL type as INFORMATION_SCHEMA renders it, with length/precision:
    /// `bigint`, `varchar(8000)`, `decimal(18,2)`, `datetime2(6)`.
    pub data_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlSchema {
    pub schema: String,
    pub table: String,
    pub observed_at: DateTime<Utc>,
    /// When the endpoint last changed this table's definition
    /// (`sys.tables.modify_date`), when the read returned it. The metadata
    /// sync alters the table when it picks up a Delta schema change, so a
    /// Delta commit newer than this is one the endpoint may not have synced.
    pub table_modified_at: Option<DateTime<Utc>>,
    /// Who ran the metadata query (display only).
    pub identity: Option<String>,
    pub columns: Vec<SqlColumn>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnVerdict {
    Match,
    MissingInSql,
    MissingInDelta,
    TypeDiffers,
    CasingDiffers,
    /// Delta type the SQL endpoint does not surface (struct/array/map/…).
    UnsupportedType,
    /// Live data: the SQL analytics endpoint's columns have not been read.
    EndpointNotRead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnRow {
    pub delta: Option<DeltaColumn>,
    pub sql: Option<SqlColumn>,
    pub verdict: ColumnVerdict,
    /// What the endpoint should report for the Delta type, when known.
    pub expected_sql_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    TableMissingInSql,
    TableMissingInDelta,
    ColumnMissingInSql {
        column: String,
    },
    ColumnMissingInDelta {
        column: String,
    },
    TypeDiffers {
        column: String,
        delta_type: String,
        sql_type: String,
        expected_sql_type: String,
    },
    CasingDiffers {
        delta_name: String,
        sql_name: String,
    },
    UnsupportedType {
        column: String,
        delta_type: String,
    },
    /// Candidate only: raised when something is missing in SQL AND the Delta
    /// commit is newer than the SQL side's time: the endpoint's last change
    /// to the table when known (`table_changed`), else the SQL observation.
    /// Never raised from list differences alone.
    PossibleSyncDelay {
        delta_committed_at: DateTime<Utc>,
        sql_observed_at: DateTime<Utc>,
        table_changed: bool,
    },
    NoDifferences,
    /// Live data: only the Delta side was read; the SQL analytics
    /// endpoint's columns are not compared yet.
    EndpointNotRead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriftReport {
    pub table: String,
    pub rows: Vec<ColumnRow>,
    pub findings: Vec<Finding>,
    pub delta_version: Option<u64>,
    pub delta_committed_at: Option<DateTime<Utc>>,
    pub sql_observed_at: Option<DateTime<Utc>>,
    pub identity: Option<String>,
    pub rules_version: &'static str,
}

pub const RULES_VERSION: &str = "fabric-drift-1";

/// A follow-up the drift report itself calls for, naming the columns
/// involved. Derived from the findings, so a clean table gets none and a
/// sync step appears only when a sync delay is a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextStep {
    /// The Delta commit is newer than the endpoint read: wait, then rerun.
    WaitForSync,
    /// Columns (or, when empty, the whole table) the endpoint does not show.
    CheckPermissions { columns: Vec<String> },
    /// Columns whose types differ or are not exposed by the endpoint.
    CheckTypes { columns: Vec<String> },
    /// SQL-side names whose letter case differs from Delta.
    CheckCasing { columns: Vec<String> },
    /// Something is missing on one side: refresh the endpoint if it persists.
    RefreshEndpoint,
}

impl DriftReport {
    /// Columns that really differ: Unsupported types are expected and do not
    /// count. A table missing on one side counts at least once.
    pub fn difference_count(&self) -> usize {
        let rows = self
            .rows
            .iter()
            .filter(|r| {
                !matches!(
                    r.verdict,
                    ColumnVerdict::Match
                        | ColumnVerdict::UnsupportedType
                        | ColumnVerdict::EndpointNotRead
                )
            })
            .count();
        let table_missing = self
            .findings
            .iter()
            .any(|f| matches!(f, Finding::TableMissingInSql | Finding::TableMissingInDelta));
        if table_missing { rows.max(1) } else { rows }
    }

    /// What to check next, in the order worth doing it.
    pub fn next_steps(&self) -> Vec<NextStep> {
        let mut sync = false;
        let mut table_hidden = false;
        let mut missing_any = false;
        let mut hidden = Vec::new();
        let mut types = Vec::new();
        let mut casing = Vec::new();
        for f in &self.findings {
            match f {
                Finding::TableMissingInSql => {
                    table_hidden = true;
                    missing_any = true;
                }
                Finding::TableMissingInDelta | Finding::ColumnMissingInDelta { .. } => {
                    missing_any = true;
                }
                Finding::ColumnMissingInSql { column } => {
                    hidden.push(column.clone());
                    missing_any = true;
                }
                Finding::TypeDiffers { column, .. } | Finding::UnsupportedType { column, .. } => {
                    types.push(column.clone())
                }
                Finding::CasingDiffers { sql_name, .. } => casing.push(sql_name.clone()),
                Finding::PossibleSyncDelay { .. } => sync = true,
                Finding::NoDifferences | Finding::EndpointNotRead => {}
            }
        }
        let mut steps = Vec::new();
        if sync {
            steps.push(NextStep::WaitForSync);
        }
        if table_hidden {
            steps.push(NextStep::CheckPermissions { columns: vec![] });
        } else if !hidden.is_empty() {
            steps.push(NextStep::CheckPermissions { columns: hidden });
        }
        if !types.is_empty() {
            steps.push(NextStep::CheckTypes { columns: types });
        }
        if !casing.is_empty() {
            steps.push(NextStep::CheckCasing { columns: casing });
        }
        if missing_any {
            steps.push(NextStep::RefreshEndpoint);
        }
        steps
    }
}

/// The type the SQL analytics endpoint exposes for a Delta primitive, per the
/// documented Delta→T-SQL mapping (long→bigint, integer→int, short→smallint,
/// byte→smallint, string→varchar(8000), boolean→bit, double→float,
/// float→real, date→date, timestamp/timestamp_ntz→datetime2(6),
/// decimal(p,s)→decimal(p,s), binary→varbinary(8000)). `None` for
/// struct/array/map/variant/void and anything unrecognized.
pub fn expected_sql_type(delta_type: &str) -> Option<String> {
    let t: String = delta_type
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let mapped = match t.as_str() {
        "long" | "bigint" => "bigint",
        "integer" | "int" => "int",
        "short" | "smallint" | "byte" | "tinyint" => "smallint",
        "string" => "varchar(8000)",
        "boolean" => "bit",
        "double" => "float",
        "float" | "real" => "real",
        "date" => "date",
        "timestamp" | "timestamp_ntz" => "datetime2(6)",
        "binary" => "varbinary(8000)",
        _ => {
            let (p, s) = parse_decimal(&t)?;
            return Some(format!("decimal({p},{s})"));
        }
    };
    Some(mapped.to_string())
}

/// `decimal(p,s)` (already lowercased, no whitespace) → `(p, s)`.
fn parse_decimal(t: &str) -> Option<(u32, u32)> {
    let args = t.strip_prefix("decimal(")?.strip_suffix(')')?;
    let (p, s) = args.split_once(',')?;
    Some((p.parse().ok()?, s.parse().ok()?))
}

/// Struct/array/map/variant/void: types the SQL endpoint does not surface.
fn is_unsupported_delta_type(delta_type: &str) -> bool {
    let t = delta_type.trim().to_ascii_lowercase();
    ["struct", "array", "map", "variant", "void"]
        .iter()
        .any(|family| {
            t.strip_prefix(family)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('<'))
        })
}

/// Lowercased, whitespace-free `(family, args)`; `numeric` folds to `decimal`.
fn split_sql_type(t: &str) -> (String, Option<String>) {
    let t: String = t
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let (family, args) = match t.split_once('(') {
        Some((f, rest)) => (f.to_string(), Some(rest.trim_end_matches(')').to_string())),
        None => (t, None),
    };
    let family = if family == "numeric" {
        "decimal".to_string()
    } else {
        family
    };
    (family, args)
}

fn render_delta_type(ty: &serde_json::Value) -> Result<String, String> {
    if let Some(s) = ty.as_str() {
        return Ok(s.to_string());
    }
    let kind = ty
        .get("type")
        .and_then(|k| k.as_str())
        .ok_or("nested type without a type tag")?;
    let child = |key: &str| {
        ty.get(key)
            .ok_or_else(|| format!("{kind} type has no {key}"))
            .and_then(render_delta_type)
    };
    match kind {
        "struct" => {
            let fields = ty
                .get("fields")
                .and_then(|f| f.as_array())
                .ok_or("struct type has no fields")?;
            let inner = fields
                .iter()
                .map(|f| {
                    let name = f
                        .get("name")
                        .and_then(|n| n.as_str())
                        .ok_or("struct field without a name")?;
                    let t = f.get("type").ok_or("struct field without a type")?;
                    Ok(format!("{name}:{}", render_delta_type(t)?))
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("struct<{}>", inner.join(",")))
        }
        "array" => Ok(format!("array<{}>", child("elementType")?)),
        "map" => Ok(format!(
            "map<{},{}>",
            child("keyType")?,
            child("valueType")?
        )),
        other => Err(format!("unknown nested type {other}")),
    }
}

/// Case/space-insensitive equality; `varchar(n)` vs `varchar(m)` and
/// `datetime2(p)` vs `datetime2(q)` count as equivalent families (length and
/// fractional precision differences are not drift); decimal precision/scale
/// must match exactly.
pub fn sql_types_equivalent(expected: &str, actual: &str) -> bool {
    let (ef, ea) = split_sql_type(expected);
    let (af, aa) = split_sql_type(actual);
    if ef != af {
        return false;
    }
    match ef.as_str() {
        "varchar" | "varbinary" | "datetime2" => true,
        _ => ea == aa,
    }
}

/// Columns from a Delta `metaData.schemaString` (`{"type":"struct","fields":[{name,type,…}]}`).
/// Nested types render back as compact strings (`struct<…>`, `array<…>`, `map<…>`).
pub fn parse_delta_schema_string(schema_json: &str) -> Result<Vec<DeltaColumn>, String> {
    let value: serde_json::Value =
        serde_json::from_str(schema_json).map_err(|e| format!("schemaString is not JSON: {e}"))?;
    if value.get("type").and_then(|t| t.as_str()) != Some("struct") {
        return Err("schemaString is not a struct type".into());
    }
    let fields = value
        .get("fields")
        .and_then(|f| f.as_array())
        .ok_or("schemaString has no fields array")?;
    fields
        .iter()
        .map(|field| {
            let name = field
                .get("name")
                .and_then(|n| n.as_str())
                .ok_or("field without a name")?;
            let ty = field
                .get("type")
                .ok_or_else(|| format!("field {name} has no type"))?;
            Ok(DeltaColumn {
                name: name.to_string(),
                data_type: render_delta_type(ty)?,
            })
        })
        .collect()
}

/// Row order: Delta column order, then SQL-only columns in SQL order.
/// Columns pair by exact name first, then case-insensitively (CasingDiffers).
/// Findings are in row order, followed by PossibleSyncDelay when it applies;
/// `NoDifferences` only when every row is Match.
pub fn compare(delta: Option<&DeltaSchema>, sql: Option<&SqlSchema>) -> DriftReport {
    let delta_cols: &[DeltaColumn] = delta.map_or(&[], |d| &d.columns);
    let sql_cols: &[SqlColumn] = sql.map_or(&[], |s| &s.columns);

    // Pair Delta index → SQL index: exact names first, then case-insensitive.
    let mut pair: Vec<Option<usize>> = vec![None; delta_cols.len()];
    let mut sql_used = vec![false; sql_cols.len()];
    for (di, dc) in delta_cols.iter().enumerate() {
        if let Some(si) =
            (0..sql_cols.len()).find(|&si| !sql_used[si] && sql_cols[si].name == dc.name)
        {
            pair[di] = Some(si);
            sql_used[si] = true;
        }
    }
    for (di, dc) in delta_cols.iter().enumerate() {
        if pair[di].is_some() {
            continue;
        }
        if let Some(si) = (0..sql_cols.len())
            .find(|&si| !sql_used[si] && sql_cols[si].name.eq_ignore_ascii_case(&dc.name))
        {
            pair[di] = Some(si);
            sql_used[si] = true;
        }
    }

    let mut rows = Vec::new();
    let mut column_findings = Vec::new();
    for (di, dc) in delta_cols.iter().enumerate() {
        let expected = expected_sql_type(&dc.data_type);
        let sc = pair[di].map(|si| &sql_cols[si]);
        let verdict = match sc {
            None if is_unsupported_delta_type(&dc.data_type) => {
                column_findings.push(Finding::UnsupportedType {
                    column: dc.name.clone(),
                    delta_type: dc.data_type.clone(),
                });
                ColumnVerdict::UnsupportedType
            }
            None => {
                column_findings.push(Finding::ColumnMissingInSql {
                    column: dc.name.clone(),
                });
                ColumnVerdict::MissingInSql
            }
            Some(sc) => {
                let casing = sc.name != dc.name;
                if casing {
                    column_findings.push(Finding::CasingDiffers {
                        delta_name: dc.name.clone(),
                        sql_name: sc.name.clone(),
                    });
                }
                let type_differs = expected
                    .as_deref()
                    .is_some_and(|e| !sql_types_equivalent(e, &sc.data_type));
                if type_differs {
                    column_findings.push(Finding::TypeDiffers {
                        column: dc.name.clone(),
                        delta_type: dc.data_type.clone(),
                        sql_type: sc.data_type.clone(),
                        expected_sql_type: expected.clone().unwrap_or_default(),
                    });
                }
                if casing {
                    ColumnVerdict::CasingDiffers
                } else if type_differs {
                    ColumnVerdict::TypeDiffers
                } else {
                    ColumnVerdict::Match
                }
            }
        };
        rows.push(ColumnRow {
            delta: Some(dc.clone()),
            sql: sc.cloned(),
            verdict,
            expected_sql_type: expected,
        });
    }
    for (si, sc) in sql_cols.iter().enumerate() {
        if sql_used[si] {
            continue;
        }
        column_findings.push(Finding::ColumnMissingInDelta {
            column: sc.name.clone(),
        });
        rows.push(ColumnRow {
            delta: None,
            sql: Some(sc.clone()),
            verdict: ColumnVerdict::MissingInDelta,
            expected_sql_type: None,
        });
    }

    let mut findings = Vec::new();
    match (delta, sql) {
        (Some(_), None) => findings.push(Finding::TableMissingInSql),
        (None, Some(_)) => findings.push(Finding::TableMissingInDelta),
        (Some(d), Some(s)) => {
            findings.extend(column_findings);
            let missing_in_sql = rows
                .iter()
                .any(|r| r.verdict == ColumnVerdict::MissingInSql);
            // A live read happens after the commit, so its own time can never
            // trail the commit; the table's last change on the endpoint can.
            let sql_time = s.table_modified_at.unwrap_or(s.observed_at);
            if missing_in_sql && d.committed_at > sql_time {
                findings.push(Finding::PossibleSyncDelay {
                    delta_committed_at: d.committed_at,
                    sql_observed_at: sql_time,
                    table_changed: s.table_modified_at.is_some(),
                });
            }
            if rows.iter().all(|r| r.verdict == ColumnVerdict::Match) {
                findings.push(Finding::NoDifferences);
            }
        }
        (None, None) => {}
    }

    DriftReport {
        table: delta
            .map(|d| d.table.clone())
            .or_else(|| sql.map(|s| s.table.clone()))
            .unwrap_or_default(),
        rows,
        findings,
        delta_version: delta.map(|d| d.version),
        delta_committed_at: delta.map(|d| d.committed_at),
        sql_observed_at: sql.map(|s| s.observed_at),
        identity: sql.and_then(|s| s.identity.clone()),
        rules_version: RULES_VERSION,
    }
}

impl DriftReport {
    /// Only the Delta side was read.
    pub fn endpoint_not_read(&self) -> bool {
        self.findings.contains(&Finding::EndpointNotRead)
    }
}

/// The Delta side alone, for live data before the SQL analytics endpoint's
/// columns are read: every column is listed with the SQL type it should
/// appear as, and nothing is called missing.
pub fn compare_delta_only(delta: &DeltaSchema) -> DriftReport {
    DriftReport {
        table: delta.table.clone(),
        rows: delta
            .columns
            .iter()
            .map(|c| ColumnRow {
                delta: Some(c.clone()),
                sql: None,
                verdict: ColumnVerdict::EndpointNotRead,
                expected_sql_type: expected_sql_type(&c.data_type),
            })
            .collect(),
        findings: vec![Finding::EndpointNotRead],
        delta_version: Some(delta.version),
        delta_committed_at: Some(delta.committed_at),
        sql_observed_at: None,
        identity: None,
        rules_version: RULES_VERSION,
    }
}

/// Live drift: the full comparison once the endpoint's columns are in,
/// else the Delta side alone.
pub fn compare_live(delta: &DeltaSchema, endpoint: Option<&SqlSchema>) -> DriftReport {
    match endpoint {
        Some(sql) => compare(Some(delta), Some(sql)),
        None => compare_delta_only(delta),
    }
}

/// The endpoint side from the rows [`sql_columns_query`] returns
/// (`column_name`, `data_type`), in ordinal order, and its
/// `table_modified_at` cell (see [`parse_table_modified_at`]). An empty
/// result means the endpoint does not show the table: pass `None` to
/// [`compare`] then.
pub fn sql_schema_from_rows(
    schema: &str,
    table: &str,
    observed_at: DateTime<Utc>,
    table_modified_at: Option<DateTime<Utc>>,
    identity: Option<String>,
    rows: impl IntoIterator<Item = (String, String)>,
) -> SqlSchema {
    SqlSchema {
        schema: schema.to_string(),
        table: table.to_string(),
        observed_at,
        table_modified_at,
        identity,
        columns: rows
            .into_iter()
            .map(|(name, data_type)| SqlColumn { name, data_type })
            .collect(),
    }
}

/// `sys.tables.modify_date` as [`sql_columns_query`] renders it (style 126,
/// `2026-12-10T08:00:04.123`, UTC on a Fabric endpoint). `None` for an empty
/// or unreadable cell.
pub fn parse_table_modified_at(text: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|t| t.and_utc())
}

/// INFORMATION_SCHEMA query that returns `column_name, data_type,
/// table_modified_at` rows with length/precision folded into the type,
/// ordered by ordinal position. `table_modified_at` is the table's
/// `sys.tables.modify_date` as text, the same on every row.
/// Identifiers are bound as N'' literals with `'` doubled.
pub fn sql_columns_query(schema: &str, table: &str) -> String {
    let lit = |s: &str| format!("N'{}'", s.replace('\'', "''"));
    format!(
        "SELECT c.COLUMN_NAME AS column_name,\n\
         \x20      CASE\n\
         \x20          WHEN c.CHARACTER_MAXIMUM_LENGTH = -1 THEN c.DATA_TYPE + '(max)'\n\
         \x20          WHEN c.CHARACTER_MAXIMUM_LENGTH IS NOT NULL\n\
         \x20              THEN c.DATA_TYPE + '(' + CAST(c.CHARACTER_MAXIMUM_LENGTH AS varchar(10)) + ')'\n\
         \x20          WHEN c.DATA_TYPE IN ('decimal', 'numeric')\n\
         \x20              THEN c.DATA_TYPE + '(' + CAST(c.NUMERIC_PRECISION AS varchar(10)) + ','\n\
         \x20                   + CAST(c.NUMERIC_SCALE AS varchar(10)) + ')'\n\
         \x20          WHEN c.DATA_TYPE IN ('datetime2', 'datetimeoffset', 'time')\n\
         \x20              THEN c.DATA_TYPE + '(' + CAST(c.DATETIME_PRECISION AS varchar(10)) + ')'\n\
         \x20          ELSE c.DATA_TYPE\n\
         \x20      END AS data_type,\n\
         \x20      (SELECT CONVERT(varchar(30), t.modify_date, 126) FROM sys.tables AS t\n\
         \x20       WHERE t.object_id = OBJECT_ID(QUOTENAME(c.TABLE_SCHEMA) + N'.' + QUOTENAME(c.TABLE_NAME)))\n\
         \x20          AS table_modified_at\n\
         FROM INFORMATION_SCHEMA.COLUMNS AS c\n\
         WHERE c.TABLE_SCHEMA = {} AND c.TABLE_NAME = {}\n\
         ORDER BY c.ORDINAL_POSITION;",
        lit(schema),
        lit(table)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn the_delta_side_alone_calls_nothing_missing() {
        let delta = DeltaSchema {
            table: "orders".into(),
            version: 124,
            committed_at: Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap(),
            columns: vec![
                DeltaColumn {
                    name: "OrderId".into(),
                    data_type: "long".into(),
                },
                DeltaColumn {
                    name: "Tags".into(),
                    data_type: "array<string>".into(),
                },
            ],
        };
        let r = compare_live(&delta, None);
        assert!(r.endpoint_not_read());
        assert_eq!(r.findings, vec![Finding::EndpointNotRead]);
        assert_eq!(r.difference_count(), 0);
        assert!(r.next_steps().is_empty());
        assert_eq!(r.rows[0].expected_sql_type.as_deref(), Some("bigint"));
        assert!(
            r.rows
                .iter()
                .all(|row| row.verdict == ColumnVerdict::EndpointNotRead)
        );
        assert_eq!(r.delta_version, Some(124));

        // Once the endpoint rows arrive, the normal rules apply.
        let sql = sql_schema_from_rows(
            "dbo",
            "orders",
            Utc.with_ymd_and_hms(2026, 12, 10, 7, 0, 0).unwrap(),
            None,
            Some("analyst@contoso.example".into()),
            [("OrderId".to_string(), "bigint".to_string())],
        );
        let r = compare_live(&delta, Some(&sql));
        assert!(!r.endpoint_not_read());
        assert_eq!(r.rows[1].verdict, ColumnVerdict::UnsupportedType);
        assert!(r.findings.contains(&Finding::UnsupportedType {
            column: "Tags".into(),
            delta_type: "array<string>".into()
        }));
    }

    fn at(h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 1, h, 0, 0).unwrap()
    }

    fn delta(cols: &[(&str, &str)], committed_hour: u32) -> DeltaSchema {
        DeltaSchema {
            table: "sales".into(),
            version: 7,
            committed_at: at(committed_hour),
            columns: cols
                .iter()
                .map(|(n, t)| DeltaColumn {
                    name: (*n).into(),
                    data_type: (*t).into(),
                })
                .collect(),
        }
    }

    fn sql(cols: &[(&str, &str)], observed_hour: u32) -> SqlSchema {
        SqlSchema {
            schema: "dbo".into(),
            table: "sales".into(),
            observed_at: at(observed_hour),
            table_modified_at: None,
            identity: Some("ana@contoso.com".into()),
            columns: cols
                .iter()
                .map(|(n, t)| SqlColumn {
                    name: (*n).into(),
                    data_type: (*t).into(),
                })
                .collect(),
        }
    }

    fn verdicts(r: &DriftReport) -> Vec<ColumnVerdict> {
        r.rows.iter().map(|row| row.verdict).collect()
    }

    #[test]
    fn expected_types_follow_documented_mapping() {
        let cases = [
            ("long", Some("bigint")),
            ("integer", Some("int")),
            ("short", Some("smallint")),
            ("byte", Some("smallint")),
            ("string", Some("varchar(8000)")),
            ("boolean", Some("bit")),
            ("double", Some("float")),
            ("float", Some("real")),
            ("date", Some("date")),
            ("timestamp", Some("datetime2(6)")),
            ("timestamp_ntz", Some("datetime2(6)")),
            ("decimal(18,2)", Some("decimal(18,2)")),
            ("Decimal( 10 , 0 )", Some("decimal(10,0)")),
            ("binary", Some("varbinary(8000)")),
            ("struct<a:int>", None),
            ("array<string>", None),
            ("map<string,long>", None),
            ("variant", None),
            ("void", None),
            ("geography", None),
        ];
        for (delta_type, want) in cases {
            assert_eq!(
                expected_sql_type(delta_type).as_deref(),
                want,
                "{delta_type}"
            );
        }
    }

    #[test]
    fn type_equivalence_rules() {
        assert!(sql_types_equivalent("varchar(8000)", "VARCHAR(255)"));
        assert!(sql_types_equivalent("varchar(8000)", "varchar(max)"));
        assert!(sql_types_equivalent("datetime2(6)", "datetime2(3)"));
        assert!(sql_types_equivalent("Decimal(18, 2)", "decimal(18,2)"));
        assert!(sql_types_equivalent("decimal(18,2)", "numeric(18,2)"));
        assert!(!sql_types_equivalent("decimal(18,2)", "decimal(38,2)"));
        assert!(!sql_types_equivalent("decimal(18,2)", "decimal(18,4)"));
        assert!(!sql_types_equivalent("bigint", "int"));
        assert!(!sql_types_equivalent("datetime2(6)", "datetime"));
        assert!(!sql_types_equivalent("varchar(8000)", "nvarchar(4000)"));
    }

    #[test]
    fn identical_schemas_report_no_differences() {
        let d = delta(
            &[
                ("id", "long"),
                ("ts", "timestamp"),
                ("amount", "decimal(18,2)"),
            ],
            9,
        );
        let s = sql(
            &[
                ("id", "bigint"),
                ("ts", "datetime2(6)"),
                ("amount", "decimal(18,2)"),
            ],
            10,
        );
        let r = compare(Some(&d), Some(&s));
        assert_eq!(verdicts(&r), vec![ColumnVerdict::Match; 3]);
        assert_eq!(r.findings, vec![Finding::NoDifferences]);
        assert_eq!(r.rows[1].expected_sql_type.as_deref(), Some("datetime2(6)"));
        assert_eq!(r.table, "sales");
        assert_eq!(r.delta_version, Some(7));
        assert_eq!(r.identity.as_deref(), Some("ana@contoso.com"));
        assert_eq!(r.rules_version, RULES_VERSION);
    }

    #[test]
    fn varchar_length_difference_is_not_drift() {
        let d = delta(&[("name", "string")], 9);
        let s = sql(&[("name", "varchar(255)")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(r.findings, vec![Finding::NoDifferences]);
    }

    #[test]
    fn added_removed_and_type_changed_columns() {
        let d = delta(
            &[("id", "long"), ("new_col", "string"), ("qty", "integer")],
            9,
        );
        let s = sql(
            &[("id", "bigint"), ("qty", "bigint"), ("old_col", "int")],
            10,
        );
        let r = compare(Some(&d), Some(&s));
        assert_eq!(
            verdicts(&r),
            vec![
                ColumnVerdict::Match,
                ColumnVerdict::MissingInSql,
                ColumnVerdict::TypeDiffers,
                ColumnVerdict::MissingInDelta,
            ]
        );
        assert_eq!(
            r.findings,
            vec![
                Finding::ColumnMissingInSql {
                    column: "new_col".into()
                },
                Finding::TypeDiffers {
                    column: "qty".into(),
                    delta_type: "integer".into(),
                    sql_type: "bigint".into(),
                    expected_sql_type: "int".into(),
                },
                Finding::ColumnMissingInDelta {
                    column: "old_col".into()
                },
            ]
        );
    }

    #[test]
    fn casing_difference_pairs_columns() {
        let d = delta(&[("CustomerId", "long")], 9);
        let s = sql(&[("customerid", "bigint")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(verdicts(&r), vec![ColumnVerdict::CasingDiffers]);
        assert_eq!(
            r.findings,
            vec![Finding::CasingDiffers {
                delta_name: "CustomerId".into(),
                sql_name: "customerid".into()
            }]
        );
    }

    #[test]
    fn exact_name_wins_over_case_insensitive_match() {
        let d = delta(&[("Id", "long"), ("id", "long")], 9);
        let s = sql(&[("id", "bigint"), ("ID", "bigint")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(r.rows[1].sql.as_ref().unwrap().name, "id");
        assert_eq!(r.rows[0].sql.as_ref().unwrap().name, "ID");
        assert_eq!(
            verdicts(&r),
            vec![ColumnVerdict::CasingDiffers, ColumnVerdict::Match]
        );
    }

    #[test]
    fn decimal_precision_mismatch_is_type_drift() {
        let d = delta(&[("amount", "decimal(38,6)")], 9);
        let s = sql(&[("amount", "decimal(18,2)")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(verdicts(&r), vec![ColumnVerdict::TypeDiffers]);
        assert!(matches!(
            &r.findings[0],
            Finding::TypeDiffers { expected_sql_type, .. } if expected_sql_type == "decimal(38,6)"
        ));
    }

    #[test]
    fn timestamp_maps_to_datetime2_any_precision() {
        let d = delta(&[("ts", "timestamp"), ("ts2", "timestamp_ntz")], 9);
        let s = sql(&[("ts", "datetime2(6)"), ("ts2", "datetime2(3)")], 10);
        assert_eq!(
            compare(Some(&d), Some(&s)).findings,
            vec![Finding::NoDifferences]
        );

        let s = sql(&[("ts", "datetime"), ("ts2", "datetime2(6)")], 10);
        assert_eq!(
            verdicts(&compare(Some(&d), Some(&s))),
            vec![ColumnVerdict::TypeDiffers, ColumnVerdict::Match]
        );
    }

    #[test]
    fn nested_column_absent_from_sql_is_unsupported_not_missing() {
        let d = delta(
            &[
                ("id", "long"),
                ("addr", "struct<city:string>"),
                ("tags", "array<string>"),
            ],
            12,
        );
        let s = sql(&[("id", "bigint")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(
            verdicts(&r),
            vec![
                ColumnVerdict::Match,
                ColumnVerdict::UnsupportedType,
                ColumnVerdict::UnsupportedType
            ]
        );
        assert_eq!(
            r.findings,
            vec![
                Finding::UnsupportedType {
                    column: "addr".into(),
                    delta_type: "struct<city:string>".into()
                },
                Finding::UnsupportedType {
                    column: "tags".into(),
                    delta_type: "array<string>".into()
                },
            ]
        );
        // Newer commit, but nothing is actually missing: no sync-delay claim.
        assert!(
            !r.findings
                .iter()
                .any(|f| matches!(f, Finding::PossibleSyncDelay { .. }))
        );
    }

    #[test]
    fn table_missing_on_either_side() {
        let d = delta(&[("id", "long")], 9);
        let r = compare(Some(&d), None);
        assert_eq!(r.findings, vec![Finding::TableMissingInSql]);
        assert_eq!(verdicts(&r), vec![ColumnVerdict::MissingInSql]);
        assert_eq!(r.sql_observed_at, None);

        let s = sql(&[("id", "bigint")], 10);
        let r = compare(None, Some(&s));
        assert_eq!(r.findings, vec![Finding::TableMissingInDelta]);
        assert_eq!(verdicts(&r), vec![ColumnVerdict::MissingInDelta]);
        assert_eq!(r.table, "sales");
        assert_eq!(r.delta_version, None);

        let r = compare(None, None);
        assert!(r.findings.is_empty() && r.rows.is_empty());
    }

    #[test]
    fn sync_delay_only_when_missing_and_delta_newer() {
        let d = delta(&[("id", "long"), ("new_col", "string")], 12);
        let s = sql(&[("id", "bigint")], 10);
        let r = compare(Some(&d), Some(&s));
        assert_eq!(
            r.findings.last(),
            Some(&Finding::PossibleSyncDelay {
                delta_committed_at: at(12),
                sql_observed_at: at(10),
                table_changed: false,
            })
        );

        // Delta older than the SQL observation: a plain missing column.
        let d_old = delta(&[("id", "long"), ("new_col", "string")], 8);
        let r = compare(Some(&d_old), Some(&s));
        assert_eq!(
            r.findings,
            vec![Finding::ColumnMissingInSql {
                column: "new_col".into()
            }]
        );

        // Equal timestamps do not support a delay either.
        let d_eq = delta(&[("id", "long"), ("new_col", "string")], 10);
        assert!(
            !compare(Some(&d_eq), Some(&s))
                .findings
                .iter()
                .any(|f| matches!(f, Finding::PossibleSyncDelay { .. }))
        );

        // Newer commit but only SQL-side extras or type changes: no delay.
        let d_new = delta(&[("id", "integer")], 12);
        let s2 = sql(&[("id", "bigint"), ("extra", "int")], 10);
        assert!(
            !compare(Some(&d_new), Some(&s2))
                .findings
                .iter()
                .any(|f| matches!(f, Finding::PossibleSyncDelay { .. }))
        );
    }

    #[test]
    fn live_sync_delay_uses_the_endpoint_table_change_time() {
        // A live read always happens after the commit, so the read time
        // alone never supports a delay; the table's last change can.
        let d = delta(&[("id", "long"), ("new_col", "string")], 12);
        let mut s = sql(&[("id", "bigint")], 14);
        assert!(
            !compare(Some(&d), Some(&s))
                .findings
                .iter()
                .any(|f| matches!(f, Finding::PossibleSyncDelay { .. }))
        );

        s.table_modified_at = Some(at(9));
        assert_eq!(
            compare(Some(&d), Some(&s)).findings.last(),
            Some(&Finding::PossibleSyncDelay {
                delta_committed_at: at(12),
                sql_observed_at: at(9),
                table_changed: true,
            })
        );

        // The endpoint changed the table after the commit: it has synced,
        // so the missing column is a plain difference.
        s.table_modified_at = Some(at(13));
        assert_eq!(
            compare(Some(&d), Some(&s)).findings,
            vec![Finding::ColumnMissingInSql {
                column: "new_col".into()
            }]
        );
    }

    #[test]
    fn table_modified_at_parses_style_126() {
        assert_eq!(
            parse_table_modified_at("2026-03-01T09:00:00.123"),
            Some(at(9) + chrono::Duration::milliseconds(123))
        );
        assert_eq!(parse_table_modified_at("2026-03-01T09:00:00"), Some(at(9)));
        assert_eq!(parse_table_modified_at(""), None);
        assert_eq!(parse_table_modified_at("yesterday"), None);
        let q = sql_columns_query("dbo", "orders");
        assert!(q.contains("sys.tables"));
        assert!(q.contains("AS table_modified_at"));
    }

    #[test]
    fn schema_string_parses_primitives_and_nested_types() {
        let json = r#"{"type":"struct","fields":[
            {"name":"id","type":"long","nullable":false,"metadata":{}},
            {"name":"amount","type":"decimal(18,2)","nullable":true,"metadata":{}},
            {"name":"addr","type":{"type":"struct","fields":[
                {"name":"city","type":"string","nullable":true,"metadata":{}},
                {"name":"geo","type":{"type":"array","elementType":"double","containsNull":true},"nullable":true,"metadata":{}}
            ]},"nullable":true,"metadata":{}},
            {"name":"attrs","type":{"type":"map","keyType":"string","valueType":{"type":"array","elementType":"long","containsNull":false},"valueContainsNull":true},"nullable":true,"metadata":{}}
        ]}"#;
        let cols = parse_delta_schema_string(json).unwrap();
        let got: Vec<(&str, &str)> = cols
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("id", "long"),
                ("amount", "decimal(18,2)"),
                ("addr", "struct<city:string,geo:array<double>>"),
                ("attrs", "map<string,array<long>>"),
            ]
        );
        assert!(is_unsupported_delta_type(&cols[2].data_type));
        assert!(is_unsupported_delta_type(&cols[3].data_type));
    }

    #[test]
    fn schema_string_rejects_bad_input() {
        assert!(parse_delta_schema_string("not json").is_err());
        assert!(parse_delta_schema_string(r#"{"type":"array"}"#).is_err());
        assert!(parse_delta_schema_string(r#"{"type":"struct"}"#).is_err());
        assert!(
            parse_delta_schema_string(r#"{"type":"struct","fields":[{"type":"long"}]}"#).is_err()
        );
        assert_eq!(
            parse_delta_schema_string(r#"{"type":"struct","fields":[]}"#),
            Ok(vec![])
        );
    }

    #[test]
    fn clean_table_has_no_differences_and_no_next_steps() {
        let r = compare(
            Some(&delta(&[("id", "long")], 1)),
            Some(&sql(&[("id", "bigint")], 2)),
        );
        assert_eq!(r.difference_count(), 0);
        assert!(r.next_steps().is_empty());
    }

    #[test]
    fn unsupported_types_are_not_counted_but_point_at_types() {
        let r = compare(
            Some(&delta(&[("id", "long"), ("tags", "array<string>")], 1)),
            Some(&sql(&[("id", "bigint")], 2)),
        );
        assert_eq!(r.difference_count(), 0);
        assert_eq!(
            r.next_steps(),
            vec![NextStep::CheckTypes {
                columns: vec!["tags".into()]
            }]
        );
    }

    #[test]
    fn next_steps_follow_the_findings_and_name_columns() {
        // Missing column with a newer Delta commit: sync first, then
        // permissions on that column, then the portal refresh.
        let r = compare(
            Some(&delta(&[("id", "long"), ("region", "string")], 5)),
            Some(&sql(&[("id", "bigint")], 2)),
        );
        assert_eq!(r.difference_count(), 1);
        assert_eq!(
            r.next_steps(),
            vec![
                NextStep::WaitForSync,
                NextStep::CheckPermissions {
                    columns: vec!["region".into()]
                },
                NextStep::RefreshEndpoint,
            ]
        );
        // Same gap but the endpoint read is newer: no sync step.
        let r = compare(
            Some(&delta(&[("id", "long"), ("region", "string")], 1)),
            Some(&sql(&[("id", "bigint")], 2)),
        );
        assert!(!r.next_steps().contains(&NextStep::WaitForSync));

        // Types and casing name their own columns; nothing is missing, so
        // there is no refresh step.
        let r = compare(
            Some(&delta(&[("id", "long"), ("Total", "double")], 1)),
            Some(&sql(&[("id", "int"), ("total", "float")], 2)),
        );
        assert_eq!(r.difference_count(), 2);
        assert_eq!(
            r.next_steps(),
            vec![
                NextStep::CheckTypes {
                    columns: vec!["id".into()]
                },
                NextStep::CheckCasing {
                    columns: vec!["total".into()]
                },
            ]
        );
    }

    #[test]
    fn a_missing_table_counts_and_asks_about_table_permissions() {
        let r = compare(Some(&delta(&[("id", "long")], 1)), None);
        assert_eq!(r.difference_count(), 1);
        assert_eq!(
            r.next_steps(),
            vec![
                NextStep::CheckPermissions { columns: vec![] },
                NextStep::RefreshEndpoint
            ]
        );
        let r = compare(None, Some(&sql(&[("id", "bigint")], 1)));
        assert_eq!(r.difference_count(), 1);
        assert_eq!(r.next_steps(), vec![NextStep::RefreshEndpoint]);
    }

    #[test]
    fn columns_query_escapes_quotes_and_orders_by_position() {
        let q = sql_columns_query("o'brien", "it's");
        assert!(q.contains("c.TABLE_SCHEMA = N'o''brien'"));
        assert!(q.contains("c.TABLE_NAME = N'it''s'"));
        assert!(q.contains("INFORMATION_SCHEMA.COLUMNS"));
        assert!(q.contains("AS column_name"));
        assert!(q.contains("AS data_type"));
        assert!(q.trim_end().ends_with("ORDER BY c.ORDINAL_POSITION;"));
        assert!(!q.contains("N'o'brien'"));
    }
}
