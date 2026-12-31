//! Moving a SQL Server, Azure SQL or Synapse database to a warehouse: what
//! differs, a translated script, and how to copy the rows.
//!
//! Types follow Microsoft's published map; the notes add the limits the map
//! leaves out (six fractional digits, UTF-8 bytes, 8,000 bytes, 16 MB).
//! <https://learn.microsoft.com/fabric/data-warehouse/migration-sql-server-planning>
//! <https://learn.microsoft.com/fabric/data-warehouse/data-types>

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, Column, Key, SqlType, Table};
use super::movement::cast_column;
use super::parse::{Parsed, parse_script};
use super::script::full_script;
use super::token::{comment, literal, quote, quote_pair};

const MAX_COLUMNS: usize = 1_024;
const MAX_NAME: usize = 128;

/// Where the database runs now. It decides which copy methods exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Origin {
    /// SQL Server 2022 or later, which can write Parquet itself.
    #[default]
    SqlServer2022,
    SqlServerOlder,
    AzureSqlDatabase,
    ManagedInstance,
    Synapse,
}

impl Origin {
    pub const ALL: [Origin; 5] = [
        Self::SqlServer2022,
        Self::SqlServerOlder,
        Self::AzureSqlDatabase,
        Self::ManagedInstance,
        Self::Synapse,
    ];

    /// `CREATE EXTERNAL TABLE AS SELECT` is there.
    pub fn writes_parquet(self) -> bool {
        matches!(
            self,
            Self::SqlServer2022 | Self::ManagedInstance | Self::Synapse
        )
    }
}

/// How much is left for a person to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Level {
    /// Not translated: it needs a decision or new code.
    Fix,
    /// Translated, but values or behavior can differ.
    Check,
    /// Translated without loss.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Issue {
    TypeMapped,
    TypeHasNoMatch,
    OffsetLost,
    FractionCut,
    /// UTF-8 needs up to three bytes for a character that took one unit.
    LengthInBytes,
    /// Longer than 8,000 bytes in UTF-8, so it becomes `varchar(max)`.
    BecomesMax,
    /// Large values stop at 16 MB.
    LargeValueLimit,
    PaddingLost,
    IdentitySeedLost,
    IdentityBecomesBigint,
    /// A foreign key column that points at such an identity column.
    ReferencesBigint,
    ComputedColumn,
    DefaultDropped,
    CheckDropped,
    ColumnOption,
    TableOption,
    KeyNotEnforced,
    KeyOnLargeColumn,
    CollationChanges,
    TooManyColumns,
    BadName,
    ObjectNotSupported,
    IndexNotNeeded,
    TriggerNotSupported,
    CodeToChange,
    NotRead,
}

impl Issue {
    /// The last part of the message key in the app.
    pub fn key(self) -> &'static str {
        match self {
            Self::TypeMapped => "type_mapped",
            Self::TypeHasNoMatch => "type_no_match",
            Self::OffsetLost => "offset_lost",
            Self::FractionCut => "fraction_cut",
            Self::LengthInBytes => "length_in_bytes",
            Self::BecomesMax => "becomes_max",
            Self::LargeValueLimit => "large_value_limit",
            Self::PaddingLost => "padding_lost",
            Self::IdentitySeedLost => "identity_seed_lost",
            Self::IdentityBecomesBigint => "identity_bigint",
            Self::ReferencesBigint => "references_bigint",
            Self::ComputedColumn => "computed_column",
            Self::DefaultDropped => "default_dropped",
            Self::CheckDropped => "check_dropped",
            Self::ColumnOption => "column_option",
            Self::TableOption => "table_option",
            Self::KeyNotEnforced => "key_not_enforced",
            Self::KeyOnLargeColumn => "key_on_large_column",
            Self::CollationChanges => "collation_changes",
            Self::TooManyColumns => "too_many_columns",
            Self::BadName => "bad_name",
            Self::ObjectNotSupported => "object_not_supported",
            Self::IndexNotNeeded => "index_not_needed",
            Self::TriggerNotSupported => "trigger_not_supported",
            Self::CodeToChange => "code_to_change",
            Self::NotRead => "not_read",
        }
    }

    /// The finding in English, for scripts, the command line and MCP.
    pub fn message(self) -> &'static str {
        match self {
            Self::TypeMapped => "The type is mapped to its warehouse type.",
            Self::TypeHasNoMatch => {
                "A warehouse has no type for this. The script stores it as text or bytes, or leaves it out."
            }
            Self::OffsetLost => {
                "The time zone offset is lost. Store it in a second column or convert to UTC first."
            }
            Self::FractionCut => "A warehouse keeps 6 fractional digits, so the seventh is lost.",
            Self::LengthInBytes => {
                "A warehouse counts UTF-8 bytes. nchar and nvarchar lengths are tripled to hold every character. char and varchar lengths are kept, so text with accents can be too long."
            }
            Self::BecomesMax => {
                "The text can need more than 8,000 bytes in UTF-8, so it becomes varchar(max)."
            }
            Self::LargeValueLimit => "Values larger than 16 MB do not fit.",
            Self::PaddingLost => {
                "Fixed-length bytes become variable: trailing zeros are not added."
            }
            Self::IdentitySeedLost => {
                "A warehouse chooses identity values itself. The seed and increment are not kept."
            }
            Self::IdentityBecomesBigint => "Identity columns must be bigint in a warehouse.",
            Self::ReferencesBigint => {
                "The foreign key points at an identity column that becomes bigint, but this column keeps its type, so a warehouse may refuse the key. Make this column bigint too."
            }
            Self::ComputedColumn => {
                "Computed columns are not supported. Put the expression in a view or in the load."
            }
            Self::DefaultDropped => {
                "Defaults are not supported. Set the value in the statements that insert rows."
            }
            Self::CheckDropped => "Check constraints are not supported. Test the rule in the load.",
            Self::ColumnOption => "This column option is not carried over.",
            Self::TableOption => {
                "This table option is not carried over. Consider CLUSTER BY for columns you filter on."
            }
            Self::KeyNotEnforced => {
                "The key is declared but not enforced. Check for duplicates after each load."
            }
            Self::KeyOnLargeColumn => {
                "The key uses a column that became varchar(max) or varbinary(max), so it is left out."
            }
            Self::CollationChanges => {
                "The collation is not one a warehouse has, or the script does not give it. Comparing and sorting can change."
            }
            Self::TooManyColumns => "A warehouse table holds at most 1,024 columns.",
            Self::BadName => {
                "The name is too long, has a slash, or ends in a period, which a warehouse refuses."
            }
            Self::ObjectNotSupported => "A warehouse does not have this kind of object.",
            Self::IndexNotNeeded => {
                "Indexes do not exist in a warehouse. Consider CLUSTER BY for columns you filter on."
            }
            Self::TriggerNotSupported => {
                "Triggers are not supported. Move the code into the procedure or pipeline that loads the table."
            }
            Self::CodeToChange => "This code does not run in a warehouse as it is.",
            Self::NotRead => "This statement could not be read, so it was not checked.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub object: String,
    /// Column, key or line, when the finding is about one.
    pub part: String,
    pub issue: Issue,
    pub level: Level,
    pub from: String,
    pub to: String,
}

/// What a type becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapped {
    /// `None` when nothing in a warehouse holds the value.
    pub ty: Option<SqlType>,
    pub issues: Vec<(Issue, Level)>,
}

fn text_of(units: Option<i32>, name: &str) -> Mapped {
    // A length left out means 1.
    let units = units.unwrap_or(1);
    let bytes = units.saturating_mul(3);
    let (ty, issue) = if units < 0 {
        (SqlType::sized("varchar", -1), Issue::LargeValueLimit)
    } else if bytes > 8_000 {
        (SqlType::sized("varchar", -1), Issue::BecomesMax)
    } else {
        (SqlType::sized(name, bytes), Issue::LengthInBytes)
    };
    Mapped {
        ty: Some(ty),
        issues: vec![(issue, Level::Check)],
    }
}

/// The warehouse type for a source type.
pub fn map_type(ty: &SqlType) -> Mapped {
    let done = |to: SqlType| Mapped {
        ty: Some(to),
        issues: vec![(Issue::TypeMapped, Level::Done)],
    };
    let same = |to: SqlType| Mapped {
        ty: Some(to),
        issues: Vec::new(),
    };
    let check = |to: SqlType, issue| Mapped {
        ty: Some(to),
        issues: vec![(issue, Level::Check)],
    };
    // A precision left out means 7 in SQL Server.
    let digits = ty.scale.unwrap_or(7);
    match ty.name.as_str() {
        "bit" | "smallint" | "int" | "bigint" | "real" | "date" | "uniqueidentifier" => {
            same(ty.clone())
        }
        "integer" => same(SqlType::plain("int")),
        "float" => same(match ty.precision {
            Some(p) if p <= 24 => SqlType::plain("real"),
            _ => SqlType::plain("float"),
        }),
        "decimal" | "numeric" | "dec" => same(SqlType::decimal(
            ty.precision.unwrap_or(18),
            ty.scale.unwrap_or(0),
        )),
        "tinyint" => done(SqlType::plain("smallint")),
        "money" => done(SqlType::decimal(19, 4)),
        "smallmoney" => done(SqlType::decimal(10, 4)),
        // datetime keeps three digits, smalldatetime whole minutes.
        "datetime" => done(SqlType::fractional("datetime2", 3)),
        "smalldatetime" => done(SqlType::fractional("datetime2", 0)),
        "datetime2" | "time" => {
            let to = SqlType::fractional(&ty.name, digits.min(6));
            if digits > 6 {
                check(to, Issue::FractionCut)
            } else {
                same(to)
            }
        }
        "datetimeoffset" => {
            let mut m = check(
                SqlType::fractional("datetime2", digits.min(6)),
                Issue::OffsetLost,
            );
            if digits > 6 {
                m.issues.push((Issue::FractionCut, Level::Check));
            }
            m
        }
        "char" => same(SqlType::sized("char", ty.length.unwrap_or(1))),
        "varchar" if ty.is_max() => check(ty.clone(), Issue::LargeValueLimit),
        "varchar" => same(SqlType::sized("varchar", ty.length.unwrap_or(1))),
        "nchar" => text_of(ty.length, "char"),
        "nvarchar" => text_of(ty.length, "varchar"),
        "sysname" => text_of(Some(128), "varchar"),
        "text" | "ntext" => check(SqlType::sized("varchar", -1), Issue::LargeValueLimit),
        "image" => check(SqlType::sized("varbinary", -1), Issue::LargeValueLimit),
        "binary" => check(
            SqlType::sized("varbinary", ty.length.unwrap_or(1)),
            Issue::PaddingLost,
        ),
        "varbinary" if ty.is_max() => check(ty.clone(), Issue::LargeValueLimit),
        "varbinary" => same(SqlType::sized("varbinary", ty.length.unwrap_or(1))),
        "json" | "xml" => Mapped {
            ty: Some(SqlType::sized("varchar", -1)),
            issues: vec![(Issue::TypeHasNoMatch, Level::Fix)],
        },
        "geography" | "geometry" => Mapped {
            ty: Some(SqlType::sized("varbinary", -1)),
            issues: vec![(Issue::TypeHasNoMatch, Level::Fix)],
        },
        _ => Mapped {
            ty: None,
            issues: vec![(Issue::TypeHasNoMatch, Level::Fix)],
        },
    }
}

/// The two collations a warehouse can have.
fn warehouse_collation(name: &str) -> bool {
    name.eq_ignore_ascii_case("Latin1_General_100_BIN2_UTF8")
        || name.eq_ignore_ascii_case("Latin1_General_100_CI_AS_KS_WS_SC_UTF8")
}

fn bad_name(name: &str) -> bool {
    name.chars().count() > MAX_NAME || name.contains(['/', '\\']) || name.ends_with('.')
}

/// The result of reading a source script.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Migration {
    pub source: Catalog,
    /// What the warehouse gets.
    pub target: Catalog,
    /// Worst first.
    pub findings: Vec<Finding>,
}

/// A line of code a linter objects to: where, and why.
pub type CodeNote = (usize, String);

/// Reads a script and works out the move. `lint` checks the code of views,
/// functions and procedures, so the rules live with the T-SQL linter.
pub fn analyze(sql: &str, lint: &dyn Fn(&str) -> Vec<CodeNote>) -> Migration {
    let Parsed { catalog, skipped } = parse_script(sql);
    let mut findings = Vec::new();
    let mut target = Catalog::default();
    for t in &catalog.tables {
        target.tables.push(translate_table(t, &mut findings));
    }
    for t in &target.tables {
        for f in &t.foreign_keys {
            let Some(parent) = catalog.table(&f.ref_schema, &f.ref_table) else {
                continue;
            };
            let primary = parent.primary_key.as_ref().map(|k| k.columns.as_slice());
            let keys = if f.ref_columns.is_empty() {
                primary.unwrap_or_default()
            } else {
                f.ref_columns.as_slice()
            };
            for (name, key) in f.columns.iter().zip(keys) {
                let widened = parent
                    .column(key)
                    .is_some_and(|c| c.identity && c.ty.name != "bigint");
                if let Some(c) = t.column(name)
                    && widened
                    && c.ty.name != "bigint"
                {
                    findings.push(Finding {
                        object: t.full_name(),
                        part: c.name.clone(),
                        issue: Issue::ReferencesBigint,
                        level: Level::Check,
                        from: c.ty.render(),
                        to: "bigint".into(),
                    });
                }
            }
        }
    }
    let mut note = |object: String, part: String, issue, level, from: String| {
        findings.push(Finding {
            object,
            part,
            issue,
            level,
            from,
            to: String::new(),
        });
    };
    for m in &catalog.modules {
        if m.kind == super::catalog::ModuleKind::Trigger {
            note(
                m.full_name(),
                String::new(),
                Issue::TriggerNotSupported,
                Level::Fix,
                "TRIGGER".into(),
            );
            continue;
        }
        for (line, message) in lint(m.definition.as_deref().unwrap_or_default()) {
            note(
                m.full_name(),
                line.to_string(),
                Issue::CodeToChange,
                Level::Fix,
                message,
            );
        }
        target.modules.push(m.clone());
    }
    for o in &catalog.others {
        let (issue, level) = match o.kind.as_str() {
            "INDEX" => (Issue::IndexNotNeeded, Level::Check),
            // Statistics are created by the warehouse; roles and users come
            // from Entra ID and workspace roles.
            "STATISTICS" => (Issue::ObjectNotSupported, Level::Check),
            _ => (Issue::ObjectNotSupported, Level::Fix),
        };
        note(o.name.clone(), String::new(), issue, level, o.kind.clone());
    }
    for s in &skipped {
        note(
            s.clone(),
            String::new(),
            Issue::NotRead,
            Level::Fix,
            String::new(),
        );
    }
    findings.sort_by_key(|f| f.level);
    Migration {
        source: catalog,
        target,
        findings,
    }
}

fn translate_table(t: &Table, findings: &mut Vec<Finding>) -> Table {
    let object = t.full_name();
    let mut note = |part: &str, issue, level, from: String, to: String| {
        findings.push(Finding {
            object: object.clone(),
            part: part.to_string(),
            issue,
            level,
            from,
            to,
        });
    };
    let mut out = Table {
        schema: t.schema.clone(),
        name: t.name.clone(),
        foreign_keys: t.foreign_keys.clone(),
        cluster_by: t.cluster_by.clone(),
        ..Table::default()
    };
    if t.columns.len() > MAX_COLUMNS {
        note(
            "",
            Issue::TooManyColumns,
            Level::Fix,
            t.columns.len().to_string(),
            MAX_COLUMNS.to_string(),
        );
    }
    if bad_name(&t.name) {
        note(
            "",
            Issue::BadName,
            Level::Fix,
            t.name.clone(),
            String::new(),
        );
    }
    for c in &t.columns {
        if bad_name(&c.name) {
            note(
                &c.name,
                Issue::BadName,
                Level::Fix,
                c.name.clone(),
                String::new(),
            );
        }
        if let Some(expression) = &c.computed {
            note(
                &c.name,
                Issue::ComputedColumn,
                Level::Fix,
                expression.clone(),
                String::new(),
            );
            continue;
        }
        let mut mapped = map_type(&c.ty);
        if c.identity {
            if c.ty.name != "bigint" {
                note(
                    &c.name,
                    Issue::IdentityBecomesBigint,
                    Level::Check,
                    c.ty.render(),
                    "bigint".into(),
                );
            }
            mapped = Mapped {
                ty: Some(SqlType::plain("bigint")),
                issues: Vec::new(),
            };
            if let Some((seed, step)) = c.identity_seed
                && (seed, step) != (1, 1)
            {
                note(
                    &c.name,
                    Issue::IdentitySeedLost,
                    Level::Check,
                    format!("IDENTITY({seed},{step})"),
                    "IDENTITY".into(),
                );
            }
        }
        let to = mapped.ty.as_ref().map(SqlType::render).unwrap_or_default();
        for (issue, level) in &mapped.issues {
            note(&c.name, *issue, *level, c.ty.render(), to.clone());
        }
        // One byte a character in most source collations, up to three here.
        let utf8 = c
            .collation
            .as_ref()
            .is_some_and(|c| c.to_ascii_uppercase().ends_with("_UTF8"));
        if matches!(c.ty.name.as_str(), "char" | "varchar") && !c.ty.is_max() && !utf8 {
            note(
                &c.name,
                Issue::LengthInBytes,
                Level::Check,
                c.ty.render(),
                to.clone(),
            );
        }
        if let Some(value) = &c.default {
            note(
                &c.name,
                Issue::DefaultDropped,
                Level::Fix,
                value.clone(),
                String::new(),
            );
        }
        for option in &c.options {
            note(
                &c.name,
                Issue::ColumnOption,
                Level::Check,
                option.clone(),
                String::new(),
            );
        }
        if let Some(collation) = &c.collation
            && !warehouse_collation(collation)
        {
            note(
                &c.name,
                Issue::CollationChanges,
                Level::Check,
                collation.clone(),
                String::new(),
            );
        }
        if let Some(ty) = mapped.ty {
            out.columns.push(Column {
                name: c.name.clone(),
                ty,
                nullable: c.nullable,
                identity: c.identity,
                collation: c.collation.clone().filter(|c| warehouse_collation(c)),
                ..Column::default()
            });
        }
    }
    // Without COLLATE a column has the source database's collation, which a
    // script does not show. One finding for the whole table.
    let unknown: Vec<&str> = t
        .columns
        .iter()
        .filter(|c| c.computed.is_none() && c.collation.is_none())
        .filter(|c| {
            matches!(
                c.ty.name.as_str(),
                "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "sysname"
            )
        })
        .map(|c| c.name.as_str())
        .collect();
    if !unknown.is_empty() {
        note(
            &unknown.join(", "),
            Issue::CollationChanges,
            Level::Check,
            String::new(),
            String::new(),
        );
    }
    for text in &t.checks {
        note(
            "",
            Issue::CheckDropped,
            Level::Fix,
            text.clone(),
            String::new(),
        );
    }
    for option in &t.options {
        let issue = if option == "INDEX" {
            Issue::IndexNotNeeded
        } else {
            Issue::TableOption
        };
        note("", issue, Level::Check, option.clone(), String::new());
    }
    // A key needs all its columns, in types a key can use.
    let usable = |columns: &[String]| {
        columns
            .iter()
            .all(|c| out.column(c).is_some_and(|c| !c.ty.is_max()))
    };
    let mut keep = |k: &Key, word: &str| {
        let ok = usable(&k.columns);
        note(
            &k.name,
            if ok {
                Issue::KeyNotEnforced
            } else {
                Issue::KeyOnLargeColumn
            },
            if ok { Level::Check } else { Level::Fix },
            format!("{word} ({})", k.columns.join(", ")),
            String::new(),
        );
        ok
    };
    let primary = t.primary_key.clone().filter(|k| keep(k, "PRIMARY KEY"));
    let uniques: Vec<Key> = t
        .uniques
        .iter()
        .filter(|k| keep(k, "UNIQUE"))
        .cloned()
        .collect();
    let foreign: Vec<_> = t
        .foreign_keys
        .iter()
        .filter(|f| {
            keep(
                &Key {
                    name: f.name.clone(),
                    columns: f.columns.clone(),
                },
                "FOREIGN KEY",
            )
        })
        .cloned()
        .collect();
    out.primary_key = primary;
    out.uniques = uniques;
    out.foreign_keys = foreign;
    out
}

impl Migration {
    /// How many findings there are at each level: fix, check, done.
    pub fn counts(&self) -> (usize, usize, usize) {
        let of = |level| self.findings.iter().filter(|f| f.level == level).count();
        (of(Level::Fix), of(Level::Check), of(Level::Done))
    }

    /// The warehouse script, with the open fixes of each object as comments
    /// at the top.
    pub fn script(&self) -> String {
        let mut out = String::from("-- Translated for a Fabric warehouse. Not run.\n");
        let open: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|f| f.level == Level::Fix)
            .collect();
        if !open.is_empty() {
            out.push_str(&format!("-- {} things to fix by hand:\n", open.len()));
        }
        for f in open {
            let part = if f.part.is_empty() {
                String::new()
            } else {
                format!(" [{}]", f.part)
            };
            out.push_str(&format!(
                "--   {}{}: {} {}\n",
                comment(&f.object),
                comment(&part),
                f.issue.message(),
                comment(&f.from)
            ));
        }
        out.push('\n');
        out.push_str(&full_script(&self.target, &[]));
        out
    }

    /// The fix list as Markdown, by object.
    pub fn report(&self) -> String {
        let cell = |text: &str| text.replace('|', "\\|").replace(['\r', '\n'], " ");
        let (fix, check, done) = self.counts();
        let mut out = format!(
            "# Move to a Fabric warehouse\n\n{} tables, {} views, functions and procedures. To fix: {fix}. To check: {check}. Translated: {done}.\n\n| Object | Part | Level | From | To | Note |\n|---|---|---|---|---|---|\n",
            self.source.tables.len(),
            self.source.modules.len()
        );
        for f in &self.findings {
            out.push_str(&format!(
                "| {} | {} | {:?} | {} | {} | {} |\n",
                cell(&f.object),
                cell(&f.part),
                f.level,
                cell(&f.from),
                cell(&f.to),
                f.issue.message()
            ));
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CopyMethod {
    /// A pipeline Copy activity, split on a column.
    PartitionedCopy,
    /// The same without a column to split on: one stream.
    SingleCopy,
    /// `CREATE EXTERNAL TABLE AS SELECT` to Parquet, then `COPY INTO`.
    ParquetThenCopyInto,
}

/// How to move one table's rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyStep {
    pub table: String,
    pub methods: Vec<CopyMethod>,
    /// The column to split a Copy activity on.
    pub split_on: Option<String>,
    pub script: String,
}

fn splits(c: &Column) -> bool {
    matches!(
        c.ty.name.as_str(),
        "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "date"
            | "datetime"
            | "smalldatetime"
            | "datetime2"
    ) && c.computed.is_none()
}

/// The column a Copy activity can split into ranges: the first key column
/// when it is a number or a date, else an identity, else a date, else none.
fn split_column(t: &Table) -> Option<&Column> {
    let key = t
        .primary_key
        .as_ref()
        .and_then(|k| k.columns.first())
        .and_then(|c| t.column(c));
    key.filter(|c| splits(c))
        .or_else(|| t.columns.iter().find(|c| c.identity && splits(c)))
        .or_else(|| {
            t.columns
                .iter()
                .find(|c| splits(c) && c.ty.name.contains("date") && !c.nullable)
        })
}

/// Copy guidance per table. Sizes are not in a script, so both methods are
/// given where the source has both; Microsoft advises the Copy activity for
/// small tables and Parquet with `COPY INTO` for the best throughput.
/// <https://learn.microsoft.com/fabric/data-warehouse/migration-synapse-dedicated-sql-pool-methods>
pub fn copy_steps(m: &Migration, origin: Origin) -> Vec<CopyStep> {
    m.source
        .tables
        .iter()
        .map(|t| {
            let split = split_column(t);
            let mut methods = vec![if split.is_some() {
                CopyMethod::PartitionedCopy
            } else {
                CopyMethod::SingleCopy
            }];
            if origin.writes_parquet() {
                methods.push(CopyMethod::ParquetThenCopyInto);
            }
            CopyStep {
                table: t.full_name(),
                methods,
                split_on: split.map(|c| c.name.clone()),
                script: copy_script(t, split, origin),
            }
        })
        .collect()
}

/// A select that hands over values the warehouse type can hold.
fn source_select(t: &Table) -> String {
    let columns: Vec<String> = t
        .columns
        .iter()
        .filter(|c| c.computed.is_none())
        .filter_map(|c| {
            let to = map_type(&c.ty).ty?;
            let name = quote(&c.name);
            Some(match c.ty.name.as_str() {
                // The instant in UTC; the offset itself is not kept.
                "datetimeoffset" => format!(
                    "CAST(SWITCHOFFSET({name}, '+00:00') AS {}) AS {name}",
                    to.render()
                ),
                "geography" | "geometry" => format!("{name}.STAsBinary() AS {name}"),
                // The source keeps its Unicode type; Parquet stores UTF-8.
                "nvarchar" | "nchar" | "varchar" | "char" | "sysname" => name,
                "text" => format!("CAST({name} AS varchar(max)) AS {name}"),
                "ntext" | "xml" | "json" => format!("CAST({name} AS nvarchar(max)) AS {name}"),
                _ if to == c.ty => name,
                _ => cast_column(&c.name, &to.render()),
            })
        })
        .collect();
    format!(
        "SELECT {}\nFROM {}",
        if columns.is_empty() {
            "*".to_string()
        } else {
            columns.join(", ")
        },
        quote_pair(&t.schema, &t.name)
    )
}

fn copy_script(t: &Table, split: Option<&Column>, origin: Origin) -> String {
    let name = quote_pair(&t.schema, &t.name);
    let select = source_select(t);
    let mut out = format!(
        "-- {}\n-- Method 1: a pipeline Copy activity. Use this query as its source.\n{select};\n",
        comment(&name)
    );
    match split {
        Some(c) => out.push_str(&format!(
            "-- Partition option: dynamic range, on {}. Its bounds:\nSELECT MIN({1}) AS lower_bound, MAX({1}) AS upper_bound FROM {name};\n",
            comment(&quote(&c.name)),
            quote(&c.name)
        )),
        None => out.push_str(
            "-- No number or date column to split on, so the copy runs as one stream.\n",
        ),
    }
    // Identity values that were copied in are not known to the counter.
    let after = if t.columns.iter().any(|c| c.identity) {
        format!(
            "DBCC CHECKIDENT ({}, RESEED);\n",
            literal(&quote_pair(&t.schema, &t.name))
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "-- Run this on both sides after either method. The counts must be equal.\nSELECT COUNT_BIG(*) AS row_count FROM {name};\n"
    ));
    if !after.is_empty() {
        out.push_str(&format!(
            "-- After either method, in the warehouse, or new rows can get values that are taken:\n{after}"
        ));
    }
    if !origin.writes_parquet() {
        return out;
    }
    let folder = format!("{}.{}", t.schema, t.name).replace(['/', '\\', '\''], "_");
    let export = quote_pair(&t.schema, &format!("{}__export", t.name));
    out.push_str(&format!(
        "\n-- Method 2, step 1, in the source: write Parquet files.\n\
         -- Create the data source and the file format once; replace the names below with yours.\n\
         CREATE EXTERNAL TABLE {export}\nWITH (\n    LOCATION = {},\n    DATA_SOURCE = [your_data_source],\n    FILE_FORMAT = [your_parquet_format]\n)\nAS\n{select};\n",
        literal(&format!("/{folder}/"))
    ));
    out.push_str(&format!(
        "\n-- Method 2, step 2, in the warehouse, after its table exists.\n\
         COPY INTO {name}\nFROM {}\nWITH (\n    FILE_TYPE = 'PARQUET'{}\n);\n",
        literal(&format!(
            "https://<account>.dfs.core.windows.net/<container>/{folder}/*.parquet"
        )),
        if t.columns.iter().any(|c| c.identity) {
            ",\n    IDENTITY_INSERT = 'ON'"
        } else {
            ""
        }
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped(sql: &str) -> (String, Vec<Issue>) {
        let c = parse_script(&format!("CREATE TABLE t (a {sql})")).catalog;
        let m = map_type(&c.tables[0].columns[0].ty);
        (
            m.ty.map(|t| t.render()).unwrap_or_default(),
            m.issues.iter().map(|(i, _)| *i).collect(),
        )
    }

    #[test]
    fn types_follow_the_published_map_with_limits() {
        for (from, to) in [
            ("money", "decimal(19,4)"),
            ("smallmoney", "decimal(10,4)"),
            ("tinyint", "smallint"),
            ("datetime", "datetime2(3)"),
            ("smalldatetime", "datetime2(0)"),
            ("datetime2", "datetime2(6)"),
            ("datetime2(3)", "datetime2(3)"),
            ("time", "time(6)"),
            ("datetimeoffset(4)", "datetime2(4)"),
            ("nvarchar(50)", "varchar(150)"),
            ("nvarchar(4000)", "varchar(max)"),
            ("nvarchar(max)", "varchar(max)"),
            ("nchar(10)", "char(30)"),
            ("nchar(4000)", "varchar(max)"),
            ("binary(8)", "varbinary(8)"),
            ("image", "varbinary(max)"),
            ("text", "varchar(max)"),
            ("decimal", "decimal(18,0)"),
            ("float(20)", "real"),
            ("sql_variant", ""),
            ("dbo.Flag", ""),
        ] {
            assert_eq!(mapped(from).0, to, "{from}");
        }
    }

    #[test]
    fn losses_are_named() {
        assert_eq!(
            mapped("datetimeoffset").1,
            [Issue::OffsetLost, Issue::FractionCut]
        );
        assert_eq!(mapped("nvarchar(9)").1, [Issue::LengthInBytes]);
        assert_eq!(mapped("nvarchar(2667)").1, [Issue::BecomesMax]);
        assert_eq!(mapped("xml").1, [Issue::TypeHasNoMatch]);
        assert!(mapped("int").1.is_empty());
    }

    #[test]
    fn every_target_type_is_one_a_warehouse_has() {
        for name in [
            "bit",
            "tinyint",
            "smallint",
            "int",
            "bigint",
            "decimal(38,10)",
            "money",
            "smallmoney",
            "float",
            "real",
            "date",
            "time(7)",
            "datetime",
            "smalldatetime",
            "datetime2(7)",
            "datetimeoffset(7)",
            "char(8000)",
            "varchar(8000)",
            "varchar(max)",
            "nchar(100)",
            "nvarchar(4000)",
            "text",
            "ntext",
            "image",
            "binary(10)",
            "varbinary(max)",
            "uniqueidentifier",
            "xml",
            "json",
            "geography",
            "sysname",
        ] {
            let c = parse_script(&format!("CREATE TABLE t (a {name})")).catalog;
            let ty = map_type(&c.tables[0].columns[0].ty).ty.unwrap();
            assert_eq!(super::super::script::type_problem(&ty), None, "{name}");
        }
    }

    const SOURCE: &str = "CREATE TABLE dbo.Orders (
            Id int IDENTITY(100,1) NOT NULL PRIMARY KEY,
            Code nvarchar(max) UNIQUE,
            At datetimeoffset NOT NULL DEFAULT sysdatetimeoffset(),
            Total AS (1 + 1),
            Shape geography)
        GO
        CREATE INDEX IX ON dbo.Orders (At)
        CREATE SEQUENCE dbo.S
        GO
        CREATE TRIGGER dbo.T ON dbo.Orders AFTER INSERT AS SELECT 1
        GO
        CREATE VIEW dbo.V AS SELECT 1 AS a FOR XML PATH";

    #[test]
    fn nothing_that_needs_work_is_left_out() {
        let sql = SOURCE.replace("        GO", "GO");
        let m = analyze(&sql, &|text| {
            if text.contains("FOR XML") {
                vec![(1, "FOR XML".into())]
            } else {
                Vec::new()
            }
        });
        let fixes: Vec<Issue> = m
            .findings
            .iter()
            .filter(|f| f.level == Level::Fix)
            .map(|f| f.issue)
            .collect();
        for issue in [
            Issue::ComputedColumn,
            Issue::DefaultDropped,
            Issue::TypeHasNoMatch,
            Issue::KeyOnLargeColumn,
            Issue::ObjectNotSupported,
            Issue::TriggerNotSupported,
            Issue::CodeToChange,
        ] {
            assert!(fixes.contains(&issue), "{issue:?} in {fixes:?}");
        }
        let script = m.script();
        assert!(script.contains("[Id] bigint IDENTITY NOT NULL"));
        assert!(!script.contains("[Total]") || script.contains("[Total]:"));
        assert!(!script.contains("UNIQUE NONCLUSTERED"));
        assert!(!script.contains("CREATE TRIGGER"));
    }

    #[test]
    fn a_key_to_an_identity_that_became_bigint_is_named() {
        let m = analyze(
            "CREATE TABLE a (id int IDENTITY PRIMARY KEY);
             CREATE TABLE b (a_id int REFERENCES a (id), c_id bigint REFERENCES a);
             CREATE TABLE d (a_id int REFERENCES a);",
            &|_| Vec::new(),
        );
        let found: Vec<String> = m
            .findings
            .iter()
            .filter(|f| f.issue == Issue::ReferencesBigint)
            .map(|f| format!("{}.{}", f.object, f.part))
            .collect();
        assert_eq!(found, ["dbo.b.a_id", "dbo.d.a_id"]);
    }

    #[test]
    fn text_that_can_overflow_or_sort_differently_is_named() {
        let m = analyze(
            "CREATE TABLE a (p varchar(10), q char(5) COLLATE Latin1_General_100_BIN2_UTF8, r int)",
            &|_| Vec::new(),
        );
        let parts = |issue: Issue| -> Vec<&str> {
            m.findings
                .iter()
                .filter(|f| f.issue == issue)
                .map(|f| f.part.as_str())
                .collect()
        };
        assert_eq!(parts(Issue::LengthInBytes), ["p"]);
        assert_eq!(parts(Issue::CollationChanges), ["p"]);
    }

    #[test]
    fn a_copy_ends_with_counts_and_a_reseed() {
        let m = analyze(
            "CREATE TABLE a (x int IDENTITY); CREATE TABLE b (x int)",
            &|_| Vec::new(),
        );
        for origin in Origin::ALL {
            let steps = copy_steps(&m, origin);
            assert!(
                steps[0]
                    .script
                    .contains("DBCC CHECKIDENT ('[dbo].[a]', RESEED);")
            );
            assert!(!steps[1].script.contains("CHECKIDENT"));
            assert!(steps[1].script.contains("COUNT_BIG(*)"));
        }
    }

    #[test]
    fn the_copy_method_depends_on_the_source() {
        let m = analyze(&SOURCE.replace("        GO", "GO"), &|_| Vec::new());
        let step = &copy_steps(&m, Origin::Synapse)[0];
        assert_eq!(step.split_on.as_deref(), Some("Id"));
        assert_eq!(
            step.methods,
            [CopyMethod::PartitionedCopy, CopyMethod::ParquetThenCopyInto]
        );
        assert!(step.script.contains("SWITCHOFFSET([At], '+00:00')"));
        assert!(step.script.contains("IDENTITY_INSERT = 'ON'"));
        let step = &copy_steps(&m, Origin::AzureSqlDatabase)[0];
        assert_eq!(step.methods, [CopyMethod::PartitionedCopy]);
        assert!(!step.script.contains("EXTERNAL TABLE"));
    }
}
