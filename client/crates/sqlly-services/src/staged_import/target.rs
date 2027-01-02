//! The table rows go to: its columns, its DDL, and the INSERT for a batch.
//!
//! Every value is bound as a parameter. Numbers and dates travel as text and
//! are cast by the server, so no digit passes through a float.

use chrono::{Duration, NaiveDateTime};
use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, DisplayMessage, SqlParam,
};
use sqlly_lang::sqlmodel::{TypeClass, TypeRef, map_column_type};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::profile::ColumnProfile;
use super::values::clock;
use super::{ColumnPlan, ImportError, Settings, TargetTable, Value, ValueType, say};
use crate::query::QueryExecutor;
use crate::table_snapshot::load_table_shape;
use crate::transfer::plan::{
    NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable, create_table_sql,
    oracle_bind_expr, placeholder, qualified_target,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetColumn {
    pub name: String,
    pub native: String,
    pub nullable: bool,
    /// The database fills it when it is left out.
    pub fills_itself: bool,
    pub identity: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetShape {
    /// Empty when the table does not exist.
    pub columns: Vec<TargetColumn>,
}

impl TargetShape {
    pub fn exists(&self) -> bool {
        !self.columns.is_empty()
    }
}

pub fn supports(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::OracleNet
    )
}

/// Whether a chunk can be undone as a whole.
pub fn has_transactions(db: DatabaseType) -> bool {
    db.connection_kind() != ConnectionKind::ClickHouseHttp
}

/// The schema to offer first.
pub fn default_schema(profile: &ConnectionProfile) -> String {
    match profile.database_type.connection_kind() {
        ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp => {
            profile.database.clone().unwrap_or_default()
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => String::new(),
        // An Oracle user's own schema has the user's name.
        ConnectionKind::OracleNet => String::new(),
        _ => profile
            .database_type
            .default_schema()
            .unwrap_or_default()
            .to_string(),
    }
}

/// Read the target table's columns.
pub async fn describe(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    target: &TargetTable,
    cancel: &CancellationToken,
) -> Result<TargetShape, ImportError> {
    let db = profile.database_type;
    if !supports(db) {
        return Err(ImportError(say(
            "workbench.staged_import.error.unsupported",
            "Staged import cannot load into {database} yet.",
            &[("database", &db.display_name())],
        )));
    }
    let schema = Some(target.schema.trim()).filter(|s| !s.is_empty());
    let own_database = profile.database.as_deref().unwrap_or_default();
    // MySQL and ClickHouse call a schema a database.
    let database = match db.connection_kind() {
        ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp => {
            schema.unwrap_or(own_database)
        }
        _ => own_database,
    };
    let shape = load_table_shape(
        executor.as_ref(),
        profile,
        database,
        schema,
        target.table.trim(),
    )
    .await
    .map_err(|error| {
        ImportError(say(
            "workbench.staged_import.error.describe",
            "The columns of {table} could not be read: {detail}",
            &[("table", &target.label()), ("detail", &error)],
        ))
    })?;
    let row_version = |native: &str| {
        db.connection_kind() == ConnectionKind::Tds
            && ["timestamp", "rowversion"].contains(&native.trim().to_lowercase().as_str())
    };
    let mut columns: Vec<TargetColumn> = shape
        .columns
        .into_iter()
        .map(|column| TargetColumn {
            fills_itself: column.default.is_some()
                || column.identity
                || row_version(&column.data_type),
            name: column.name,
            native: column.data_type,
            nullable: column.nullable,
            identity: column.identity,
        })
        .collect();
    if db.connection_kind() == ConnectionKind::Tds
        && columns.iter().any(|c| has_code_page(&c.native))
    {
        add_collations(Arc::clone(&executor), profile, target, &mut columns, cancel).await?;
    }
    if db.connection_kind() == ConnectionKind::MySqlWire && !columns.is_empty() {
        refuse_without_transactions(executor, profile, target, cancel).await?;
    }
    Ok(TargetShape { columns })
}

/// SQL Server types that hold only the characters of their collation's code
/// page.
fn has_code_page(native: &str) -> bool {
    let lower = native.trim().to_ascii_lowercase();
    matches!(
        lower.split(['(', ' ']).next(),
        Some("char" | "varchar" | "text")
    )
}

const COLLATE: &str = " COLLATE ";

/// Put each column's collation after its type. SQL Server turns a character
/// that the collation lacks into another one without an error, so the insert
/// has to compare.
async fn add_collations(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    target: &TargetTable,
    columns: &mut [TargetColumn],
    cancel: &CancellationToken,
) -> Result<(), ImportError> {
    let quoted = |text: &str| format!("N'{}'", text.replace('\'', "''"));
    let schema = match target.schema.trim() {
        "" => "SCHEMA_NAME()".to_string(),
        schema => quoted(schema),
    };
    let sql = format!(
        "SELECT c.name, c.collation_name FROM sys.columns AS c \
         JOIN sys.objects AS o ON o.object_id = c.object_id \
         JOIN sys.schemas AS s ON s.schema_id = o.schema_id \
         WHERE s.name = {schema} AND o.name = {}",
        quoted(target.table.trim())
    );
    let found = crate::tool_read::read_table(executor, profile, &sql, 5000, cancel)
        .await
        .map_err(|error| ImportError::raw(error.to_string()))?;
    for row in &found.rows {
        let [CellValue::String(name), CellValue::String(collation)] = row.as_slice() else {
            continue;
        };
        // It goes into the statement as it is.
        if !collation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        for column in columns.iter_mut() {
            if column.name == *name && has_code_page(&column.native) {
                column.native = format!("{}{COLLATE}{collation}", column.native);
            }
        }
    }
    Ok(())
}

/// MyISAM and its like keep half of a chunk that failed, and then nobody can
/// say which rows are in the table.
async fn refuse_without_transactions(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    target: &TargetTable,
    cancel: &CancellationToken,
) -> Result<(), ImportError> {
    let quoted = |text: &str| format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"));
    let schema = match target.schema.trim() {
        "" => "DATABASE()".to_string(),
        schema => quoted(schema),
    };
    let sql = format!(
        "SELECT engine AS engine_name FROM information_schema.tables \
         WHERE table_schema = {schema} AND table_name = {}",
        quoted(target.table.trim())
    );
    let found = crate::tool_read::read_table(executor, profile, &sql, 1, cancel)
        .await
        .map_err(|error| ImportError::raw(error.to_string()))?;
    let engine = found
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| match cell {
            CellValue::String(engine) => Some(engine.clone()),
            _ => None,
        });
    match engine {
        Some(engine)
            if [
                "myisam",
                "mrg_myisam",
                "aria",
                "memory",
                "archive",
                "csv",
                "blackhole",
                "federated",
            ]
            .contains(&engine.to_lowercase().as_str()) =>
        {
            Err(ImportError(say(
                "workbench.staged_import.error.no_transactions",
                "{table} uses the {engine} engine, which cannot undo a failed chunk. Load into an InnoDB table.",
                &[("table", &target.label()), ("engine", &engine)],
            )))
        }
        _ => Ok(()),
    }
}

/// `native` without ClickHouse's `Nullable(...)` and `LowCardinality(...)`.
fn bare(native: &str) -> &str {
    let mut inner = native.trim();
    for wrapper in ["lowcardinality(", "nullable("] {
        if inner.ends_with(')')
            && inner
                .get(..wrapper.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(wrapper))
        {
            inner = inner[wrapper.len()..inner.len() - 1].trim();
        }
    }
    inner
}

/// What a database type takes from a file. `None` for types that text cannot
/// fill, such as binary.
pub fn value_type_of(native: &str, db: DatabaseType) -> Option<ValueType> {
    let lower = bare(native).to_ascii_lowercase();
    let inner = lower.as_str();
    let base = inner.split(['(', ' ']).next().unwrap_or("");
    let zoned = inner.contains("with time zone")
        || inner.contains("with local time zone")
        || matches!(base, "timestamptz" | "datetimeoffset");
    let kind = db.connection_kind();
    // SQL Server's `timestamp` is a row version, not a time.
    if kind == ConnectionKind::Tds && matches!(base, "timestamp" | "rowversion") {
        return None;
    }
    let by_name = match base {
        "date" | "date32" if kind == ConnectionKind::OracleNet => Some(ValueType::DateTime),
        "date" | "date32" => Some(ValueType::Date),
        "datetime" | "datetime2" | "smalldatetime" | "datetime64" | "timestamp" | "timestamp_s"
        | "timestamp_ms" | "timestamp_ns" | "timestampntz" => Some(if zoned {
            ValueType::DateTimeZone
        } else {
            ValueType::DateTime
        }),
        "timestamptz" | "datetimeoffset" => Some(ValueType::DateTimeZone),
        "uuid" | "uniqueidentifier" => Some(ValueType::Uuid),
        "bit" if kind != ConnectionKind::Tds => None,
        "bit" | "bool" | "boolean" => Some(ValueType::Boolean),
        "tinyint" if inner.starts_with("tinyint(1)") && kind == ConnectionKind::MySqlWire => {
            Some(ValueType::Boolean)
        }
        "float" | "double" | "real" | "float4" | "float8" | "float32" | "float64"
        | "binary_float" | "binary_double" => Some(ValueType::Float),
        _ => None,
    };
    if by_name.is_some() {
        return by_name;
    }
    if integer_range(inner, db).is_some() {
        return Some(ValueType::Integer);
    }
    if wide_integer(inner).is_some() {
        return Some(ValueType::Decimal);
    }
    match TypeRef::parse(inner, db.family()).class {
        TypeClass::Binary | TypeClass::RowId | TypeClass::Spatial => None,
        TypeClass::Integer | TypeClass::Decimal => Some(ValueType::Decimal),
        TypeClass::Float => Some(ValueType::Float),
        TypeClass::Boolean => Some(ValueType::Boolean),
        TypeClass::Uuid => Some(ValueType::Uuid),
        // Time of day, JSON, intervals, enums: the server reads the text.
        TypeClass::DateTime
        | TypeClass::Character
        | TypeClass::Json
        | TypeClass::Xml
        | TypeClass::Interval
        | TypeClass::Other => Some(ValueType::Text),
    }
}

/// What an integer type holds. `None` for other types, and for the unsigned
/// 64-bit types, which are read as decimals.
fn integer_range(native: &str, db: DatabaseType) -> Option<(i64, i64)> {
    let lower = bare(native).to_ascii_lowercase();
    let base = lower.split(['(', ' ']).next().unwrap_or("");
    let kind = db.connection_kind();
    if matches!(kind, ConnectionKind::SqliteFile | ConnectionKind::HranaHttp) {
        // Any integer type name holds 64 bits.
        return base.contains("int").then_some((i64::MIN, i64::MAX));
    }
    let unsigned = lower.contains("unsigned");
    let signed = |bits: u32| (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1);
    let natural = |bits: u32| (0, (1i64 << bits) - 1);
    let bits = match base {
        "tinyint" if kind == ConnectionKind::Tds => return Some(natural(8)),
        "tinyint" => 8,
        "int8" if kind == ConnectionKind::ClickHouseHttp => 8,
        "smallint" | "int2" | "smallserial" | "int16" => 16,
        "mediumint" => 24,
        "int" | "integer" | "int4" | "serial" | "int32" => 32,
        "bigint" | "int8" | "bigserial" | "int64" => {
            return (!unsigned).then_some((i64::MIN, i64::MAX));
        }
        "utinyint" | "uint8" => return Some(natural(8)),
        "usmallint" | "uint16" => return Some(natural(16)),
        "uinteger" | "uint32" => return Some(natural(32)),
        _ => return None,
    };
    Some(if unsigned {
        natural(bits)
    } else {
        signed(bits)
    })
}

/// The digits of an integer type that does not fit in 64 signed bits. A
/// fraction sent to one is rounded by the database without a word.
fn wide_integer(native: &str) -> Option<u32> {
    let lower = bare(native).to_ascii_lowercase();
    match lower.split(['(', ' ']).next().unwrap_or("") {
        "bigint" | "int8" if lower.contains("unsigned") => Some(20),
        "uint64" | "ubigint" => Some(20),
        "hugeint" | "uhugeint" | "int128" | "uint128" => Some(39),
        "int256" | "uint256" => Some(78),
        _ => None,
    }
}

/// How many digits of a second a type keeps. The rest is rounded away without
/// an error. `None` where the time is kept as text.
fn time_digits(native: &str, db: DatabaseType) -> Option<u32> {
    let native = bare(native);
    let lower = native.to_ascii_lowercase();
    let base = lower.split(['(', ' ']).next().unwrap_or("");
    let given = TypeRef::parse(native, db.family()).params.precision;
    match db.connection_kind() {
        ConnectionKind::Tds => match base {
            "smalldatetime" => Some(0),
            // Steps of 1/300 second, shown as three digits.
            "datetime" => Some(3),
            _ => Some(given.unwrap_or(7)),
        },
        ConnectionKind::PostgresWire => Some(given.unwrap_or(6)),
        ConnectionKind::MySqlWire => Some(given.unwrap_or(0)),
        ConnectionKind::OracleNet if base == "date" => Some(0),
        ConnectionKind::OracleNet => Some(given.unwrap_or(6)),
        ConnectionKind::DuckDbFile => Some(match base {
            "timestamp_s" => 0,
            "timestamp_ms" => 3,
            "timestamp_ns" => 9,
            _ => 6,
        }),
        ConnectionKind::ClickHouseHttp if base == "datetime" => Some(0),
        ConnectionKind::ClickHouseHttp => Some(given.unwrap_or(3)),
        _ => None,
    }
}

/// Seconds since 1970 that ClickHouse's two short date types hold. They store
/// some other day for the rest.
fn date_range(native: &str, db: DatabaseType) -> Option<(i64, i64)> {
    if db.connection_kind() != ConnectionKind::ClickHouseHttp {
        return None;
    }
    let lower = bare(native).to_ascii_lowercase();
    match lower.split(['(', ' ']).next().unwrap_or("") {
        "date" => Some((0, 65_535 * 86_400)),
        "datetime" => Some((0, i64::from(u32::MAX))),
        _ => None,
    }
}

/// Give the time columns of a new table the digits its types keep. True when
/// that changed something, and then the rows need another check.
pub(super) fn limit_times(settings: &mut Settings, db: DatabaseType) -> bool {
    let mut changed = false;
    for plan in &mut settings.columns {
        if plan.target.is_none()
            || !matches!(plan.ty, ValueType::DateTime | ValueType::DateTimeZone)
        {
            continue;
        }
        let limit = time_digits(&native_type(plan, db), db).map(|digits| (0, digits));
        if plan.precision != limit {
            plan.precision = limit;
            changed = true;
        }
    }
    changed
}

/// Names compared without case, spaces or punctuation: `Order ID` is
/// `order_id`.
fn plain(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Point `plan` at an existing column and take on its type and limits.
pub fn fit_to(
    plan: &mut ColumnPlan,
    column: &TargetColumn,
    profile: &ColumnProfile,
    db: DatabaseType,
) {
    let ty = value_type_of(&column.native, db).unwrap_or(ValueType::Text);
    profile.retype(plan, ty);
    plan.target = Some(column.name.clone());
    plan.native = Some(column.native.clone());
    plan.nullable = column.nullable;
    let native = bare(&column.native);
    let params = TypeRef::parse(native, db.family()).params;
    plan.max_chars = params
        .length
        .filter(|_| ty == ValueType::Text)
        // SQLite and DuckDB accept a length and do not apply it.
        .filter(|_| {
            !matches!(
                db.connection_kind(),
                ConnectionKind::SqliteFile | ConnectionKind::HranaHttp | ConnectionKind::DuckDbFile
            )
        })
        .filter(|_| {
            matches!(
                TypeRef::parse(&column.native, db.family()).class,
                TypeClass::Character
            )
        });
    plan.range = integer_range(native, db).or_else(|| date_range(native, db));
    plan.precision = match native.to_ascii_lowercase().as_str() {
        _ if matches!(ty, ValueType::DateTime | ValueType::DateTimeZone) => {
            time_digits(native, db).map(|digits| (0, digits))
        }
        _ if ty == ValueType::Decimal && wide_integer(native).is_some() => {
            wide_integer(native).map(|digits| (digits, 0))
        }
        // SQL Server rounds to four digits. PostgreSQL's money has two.
        "money" if db.connection_kind() == ConnectionKind::PostgresWire => Some((19, 2)),
        "money" => Some((19, 4)),
        "smallmoney" => Some((10, 4)),
        _ => params
            .precision
            .filter(|_| ty == ValueType::Decimal)
            .map(|precision| (precision, params.scale.unwrap_or(0))),
    };
}

/// Match every source column to an existing table column by name. A column
/// with no match, or whose type text cannot fill, is left out.
pub fn map_to_existing(
    settings: &mut Settings,
    profiles: &[ColumnProfile],
    shape: &TargetShape,
    db: DatabaseType,
) {
    let mut taken = vec![false; shape.columns.len()];
    for (plan, profile) in settings.columns.iter_mut().zip(profiles) {
        let same = |exact: bool| {
            shape.columns.iter().enumerate().position(|(i, column)| {
                !taken[i]
                    && value_type_of(&column.native, db).is_some()
                    && !(column.identity && db.connection_kind() == ConnectionKind::Tds)
                    && if exact {
                        column.name.eq_ignore_ascii_case(&plan.source)
                    } else {
                        plain(&column.name) == plain(&plan.source)
                    }
            })
        };
        match same(true).or_else(|| same(false)) {
            Some(at) => {
                taken[at] = true;
                fit_to(plan, &shape.columns[at], profile, db);
            }
            None => plan.target = None,
        }
    }
}

/// Take on the types and limits of the table for columns that are already
/// mapped, and keep the answers. Returns the targets the table does not have.
pub fn refit(
    settings: &mut Settings,
    profiles: &[ColumnProfile],
    shape: &TargetShape,
    db: DatabaseType,
) -> Vec<String> {
    let mut missing = Vec::new();
    for (plan, profile) in settings.columns.iter_mut().zip(profiles) {
        let Some(target) = plan.target.clone() else {
            continue;
        };
        let found = shape
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(target.trim()));
        let Some(column) = found else {
            missing.push(target);
            continue;
        };
        let (order, number, serial) = (plan.date_order, plan.number, plan.serial_dates);
        fit_to(plan, column, profile, db);
        if plan.ty.is_date() {
            plan.date_order = plan.date_order.or(order);
            plan.serial_dates = serial;
        }
        if plan.ty.is_number() {
            plan.number = plan.number.or(number);
        }
    }
    missing
}

/// Columns the table needs and the import does not fill.
pub fn unfilled(settings: &Settings, shape: &TargetShape) -> Vec<String> {
    shape
        .columns
        .iter()
        .filter(|column| {
            !column.nullable
                && !column.fills_itself
                && !settings.mapped().any(|(_, plan)| {
                    plan.target
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case(&column.name))
                })
        })
        .map(|column| column.name.clone())
        .collect()
}

/// The type of a new column, in SQL Server's spelling: the transfer type map
/// reads that one without loss.
fn neutral_type(plan: &ColumnPlan) -> String {
    match plan.ty {
        ValueType::Text => match plan.max_chars {
            Some(n) => format!("nvarchar({n})"),
            None => "nvarchar(max)".to_string(),
        },
        ValueType::Integer => "bigint".to_string(),
        ValueType::Decimal => {
            let (precision, scale) = plan.precision.unwrap_or((38, 10));
            format!("decimal({precision},{scale})")
        }
        ValueType::Float => "float".to_string(),
        ValueType::Boolean => "bit".to_string(),
        ValueType::Date => "date".to_string(),
        ValueType::DateTime => "datetime2".to_string(),
        ValueType::DateTimeZone => "datetimeoffset".to_string(),
        ValueType::Uuid => "uniqueidentifier".to_string(),
    }
}

/// The column's type as the target database spells it.
pub fn native_type(plan: &ColumnPlan, db: DatabaseType) -> String {
    plan.native.clone().unwrap_or_else(|| {
        map_column_type(&neutral_type(plan), DatabaseType::SqlServer, db).target_ddl
    })
}

fn transfer_plan(
    db: DatabaseType,
    schema: &str,
    table: &str,
    columns: Vec<TransferColumn>,
) -> (TransferPlan, TransferTable) {
    let table = TransferTable {
        schema: None,
        name: table.trim().to_string(),
        columns,
        depends_on: Vec::new(),
    };
    let plan = TransferPlan {
        source: DatabaseType::SqlServer,
        target: db,
        target_schema: Some(schema.trim().to_string()).filter(|s| !s.is_empty()),
        mode: TransferMode::CreateTable,
        casing: NameCasing::AsIs,
        tables: Vec::new(),
    };
    (plan, table)
}

pub fn qualified(db: DatabaseType, schema: &str, table: &str) -> String {
    let (plan, table) = transfer_plan(db, schema, table, Vec::new());
    qualified_target(&plan, &table)
}

/// CREATE TABLE for the mapped columns.
pub fn create_sql(settings: &Settings, db: DatabaseType) -> String {
    let columns = settings
        .mapped()
        .map(|(_, plan)| TransferColumn {
            name: plan.target.clone().unwrap_or_default().trim().to_string(),
            source_type: neutral_type(plan),
            nullable: plan.nullable,
            is_identity: false,
            pk_ordinal: None,
        })
        .collect();
    let (plan, table) = transfer_plan(db, &settings.target.schema, &settings.target.table, columns);
    create_table_sql(&plan, &table).0
}

/// CREATE TABLE for the receipts of one import: one row per chunk, written
/// in the chunk's own transaction.
pub fn receipt_sql(db: DatabaseType, schema: &str, table: &str) -> String {
    let column = |name: &str, key: Option<i64>| TransferColumn {
        name: name.to_string(),
        source_type: "bigint".to_string(),
        nullable: false,
        is_identity: false,
        pk_ordinal: key,
    };
    let (plan, table) = transfer_plan(
        db,
        schema,
        table,
        vec![column("chunk_no", Some(1)), column("rows_loaded", None)],
    );
    create_table_sql(&plan, &table).0
}

/// A mapped column, ready to bind.
#[derive(Clone, Debug)]
pub struct Bound {
    /// Position in the source row.
    pub source: usize,
    pub quoted: String,
    pub native: String,
}

pub fn bound_columns(settings: &Settings, db: DatabaseType) -> Vec<Bound> {
    settings
        .mapped()
        .map(|(source, plan)| Bound {
            source,
            quoted: db.quote_identifier(plan.target.as_deref().unwrap_or_default().trim()),
            native: native_type(plan, db),
        })
        .collect()
}

/// Whether casting to `native` could cut the text short without an error.
fn is_character(native: &str, db: DatabaseType) -> bool {
    TypeRef::parse(native, db.family()).class == TypeClass::Character
}

fn bind(db: DatabaseType, native: &str, n: usize) -> String {
    let mark = placeholder(db, n);
    match db.connection_kind() {
        ConnectionKind::PostgresWire if is_character(native, db) => format!("{mark}::text"),
        ConnectionKind::PostgresWire => format!("CAST({mark}::text AS {native})"),
        ConnectionKind::Tds => match native.split_once(COLLATE) {
            // To the code page and back. Both sides name the same collation,
            // or the comparison is an error. The number that is not one makes
            // the server refuse the row.
            Some((_, collation)) => format!(
                "CASE WHEN CAST(CAST({mark} COLLATE {collation} AS varchar(max)) \
                 AS nvarchar(max)) COLLATE Latin1_General_BIN2 = \
                 {mark} COLLATE Latin1_General_BIN2 THEN {mark} \
                 ELSE CONVERT(nvarchar(max), CONVERT(int, \
                 N'Not in the code page of the column: ' + {mark})) END"
            ),
            None => mark,
        },
        ConnectionKind::DuckDbFile if !is_character(native, db) => {
            format!("CAST({mark} AS {native})")
        }
        ConnectionKind::OracleNet => {
            let lob = native.to_ascii_lowercase().contains("clob");
            if is_character(native, db) && !lob {
                mark
            } else {
                oracle_bind_expr(native, &mark)
            }
        }
        _ => mark,
    }
}

/// `token` names this insert: a replicated ClickHouse table drops an insert
/// whose rows equal those of an earlier one, unless the two have other tokens.
pub fn insert_sql(
    db: DatabaseType,
    table: &str,
    columns: &[Bound],
    rows: usize,
    token: &str,
) -> String {
    let names: Vec<&str> = columns.iter().map(|c| c.quoted.as_str()).collect();
    let mut n = 0;
    let mut row = || {
        let values: Vec<String> = columns
            .iter()
            .map(|column| {
                n += 1;
                bind(db, &column.native, n)
            })
            .collect();
        values.join(", ")
    };
    let names = names.join(", ");
    if db.connection_kind() == ConnectionKind::OracleNet {
        let rows: Vec<String> = (0..rows)
            .map(|_| format!("SELECT {} FROM DUAL", row()))
            .collect();
        return format!("INSERT INTO {table} ({names}) {}", rows.join(" UNION ALL "));
    }
    let rows: Vec<String> = (0..rows).map(|_| format!("({})", row())).collect();
    // An asynchronous insert may be confirmed before it is written.
    let clause = if db.connection_kind() == ConnectionKind::ClickHouseHttp {
        format!(" SETTINGS async_insert = 0, insert_deduplication_token = '{token}'")
    } else {
        String::new()
    };
    format!(
        "INSERT INTO {table} ({names}){clause} VALUES {}",
        rows.join(", ")
    )
}

fn in_utc(at: NaiveDateTime, offset: i32) -> NaiveDateTime {
    at.checked_sub_signed(Duration::minutes(i64::from(offset)))
        .unwrap_or(at)
}

/// How `value` is bound for a column of type `native`.
pub fn param(value: Value, native: &str, db: DatabaseType) -> SqlParam {
    let kind = db.connection_kind();
    let native_values = matches!(
        kind,
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp | ConnectionKind::ClickHouseHttp
    );
    match value {
        Value::Null => SqlParam::Null,
        Value::Bool(b) if native_values => SqlParam::I64(i64::from(b)),
        // A PostgreSQL boolean and a number column both read 1 and 0.
        Value::Bool(b) => SqlParam::String(if b { "1" } else { "0" }.to_string()),
        Value::Integer(n) if native_values => SqlParam::I64(n),
        Value::Integer(n) => SqlParam::String(n.to_string()),
        Value::Decimal(digits) => SqlParam::String(digits),
        Value::Float(n) if native_values => SqlParam::F64(n),
        Value::Float(n) => SqlParam::String(format!("{n:e}")),
        Value::Text(text) => SqlParam::String(text),
        Value::Date(day) => SqlParam::String(match kind {
            // The one form every SQL Server language setting reads alike.
            ConnectionKind::Tds => day.format("%Y%m%d").to_string(),
            ConnectionKind::OracleNet => day.format("%Y-%m-%d 00:00:00").to_string(),
            _ => day.format("%Y-%m-%d").to_string(),
        }),
        Value::DateTime(at) => {
            let mark = if kind == ConnectionKind::Tds {
                'T'
            } else {
                ' '
            };
            SqlParam::String(format!("{}{mark}{}", at.format("%Y-%m-%d"), clock(at)))
        }
        Value::Zoned(at, offset) => {
            let zoned = value_type_of(native, db) == Some(ValueType::DateTimeZone)
                && !matches!(
                    kind,
                    ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp
                );
            let text = if !zoned {
                let at = in_utc(at, offset);
                let mark = if kind == ConnectionKind::Tds {
                    'T'
                } else {
                    ' '
                };
                format!("{}{mark}{}", at.format("%Y-%m-%d"), clock(at))
            } else {
                let sign = if offset < 0 { '-' } else { '+' };
                let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
                match kind {
                    ConnectionKind::OracleNet => format!(
                        "{} {sign}{hours:02}:{minutes:02}",
                        at.format("%Y-%m-%d %H:%M:%S%.6f")
                    ),
                    ConnectionKind::Tds => format!(
                        "{}T{}{sign}{hours:02}:{minutes:02}",
                        at.format("%Y-%m-%d"),
                        clock(at)
                    ),
                    _ => format!(
                        "{} {}{sign}{hours:02}:{minutes:02}",
                        at.format("%Y-%m-%d"),
                        clock(at)
                    ),
                }
            };
            SqlParam::String(text)
        }
    }
}

/// What this database does with the data that a person should know first.
pub fn caveats(
    settings: &Settings,
    profiles: &[ColumnProfile],
    db: DatabaseType,
) -> Vec<DisplayMessage> {
    let mut out = Vec::new();
    let has_empty_text = settings.mapped().any(|(i, plan)| {
        plan.ty == ValueType::Text && profiles.get(i).is_some_and(|p| p.empties > 0)
    });
    if db.connection_kind() == ConnectionKind::OracleNet && has_empty_text {
        out.push(say(
            "workbench.staged_import.caveat.oracle_empty",
            "Oracle stores empty text as NULL, so the two cannot be told apart in the table.",
            &[],
        ));
    }
    if !has_transactions(db) {
        out.push(say(
            "workbench.staged_import.caveat.no_transactions",
            "{database} has no transactions here. If the connection drops during a chunk, SQLLY marks its rows as not certain and asks you to look.",
            &[("database", &db.display_name())],
        ));
    }
    let sqlite = matches!(
        db.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
    );
    if sqlite
        && settings
            .mapped()
            .any(|(_, plan)| plan.ty == ValueType::Decimal)
    {
        out.push(say(
            "workbench.staged_import.caveat.sqlite_decimal",
            "SQLite keeps about 15 digits of a decimal number. Choose text for a column that needs more.",
            &[],
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn column(name: &str, native: &str) -> TargetColumn {
        TargetColumn {
            name: name.into(),
            native: native.into(),
            nullable: true,
            fills_itself: false,
            identity: false,
        }
    }

    #[test]
    fn hostile_names_stay_inside_their_quotes() {
        let mut settings = Settings::default();
        settings.target.schema = "s\"x".into();
        settings.target.table = "t\"; DROP TABLE u; --".into();
        let mut plan = ColumnPlan::text("a");
        plan.target = Some("c\" int); --".into());
        settings.columns = vec![plan];
        let ddl = create_sql(&settings, DatabaseType::Postgres);
        assert!(
            ddl.starts_with("CREATE TABLE \"s\"\"x\".\"t\"\"; DROP TABLE u; --\" ("),
            "{ddl}"
        );
        let bound = bound_columns(&settings, DatabaseType::Postgres);
        assert_eq!(bound[0].quoted, "\"c\"\" int); --\"");
    }

    #[test]
    fn postgres_never_cuts_text_with_a_cast() {
        assert_eq!(
            bind(DatabaseType::Postgres, "character varying(5)", 1),
            "$1::text"
        );
        assert_eq!(
            bind(DatabaseType::Postgres, "numeric(9,2)", 2),
            "CAST($2::text AS numeric(9,2))"
        );
        assert_eq!(bind(DatabaseType::Oracle, "VARCHAR2(5)", 1), ":1");
        assert_eq!(
            bind(DatabaseType::Oracle, "NUMBER(9,2)", 1),
            "CAST(:1 AS NUMBER(9,2))"
        );
    }

    #[test]
    fn inserts_number_their_placeholders_across_rows() {
        let columns = [
            Bound {
                source: 0,
                quoted: "[a]".into(),
                native: "bigint".into(),
            },
            Bound {
                source: 1,
                quoted: "[b]".into(),
                native: "date".into(),
            },
        ];
        assert_eq!(
            insert_sql(DatabaseType::SqlServer, "[t]", &columns, 2, "x-1"),
            "INSERT INTO [t] ([a], [b]) VALUES (@P1, @P2), (@P3, @P4)"
        );
        assert_eq!(
            insert_sql(DatabaseType::ClickHouse, "`t`", &columns[..1], 1, "x-1"),
            "INSERT INTO `t` ([a]) SETTINGS async_insert = 0, \
             insert_deduplication_token = 'x-1' VALUES (?)"
        );
    }

    #[test]
    fn a_code_page_column_compares_before_it_stores() {
        let sql = bind(
            DatabaseType::SqlServer,
            "varchar(50) COLLATE Latin1_General_CI_AS",
            3,
        );
        assert!(
            sql.starts_with(
                "CASE WHEN CAST(CAST(@P3 COLLATE Latin1_General_CI_AS AS varchar(max)) \
                 AS nvarchar(max)) COLLATE Latin1_General_BIN2 = @P3 COLLATE Latin1_General_BIN2 "
            ),
            "{sql}"
        );
        assert_eq!(bind(DatabaseType::SqlServer, "nvarchar(50)", 3), "@P3");
        assert!(has_code_page("varchar(50)") && !has_code_page("nvarchar(50)"));
    }

    #[test]
    fn a_column_takes_the_limits_the_database_applies_without_a_word() {
        use DatabaseType::{ClickHouse, DuckDb, MySql, Oracle, Postgres, SqlServer, Sqlite};
        let fitted = |native: &str, db| {
            let profile = ColumnProfile::new("c");
            let mut plan = profile.suggest();
            fit_to(&mut plan, &column("c", native), &profile, db);
            plan
        };
        let precision = |native: &str, db| fitted(native, db).precision;
        assert_eq!(precision("datetime", MySql), Some((0, 0)));
        assert_eq!(precision("datetime(6)", MySql), Some((0, 6)));
        assert_eq!(precision("datetime2(3)", SqlServer), Some((0, 3)));
        assert_eq!(precision("smalldatetime", SqlServer), Some((0, 0)));
        assert_eq!(
            precision("timestamp(0) with time zone", Postgres),
            Some((0, 0))
        );
        assert_eq!(precision("DATE", Oracle), Some((0, 0)));
        assert_eq!(precision("text", Sqlite), None);
        assert_eq!(precision("bigint unsigned", MySql), Some((20, 0)));
        assert_eq!(precision("HUGEINT", DuckDb), Some((39, 0)));
        assert_eq!(
            precision("Nullable(Decimal(9, 2))", ClickHouse),
            Some((9, 2))
        );
        assert_eq!(
            precision("Nullable(DateTime64(3, 'UTC'))", ClickHouse),
            Some((0, 3))
        );
        assert_eq!(
            fitted("Nullable(Int8)", ClickHouse).range,
            Some((-128, 127))
        );
        assert_eq!(fitted("Date", ClickHouse).range, Some((0, 65_535 * 86_400)));

        let mut plan = ColumnPlan::text("at");
        plan.ty = ValueType::DateTime;
        let mut settings = Settings {
            columns: vec![plan],
            ..Settings::default()
        };
        assert!(limit_times(&mut settings, MySql));
        assert_eq!(settings.columns[0].precision, Some((0, 6)));
        assert!(!limit_times(&mut settings, MySql));
    }

    #[test]
    fn columns_match_by_name_and_take_the_tables_limits() {
        let mut profile = ColumnProfile::new("Order ID");
        profile.add(
            2,
            &super::super::Cell::Text("7".into()),
            &super::super::Rules::default(),
            false,
        );
        let other = ColumnProfile::new("extra");
        let mut settings = Settings {
            columns: vec![profile.suggest(), other.suggest()],
            ..Settings::default()
        };
        let mut needed = column("must", "int");
        needed.nullable = false;
        let shape = TargetShape {
            columns: vec![column("order_id", "smallint"), needed],
        };
        map_to_existing(
            &mut settings,
            &[profile, other],
            &shape,
            DatabaseType::Postgres,
        );
        assert_eq!(settings.columns[0].target.as_deref(), Some("order_id"));
        assert_eq!(settings.columns[0].range, Some((-32_768, 32_767)));
        assert_eq!(settings.columns[1].target, None);
        assert_eq!(unfilled(&settings, &shape), ["must"]);
    }

    #[test]
    fn types_that_share_a_name_are_told_apart() {
        use DatabaseType::{ClickHouse, DuckDb, MySql, Oracle, Postgres, SqlServer, Sqlite};
        let ty = value_type_of;
        assert_eq!(
            ty("timestamp without time zone", Postgres),
            Some(ValueType::DateTime)
        );
        assert_eq!(
            ty("timestamp with time zone", Postgres),
            Some(ValueType::DateTimeZone)
        );
        assert_eq!(ty("timestamp", SqlServer), None);
        assert_eq!(ty("DATE", Oracle), Some(ValueType::DateTime));
        assert_eq!(ty("tinyint(1)", MySql), Some(ValueType::Boolean));
        assert_eq!(ty("varbinary(20)", SqlServer), None);
        assert_eq!(ty("bigint unsigned", MySql), Some(ValueType::Decimal));
        assert_eq!(integer_range("tinyint", SqlServer), Some((0, 255)));
        assert_eq!(integer_range("tinyint", DuckDb), Some((-128, 127)));
        assert_eq!(integer_range("int8", Postgres), Some((i64::MIN, i64::MAX)));
        assert_eq!(integer_range("Int8", ClickHouse), Some((-128, 127)));
        assert_eq!(
            integer_range("int unsigned", MySql),
            Some((0, 4_294_967_295))
        );
        assert_eq!(integer_range("INTEGER", Sqlite), Some((i64::MIN, i64::MAX)));
    }

    #[test]
    fn dates_travel_in_a_form_the_server_reads_one_way() {
        let day = NaiveDate::from_ymd_opt(2024, 3, 4).unwrap();
        assert_eq!(
            param(Value::Date(day), "date", DatabaseType::SqlServer),
            SqlParam::String("20240304".into())
        );
        let at = day.and_hms_opt(1, 0, 0).unwrap();
        assert_eq!(
            param(
                Value::Zoned(at, 120),
                "timestamp with time zone",
                DatabaseType::Postgres
            ),
            SqlParam::String("2024-03-04 01:00:00+02:00".into())
        );
        assert_eq!(
            param(Value::Zoned(at, 120), "datetime", DatabaseType::MySql),
            SqlParam::String("2024-03-03 23:00:00".into())
        );
    }
}
