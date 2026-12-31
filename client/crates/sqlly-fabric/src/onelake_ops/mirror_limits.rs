//! What stops a source from being mirrored, or leaves part of it out.
//!
//! The source has to be asked, so [`source_check_sql`] gives a script that
//! only reads catalog views and [`evaluate`] judges the rows it returns. The
//! rules differ per source: SQL Server 2016 to 2022 needs change data
//! capture, while the others refuse a database that has it.
//!
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/azure-sql-database-limitations>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/sql-server-limitations>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/azure-sql-managed-instance-limitations>

use serde::Serialize;

use crate::rest::ApiError;

/// Tables one mirrored database can hold.
pub const MAX_MIRRORED_TABLES: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MirrorSource {
    AzureSqlDatabase,
    AzureSqlManagedInstance,
    SqlServer2025,
    /// SQL Server 2016 to 2022.
    SqlServerOlder,
}

impl MirrorSource {
    pub const ALL: [Self; 4] = [
        Self::AzureSqlDatabase,
        Self::AzureSqlManagedInstance,
        Self::SqlServer2025,
        Self::SqlServerOlder,
    ];

    /// From `properties.source.type` in a mirror's definition. `None` for a
    /// source whose limits are not checked here.
    pub fn from_definition_type(s: &str) -> Option<Self> {
        match s {
            "AzureSqlDatabase" => Some(Self::AzureSqlDatabase),
            "AzureSqlMI" => Some(Self::AzureSqlManagedInstance),
            "SqlServer2025" => Some(Self::SqlServer2025),
            "MSSQL" => Some(Self::SqlServerOlder),
            _ => None,
        }
    }

    pub fn product_name(self) -> &'static str {
        match self {
            Self::AzureSqlDatabase => "Azure SQL Database",
            Self::AzureSqlManagedInstance => "Azure SQL Managed Instance",
            Self::SqlServer2025 => "SQL Server 2025",
            Self::SqlServerOlder => "SQL Server 2016 to 2022",
        }
    }

    pub fn docs_url(self) -> &'static str {
        match self {
            Self::AzureSqlDatabase => {
                "https://learn.microsoft.com/en-us/fabric/mirroring/azure-sql-database-limitations"
            }
            Self::AzureSqlManagedInstance => {
                "https://learn.microsoft.com/en-us/fabric/mirroring/azure-sql-managed-instance-limitations"
            }
            Self::SqlServer2025 | Self::SqlServerOlder => {
                "https://learn.microsoft.com/en-us/fabric/mirroring/sql-server-limitations"
            }
        }
    }
}

/// The script's columns, in order.
pub const CHECK_COLUMNS: [&str; 6] = [
    "scope",
    "schema_name",
    "table_name",
    "column_name",
    "fact",
    "value",
];

/// The database rows the script always returns.
const DATABASE_FACTS: [&str; 4] = ["cdc", "replication", "delayed_durability", "table_count"];

/// A read-only script for the source database. It returns
/// [`CHECK_COLUMNS`], one row per fact that matters.
pub fn source_check_sql(source: MirrorSource) -> String {
    // sys.tables has no graph columns in SQL Server 2016 and no ledger
    // columns before 2022, and naming a missing column fails the script.
    let newer_facts = match source {
        MirrorSource::SqlServerOlder => "",
        _ => {
            "\n    UNION ALL SELECT 'graph' WHERE t.is_node = 1 OR t.is_edge = 1\n    UNION ALL SELECT 'ledger_history' WHERE t.ledger_type = 1"
        }
    };
    format!(
        "-- Checks this database against the limits of Fabric mirroring from {name}.
-- Reads catalog views only.
SELECT 'database' AS scope, CAST(NULL AS sysname) AS schema_name, CAST(NULL AS sysname) AS table_name,
       CAST(NULL AS sysname) AS column_name, f.fact, CAST(f.value AS nvarchar(200)) AS value
FROM sys.databases AS d
CROSS APPLY (VALUES
    ('cdc', CAST(d.is_cdc_enabled AS int)),
    ('replication', CASE WHEN d.is_published = 1 OR d.is_merge_published = 1 THEN 1 ELSE 0 END),
    ('delayed_durability', CASE WHEN d.delayed_durability = 0 THEN 0 ELSE 1 END),
    ('table_count', (SELECT COUNT(*) FROM sys.tables WHERE is_ms_shipped = 0))
) AS f(fact, value)
WHERE d.database_id = DB_ID()
UNION ALL
SELECT 'table', s.name, t.name, NULL, f.fact, N'1'
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
CROSS APPLY (
    SELECT 'no_primary_key' AS fact WHERE NOT EXISTS (
        SELECT 1 FROM sys.indexes AS i WHERE i.object_id = t.object_id AND i.is_primary_key = 1)
    UNION ALL SELECT 'clustered_columnstore' WHERE EXISTS (
        SELECT 1 FROM sys.indexes AS i WHERE i.object_id = t.object_id AND i.type = 5)
    UNION ALL SELECT 'temporal_history' WHERE t.temporal_type = 1
    UNION ALL SELECT 'in_memory' WHERE t.is_memory_optimized = 1
    UNION ALL SELECT 'external' WHERE t.is_external = 1{newer_facts}
) AS f
WHERE t.is_ms_shipped = 0
UNION ALL
SELECT 'column', s.name, t.name, c.name,
       CASE WHEN k.column_id IS NULL THEN 'type' ELSE 'key_type' END,
       CASE WHEN c.is_computed = 1 THEN N'computed'
            WHEN c.encryption_type IS NOT NULL THEN N'encrypted'
            WHEN ty.is_user_defined = 1 THEN N'user_defined'
            WHEN ty.name IN ('datetime2', 'datetimeoffset', 'time') THEN CONCAT(ty.name, N'(', c.scale, N')')
            WHEN ty.name IN ('varchar', 'nvarchar', 'varbinary') THEN CONCAT(ty.name, N'(max)')
            ELSE ty.name END
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
JOIN sys.columns AS c ON c.object_id = t.object_id
JOIN sys.types AS ty ON ty.user_type_id = c.user_type_id
LEFT JOIN (
    SELECT ic.object_id, ic.column_id
    FROM sys.index_columns AS ic
    JOIN sys.indexes AS i ON i.object_id = ic.object_id AND i.index_id = ic.index_id
    WHERE ic.is_included_column = 0
      AND (i.is_primary_key = 1
           OR (i.type = 1 AND NOT EXISTS (
               SELECT 1 FROM sys.indexes AS p WHERE p.object_id = i.object_id AND p.is_primary_key = 1)))
) AS k ON k.object_id = c.object_id AND k.column_id = c.column_id
WHERE t.is_ms_shipped = 0
  AND (c.is_computed = 1
       OR c.encryption_type IS NOT NULL
       OR ty.is_user_defined = 1
       OR ty.name IN ('image', 'text', 'ntext', 'xml', 'timestamp', 'sql_variant', 'geometry', 'geography', 'hierarchyid', 'json', 'vector')
       OR (ty.name IN ('datetime2', 'datetimeoffset', 'time') AND c.scale = 7)
       OR (ty.name IN ('varchar', 'nvarchar', 'varbinary') AND c.max_length = -1));
",
        name = source.product_name()
    )
}

/// One row of the script's result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceFact {
    pub scope: String,
    pub schema: String,
    pub table: String,
    pub column: String,
    pub fact: String,
    pub value: String,
}

/// Reads the script's result as copied from a grid: tab, comma or semicolon
/// separated, with or without the header row, any line ending.
pub fn parse_facts(text: &str) -> Result<Vec<SourceFact>, ApiError> {
    let text = text.trim_start_matches('\u{FEFF}');
    let first = text.lines().next().unwrap_or_default();
    let delimiter = ['\t', ',', ';']
        .into_iter()
        .find(|d| first.matches(*d).count() >= CHECK_COLUMNS.len() - 1)
        .ok_or_else(|| {
            ApiError::InvalidResponse(format!(
                "expected the check script's {} columns: {}",
                CHECK_COLUMNS.len(),
                CHECK_COLUMNS.join(", ")
            ))
        })?;
    let mut facts = Vec::new();
    for (n, row) in split_rows(text, delimiter).into_iter().enumerate() {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let is_header = row.first().is_some_and(|c| c.trim() == "scope");
        if n == 0 && is_header {
            continue;
        }
        let [scope, schema, table, column, fact, value] =
            <[String; 6]>::try_from(row).map_err(|row| {
                ApiError::InvalidResponse(format!(
                    "row {} has {} columns, expected {}",
                    n + 1,
                    row.len(),
                    CHECK_COLUMNS.len()
                ))
            })?;
        if !matches!(scope.as_str(), "database" | "table" | "column") {
            return Err(ApiError::InvalidResponse(format!(
                "row {} is not from the check script",
                n + 1
            )));
        }
        let blank = |s: String| if s == "NULL" { String::new() } else { s };
        facts.push(SourceFact {
            scope,
            schema: blank(schema),
            table: blank(table),
            column: blank(column),
            fact,
            value,
        });
    }
    // Without one of these rows a blocker would read as "none found".
    for wanted in DATABASE_FACTS {
        let found = facts.iter().any(|f| {
            f.scope == "database" && f.fact == wanted && f.value.trim().parse::<u64>().is_ok()
        });
        if !found {
            return Err(ApiError::InvalidResponse(format!(
                "the database row `{wanted}` is missing, so the result is not complete"
            )));
        }
    }
    Ok(facts)
}

fn split_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if cell.is_empty() => quoted = true,
            c if quoted => cell.push(c),
            c if c == delimiter => row.push(std::mem::take(&mut cell)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Impact {
    /// The database cannot be mirrored.
    BlocksDatabase,
    /// The table is not mirrored.
    BlocksTable,
    /// The column is left out; the table still mirrors.
    DropsColumn,
    /// The values are copied, but shortened.
    ChangesValues,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum LimitRule {
    TooManyTables,
    CdcEnabled,
    CdcMissing,
    Replication,
    DelayedDurability,
    NoPrimaryKey,
    KeyType,
    ClusteredColumnstore,
    TemporalHistory,
    LedgerHistory,
    InMemory,
    Graph,
    External,
    AlwaysEncrypted,
    /// A `json` or `vector` column stops the whole table.
    JsonOrVector,
    ColumnType,
    /// The seventh digit of a time value is cut off.
    Precision,
    /// Values over 1 MB are cut off.
    LargeValue,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LimitFinding {
    pub impact: Impact,
    pub rule: LimitRule,
    /// `schema.table`; empty for the database.
    pub table: String,
    pub column: String,
    /// The type or the number the rule saw.
    pub detail: String,
}

impl LimitFinding {
    /// One English sentence, for the command line and exports.
    pub fn message(&self) -> String {
        match self.rule {
            LimitRule::TooManyTables => format!(
                "The database has {} tables and a mirror holds {MAX_MIRRORED_TABLES}. When all tables are mirrored, only the first {MAX_MIRRORED_TABLES} by schema and name are included.",
                self.detail
            ),
            LimitRule::CdcEnabled if self.detail == POLICY_2022 => "Change data capture is on. With the update policy Always up to date or SQL Server 2025 the database cannot be mirrored until it is off. With the policy SQL Server 2022 mirroring needs it: check it as SQL Server 2016 to 2022 instead.".into(),
            LimitRule::CdcEnabled => "Change data capture is on. This source cannot be mirrored until it is off.".into(),
            LimitRule::CdcMissing => "Change data capture is off. This source needs it for mirroring.".into(),
            LimitRule::Replication => "The database publishes to transactional or merge replication, which mirroring does not allow.".into(),
            LimitRule::DelayedDurability => "Delayed durability is allowed or forced. Mirroring needs it disabled.".into(),
            LimitRule::NoPrimaryKey => "The table has no primary key, which this source needs.".into(),
            LimitRule::KeyType => format!("The key column has the type {}, which is not supported in a key.", self.detail),
            LimitRule::ClusteredColumnstore => "The table has a clustered columnstore index.".into(),
            LimitRule::TemporalHistory => "Temporal history tables are not mirrored.".into(),
            LimitRule::LedgerHistory => "Ledger history tables are not mirrored.".into(),
            LimitRule::InMemory => "Memory-optimized tables are not mirrored.".into(),
            LimitRule::Graph => "Graph tables are not mirrored.".into(),
            LimitRule::External => "External tables are not mirrored.".into(),
            LimitRule::AlwaysEncrypted => "The column uses Always Encrypted, so the table is not mirrored.".into(),
            LimitRule::JsonOrVector => format!("A {} column stops the whole table from being mirrored.", self.detail),
            LimitRule::ColumnType => format!("The column is left out because of its type: {}.", self.detail),
            LimitRule::Precision => format!("{} keeps six digits of the seconds; the seventh is cut off.", self.detail),
            LimitRule::LargeValue => format!("Values over 1 MB in this {} column are cut off.", self.detail),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LimitsReport {
    pub source: MirrorSource,
    /// Worst first.
    pub findings: Vec<LimitFinding>,
    pub table_count: Option<u64>,
}

impl LimitsReport {
    pub fn count(&self, impact: Impact) -> usize {
        self.findings.iter().filter(|f| f.impact == impact).count()
    }
}

/// Detail of a [`LimitRule::CdcEnabled`] that one update policy turns round.
const POLICY_2022: &str = "2022";

/// Things the script cannot see, listed so a clean result is not read as a
/// promise.
pub const NOT_CHECKED: [&str; 4] = [
    "tables and columns the login that ran the script may not see: SQL Server leaves them out without a word",
    "whether the database is already mirrored or uses Azure Synapse Link",
    "whether it is a writable primary",
    "the operating system, virtual machine and failover cluster rules for SQL Server",
];

pub fn evaluate(source: MirrorSource, facts: &[SourceFact]) -> LimitsReport {
    let mut findings = Vec::new();
    let mut table_count = None;
    for f in facts {
        let table = if f.schema.is_empty() {
            f.table.clone()
        } else {
            format!("{}.{}", f.schema, f.table)
        };
        let mut add = |impact, rule, detail: &str| {
            findings.push(LimitFinding {
                impact,
                rule,
                table: table.clone(),
                column: f.column.clone(),
                detail: detail.to_string(),
            });
        };
        let on = f.value.trim() == "1";
        match (f.scope.as_str(), f.fact.as_str()) {
            ("database", "cdc") => match (source, on) {
                (MirrorSource::SqlServerOlder, false) => {
                    add(Impact::BlocksDatabase, LimitRule::CdcMissing, "");
                }
                (MirrorSource::SqlServerOlder, true) | (_, false) => {}
                (MirrorSource::AzureSqlManagedInstance, true) => {
                    add(Impact::BlocksDatabase, LimitRule::CdcEnabled, POLICY_2022);
                }
                (_, true) => add(Impact::BlocksDatabase, LimitRule::CdcEnabled, ""),
            },
            ("database", "replication")
                if on
                    && matches!(
                        source,
                        MirrorSource::AzureSqlManagedInstance | MirrorSource::SqlServer2025
                    ) =>
            {
                add(Impact::BlocksDatabase, LimitRule::Replication, "");
            }
            ("database", "delayed_durability") if on => {
                add(Impact::BlocksDatabase, LimitRule::DelayedDurability, "");
            }
            ("database", "table_count") => {
                table_count = f.value.trim().parse::<u64>().ok();
                if table_count.is_some_and(|n| n > MAX_MIRRORED_TABLES) {
                    add(
                        Impact::BlocksTable,
                        LimitRule::TooManyTables,
                        f.value.trim(),
                    );
                }
            }
            ("table", fact) => {
                let rule = match fact {
                    "no_primary_key" if source == MirrorSource::SqlServerOlder => {
                        LimitRule::NoPrimaryKey
                    }
                    "clustered_columnstore" => LimitRule::ClusteredColumnstore,
                    "temporal_history" => LimitRule::TemporalHistory,
                    "ledger_history" => LimitRule::LedgerHistory,
                    "in_memory" => LimitRule::InMemory,
                    "graph" => LimitRule::Graph,
                    "external" => LimitRule::External,
                    _ => continue,
                };
                add(Impact::BlocksTable, rule, "");
            }
            ("column", fact) => {
                let (impact, rule) = match (fact, f.value.as_str()) {
                    (_, "encrypted") => (Impact::BlocksTable, LimitRule::AlwaysEncrypted),
                    (_, "json" | "vector") => (Impact::BlocksTable, LimitRule::JsonOrVector),
                    ("key_type", v) if v.ends_with("(max)") => {
                        (Impact::ChangesValues, LimitRule::LargeValue)
                    }
                    ("key_type", _) => (Impact::BlocksTable, LimitRule::KeyType),
                    (_, v) if v.ends_with("(7)") => (Impact::ChangesValues, LimitRule::Precision),
                    (_, v) if v.ends_with("(max)") => {
                        (Impact::ChangesValues, LimitRule::LargeValue)
                    }
                    _ => (Impact::DropsColumn, LimitRule::ColumnType),
                };
                add(impact, rule, &f.value);
            }
            _ => {}
        }
    }
    findings.sort_by(|a, b| (a.impact, &a.table, &a.column).cmp(&(b.impact, &b.table, &b.column)));
    LimitsReport {
        source,
        findings,
        table_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(rows: &[&str]) -> Vec<SourceFact> {
        let mut text = String::from("scope\tschema_name\ttable_name\tcolumn_name\tfact\tvalue\r\n");
        for r in rows {
            text.push_str(&r.replace('|', "\t"));
            text.push_str("\r\n");
        }
        for (fact, harmless) in [
            ("cdc", 0),
            ("replication", 0),
            ("delayed_durability", 0),
            ("table_count", 1),
        ] {
            if !rows.iter().any(|r| r.split('|').nth(4) == Some(fact)) {
                text.push_str(&format!("database\t\t\t\t{fact}\t{harmless}\r\n"));
            }
        }
        parse_facts(&text).unwrap()
    }

    fn rules(source: MirrorSource, rows: &[&str]) -> Vec<(Impact, LimitRule)> {
        evaluate(source, &facts(rows))
            .findings
            .iter()
            .map(|f| (f.impact, f.rule))
            .collect()
    }

    #[test]
    fn change_data_capture_is_needed_by_one_source_and_refused_by_the_others() {
        let on = ["database|NULL|NULL|NULL|cdc|1"];
        let off = ["database|NULL|NULL|NULL|cdc|0"];
        for source in MirrorSource::ALL {
            let older = source == MirrorSource::SqlServerOlder;
            let blocked = |rule| vec![(Impact::BlocksDatabase, rule)];
            assert_eq!(
                rules(source, &on),
                if older {
                    vec![]
                } else {
                    blocked(LimitRule::CdcEnabled)
                }
            );
            assert_eq!(
                rules(source, &off),
                if older {
                    blocked(LimitRule::CdcMissing)
                } else {
                    vec![]
                }
            );
        }
    }

    #[test]
    fn a_managed_instance_with_the_2022_policy_is_not_told_to_turn_cdc_off() {
        let of = |source| evaluate(source, &facts(&["database||||cdc|1"])).findings[0].message();
        assert!(of(MirrorSource::AzureSqlManagedInstance).contains("SQL Server 2022"));
        assert!(!of(MirrorSource::AzureSqlDatabase).contains("2022"));
    }

    #[test]
    fn the_table_limit_is_a_thousand() {
        let at = |n: u64| {
            rules(
                MirrorSource::AzureSqlDatabase,
                &[&format!("database||||table_count|{n}")],
            )
        };
        assert!(at(1_000).is_empty());
        assert_eq!(
            at(1_001),
            vec![(Impact::BlocksTable, LimitRule::TooManyTables)]
        );
    }

    #[test]
    fn a_type_blocks_in_a_key_and_only_drops_the_column_elsewhere() {
        let got = evaluate(
            MirrorSource::AzureSqlDatabase,
            &facts(&[
                "database||||cdc|0",
                "column|dbo|a|k|key_type|datetime2(7)",
                "column|dbo|a|t|type|datetime2(7)",
                "column|dbo|b|x|type|xml",
                "column|dbo|c|j|type|json",
                "column|dbo|d|n|type|nvarchar(max)",
                "column|dbo|e|s|type|encrypted",
                "table|dbo|f||no_primary_key|1",
                "table|dbo|g||graph|1",
            ]),
        );
        let of = |t: &str, c: &str| {
            got.findings
                .iter()
                .find(|f| f.table == t && f.column == c)
                .map(|f| (f.impact, f.rule))
        };
        assert_eq!(
            of("dbo.a", "k"),
            Some((Impact::BlocksTable, LimitRule::KeyType))
        );
        assert_eq!(
            of("dbo.a", "t"),
            Some((Impact::ChangesValues, LimitRule::Precision))
        );
        assert_eq!(
            of("dbo.b", "x"),
            Some((Impact::DropsColumn, LimitRule::ColumnType))
        );
        assert_eq!(
            of("dbo.c", "j"),
            Some((Impact::BlocksTable, LimitRule::JsonOrVector))
        );
        assert_eq!(
            of("dbo.d", "n"),
            Some((Impact::ChangesValues, LimitRule::LargeValue))
        );
        assert_eq!(
            of("dbo.e", "s"),
            Some((Impact::BlocksTable, LimitRule::AlwaysEncrypted))
        );
        assert_eq!(of("dbo.f", ""), None, "Azure SQL needs no primary key");
        assert_eq!(
            of("dbo.g", ""),
            Some((Impact::BlocksTable, LimitRule::Graph))
        );
        assert_eq!(got.findings[0].impact, Impact::BlocksTable, "worst first");
        assert_eq!(got.count(Impact::DropsColumn), 1);
    }

    #[test]
    fn a_cut_or_foreign_result_is_refused_rather_than_called_clean() {
        assert!(parse_facts("").is_err());
        assert!(parse_facts("a\tb\n1\t2\n").is_err());
        assert!(parse_facts("x\ty\tz\tq\tr\ts\n").is_err());
        assert!(parse_facts("table\tdbo\tt\t\tgraph\t1\n").is_err());
        assert!(parse_facts("database\t\t\t\tcdc\t0\ntable\tdbo\n").is_err());
        let csv = "scope,schema_name,table_name,column_name,fact,value\ndatabase,,,,cdc,0\ndatabase,,,,replication,0\ndatabase,,,,delayed_durability,0\ndatabase,,,,table_count,3\ncolumn,dbo,\"a,\"\"b\",c,type,xml\n";
        assert_eq!(parse_facts(csv).unwrap()[4].table, "a,\"b");
        let lost = csv.replace("database,,,,delayed_durability,0\n", "");
        assert!(parse_facts(&lost).is_err(), "a lost row is not a zero");
    }

    #[test]
    fn the_script_only_reads_and_fits_older_servers() {
        for source in MirrorSource::ALL {
            let sql = source_check_sql(source);
            let upper = sql.to_uppercase();
            for word in ["INSERT ", "UPDATE ", "DELETE ", "ALTER ", "EXEC ", "DROP "] {
                assert!(!upper.contains(word), "{word}");
            }
            for column in CHECK_COLUMNS {
                assert!(sql.contains(column), "{column}");
            }
            assert_eq!(
                sql.contains("ledger_type"),
                source != MirrorSource::SqlServerOlder
            );
        }
    }
}
