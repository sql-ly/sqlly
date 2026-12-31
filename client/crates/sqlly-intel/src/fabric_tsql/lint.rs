//! T-SQL checks for Fabric warehouses, SQL analytics endpoints and snapshots.
//!
//! Every rule cites the page it comes from. Fabric's T-SQL surface changes
//! often: check the page before trusting a rule that surprises a user.
//!
//! Main source, dated 09/16/2026 when these were written:
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/tsql-surface-area>

use std::sync::Arc;

use super::ai::external_ai_calls_in;
use super::statements::{ObjectName, is_go, object_name, skip_parens, writes};
use super::{
    FabricContext, FabricSqlMode, FabricSurface, FabricTsqlDiagnostic, FabricTsqlSeverity, Tok,
    TokKind, line_starts, offset_to_line_col, tokenize,
};
use crate::intellisense::{CatalogIndex, CompletionCatalog};

/// What a finding is about. The app words these in the user's language; the
/// CLI and MCP use [`FabricTsqlDiagnostic::message`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricRule {
    Trigger,
    /// Only `BIGINT IDENTITY`, without seed or increment.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/identity>
    IdentityForm,
    /// Keys go in with `ALTER TABLE`; subject is the constraint.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/table-constraints>
    ConstraintInCreateTable,
    ConstraintNotEnforced,
    DefaultConstraint,
    LinkedServer,
    /// <https://learn.microsoft.com/en-us/sql/t-sql/statements/merge-transact-sql?view=fabric>
    MergeOutput,
    /// Subject is the type.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-types>
    ColumnType,
    TimePrecision,
    Index,
    /// Subject is the statement.
    /// <https://learn.microsoft.com/en-us/fabric/data-engineering/lakehouse-sql-analytics-endpoint>
    EndpointWrite,
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/warehouse-snapshot>
    SnapshotWrite,
    /// Subject is the database.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/query-warehouse>
    DatabaseNotInWorkspace,
    /// Subject is the kind of object.
    UnsupportedObject,
    ForXml,
    RecursiveCte,
    SetRowcount,
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/transactions>
    IsolationIgnored,
    GlobalTempTable,
    TransactionForm,
    ForJsonSubquery,
    /// Subject is the function or command.
    UnsupportedFeature,
    /// Subject is the name as the database spells it.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/collation>
    NameCase,
    /// Subject is the function.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/ai-functions>
    ExternalAi,
}

impl FabricRule {
    pub fn code(self) -> &'static str {
        match self {
            Self::Trigger => "FAB001",
            Self::IdentityForm => "FAB002",
            Self::ConstraintInCreateTable
            | Self::ConstraintNotEnforced
            | Self::DefaultConstraint => "FAB003",
            Self::LinkedServer => "FAB004",
            Self::MergeOutput => "FAB005",
            Self::ColumnType | Self::TimePrecision => "FAB006",
            Self::Index => "FAB007",
            Self::EndpointWrite | Self::SnapshotWrite => "FAB008",
            Self::DatabaseNotInWorkspace => "FAB009",
            Self::UnsupportedObject => "FAB010",
            Self::ForXml => "FAB011",
            Self::RecursiveCte => "FAB012",
            Self::SetRowcount | Self::IsolationIgnored => "FAB013",
            Self::GlobalTempTable => "FAB014",
            Self::TransactionForm => "FAB015",
            Self::ForJsonSubquery => "FAB016",
            Self::UnsupportedFeature => "FAB017",
            Self::NameCase => "FAB018",
            Self::ExternalAi => "FAB019",
        }
    }

    fn severity(self) -> FabricTsqlSeverity {
        match self {
            Self::MergeOutput
            | Self::DatabaseNotInWorkspace
            | Self::IsolationIgnored
            | Self::NameCase
            | Self::ExternalAi => FabricTsqlSeverity::Warning,
            _ => FabricTsqlSeverity::Error,
        }
    }

    /// English message and advice.
    fn wording(self, subject: &str) -> (String, String) {
        let (message, advice) = match self {
            Self::Trigger => (
                "Triggers are not supported in Fabric Data Warehouse.".into(),
                "Move the logic into the procedure or pipeline that loads the table.",
            ),
            Self::IdentityForm => (
                "An identity column must be BIGINT IDENTITY, without a seed or increment.".into(),
                "Write BIGINT IDENTITY; Fabric picks unique values with gaps.",
            ),
            Self::ConstraintInCreateTable => (
                format!("{subject} cannot be part of CREATE TABLE in Fabric Data Warehouse."),
                "Create the table first, then add the constraint with ALTER TABLE ... NOT ENFORCED.",
            ),
            Self::ConstraintNotEnforced => (
                format!("{subject} needs NOT ENFORCED in Fabric Data Warehouse, and PRIMARY KEY and UNIQUE also need NONCLUSTERED."),
                "Add the missing keywords to the constraint.",
            ),
            Self::DefaultConstraint => (
                "Default constraints are not supported in Fabric Data Warehouse.".into(),
                "Set the value in the INSERT statement instead.",
            ),
            Self::LinkedServer => (
                "Linked servers are not supported in Fabric Data Warehouse.".into(),
                "Use a three-part name for an item in the same workspace, or a OneLake shortcut for data elsewhere.",
            ),
            Self::MergeOutput => (
                "MERGE has no OUTPUT clause in Fabric Data Warehouse.".into(),
                "Read the changed rows with a separate query.",
            ),
            Self::ColumnType => (
                format!("Columns of type {subject} cannot be stored in Fabric Data Warehouse."),
                column_type_advice(subject).unwrap_or_default(),
            ),
            Self::TimePrecision => (
                format!("{subject} columns keep at most 6 fractional digits in Fabric Data Warehouse."),
                "Use a precision of 6 or lower.",
            ),
            Self::Index => (
                "Indexes are not supported in Fabric Data Warehouse.".into(),
                "Use CLUSTER BY when creating the table to speed up selective queries.",
            ),
            Self::EndpointWrite => (
                format!("{subject} is not allowed here: tables are read-only through a SQL analytics endpoint."),
                "Write with Spark or a pipeline, or write to a warehouse in the workspace by its three-part name.",
            ),
            Self::SnapshotWrite => (
                format!("{subject} is not allowed here: a warehouse snapshot is read-only."),
                "Connect to the warehouse the snapshot was taken from.",
            ),
            Self::DatabaseNotInWorkspace => (
                format!("No database named {subject} is in this workspace."),
                "Three-part names reach only items in the same workspace; add a OneLake shortcut for data in another one.",
            ),
            Self::UnsupportedObject => (
                format!("{subject} is not supported in Fabric Data Warehouse."),
                "Remove the statement or keep the object in another database.",
            ),
            Self::ForXml => (
                "FOR XML is not supported in Fabric Data Warehouse.".into(),
                "Use FOR JSON, or STRING_AGG to join values.",
            ),
            Self::RecursiveCte => (
                format!("{subject} refers to itself, and recursive queries are not supported in Fabric Data Warehouse."),
                "Join the table to itself once per level, or loop into a temp table.",
            ),
            Self::SetRowcount => (
                "SET ROWCOUNT is not supported in Fabric Data Warehouse.".into(),
                "Use TOP or OFFSET ... FETCH.",
            ),
            Self::IsolationIgnored => (
                "Fabric Data Warehouse always uses snapshot isolation and ignores this setting.".into(),
                "Remove the statement.",
            ),
            Self::GlobalTempTable => (
                "Global temp tables are not supported in Fabric Data Warehouse.".into(),
                "Use a session temp table (#name) or a regular table.",
            ),
            Self::TransactionForm => (
                "Named, marked and distributed transactions and savepoints are not supported in Fabric Data Warehouse.".into(),
                "Use BEGIN TRANSACTION, COMMIT and ROLLBACK without a name.",
            ),
            Self::ForJsonSubquery => (
                "FOR JSON cannot be used in a subquery in Fabric Data Warehouse.".into(),
                "Move FOR JSON to the end of the outermost query.",
            ),
            Self::UnsupportedFeature => (
                format!("{subject} is not supported in Fabric Data Warehouse."),
                "Rewrite this part with supported T-SQL.",
            ),
            Self::NameCase => (
                format!("Names are case-sensitive in this database. It is spelled {subject}."),
                "Match the exact spelling.",
            ),
            Self::ExternalAi => (
                format!("{subject} sends each row's text to an AI model outside the database and uses paid capacity."),
                "Filter or limit the rows first, and check that the data may leave the database.",
            ),
        };
        (message, advice.to_string())
    }
}

/// What to use instead of a type no Fabric warehouse table can store, or
/// `None` for a supported type. Variables, parameters and CAST targets are
/// not limited.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-types>
pub(super) fn column_type_advice(name: &str) -> Option<&'static str> {
    Some(match name {
        "TEXT" | "NTEXT" | "XML" | "JSON" => "Use VARCHAR(MAX).",
        "NCHAR" => "Use CHAR; its UTF-8 collation holds any character.",
        "NVARCHAR" => "Use VARCHAR; its UTF-8 collation holds any character.",
        "IMAGE" => "Use VARBINARY(MAX).",
        "MONEY" => "Use DECIMAL(19, 4).",
        "SMALLMONEY" => "Use DECIMAL(10, 4).",
        "DATETIME" | "SMALLDATETIME" | "DATETIMEOFFSET" => "Use DATETIME2(6).",
        "TINYINT" => "Use SMALLINT.",
        "GEOGRAPHY" | "GEOMETRY" => "Store WKT in VARCHAR(MAX) or WKB in VARBINARY(MAX).",
        "VECTOR" => "Keep vectors in a SQL database or an eventhouse.",
        "HIERARCHYID" => "Store the path in a VARCHAR column.",
        "SQL_VARIANT" => "Pick one concrete type.",
        "ROWVERSION" | "TIMESTAMP" => "Use DATETIME2(6) for times or BIGINT for counters.",
        _ => return None,
    })
}

/// Everything the lint may know besides the text.
#[derive(Clone, Copy, Debug)]
pub struct FabricLintInput<'a> {
    pub context: &'a FabricContext,
    /// The connected database.
    pub database: Option<&'a str>,
    /// Loaded schema, for database names and exact spelling.
    pub catalog: Option<&'a CompletionCatalog>,
}

/// Lints for the CLI and MCP, where the caller names the target.
pub fn lint_fabric_tsql(sql: &str, mode: FabricSqlMode) -> Vec<FabricTsqlDiagnostic> {
    lint_fabric(
        sql,
        FabricLintInput {
            context: &FabricContext::from(mode),
            database: None,
            catalog: None,
        },
    )
}

/// Lints `sql` for a Fabric connection. A SQL database in Fabric gets only
/// the external AI warning.
pub fn lint_fabric(sql: &str, input: FabricLintInput<'_>) -> Vec<FabricTsqlDiagnostic> {
    let tokens = tokenize(sql);
    let mut findings = Findings::default();
    for call in external_ai_calls_in(&tokens) {
        findings.add(FabricRule::ExternalAi, call.function, call.start, call.end);
    }
    if input.context.surface.has_warehouse_limits() {
        let mut cx = Lint {
            sql,
            tokens: &tokens,
            input,
            index: None,
            findings: &mut findings,
        };
        cx.writes();
        cx.walk();
    }
    findings.finish(sql, input.context)
}

#[derive(Default)]
struct Findings(Vec<(FabricRule, String, usize, usize)>);

impl Findings {
    fn add(&mut self, rule: FabricRule, subject: impl Into<String>, start: usize, end: usize) {
        self.0.push((rule, subject.into(), start, end));
    }

    fn finish(mut self, sql: &str, context: &FabricContext) -> Vec<FabricTsqlDiagnostic> {
        self.0.sort_by_key(|(_, _, start, end)| (*start, *end));
        self.0.dedup();
        let starts = line_starts(sql);
        self.0
            .into_iter()
            .map(|(rule, subject, start, end)| {
                let (line, column) = offset_to_line_col(sql, &starts, start);
                let (message, advice) = rule.wording(&subject);
                let is_write =
                    matches!(rule, FabricRule::EndpointWrite | FabricRule::SnapshotWrite);
                FabricTsqlDiagnostic {
                    rule,
                    subject,
                    code: rule.code(),
                    severity: if is_write && !context.confirmed {
                        FabricTsqlSeverity::Warning
                    } else {
                        rule.severity()
                    },
                    message,
                    suggestion: (!advice.is_empty()).then_some(advice),
                    start,
                    end,
                    line,
                    column,
                }
            })
            .collect()
    }
}

struct Lint<'a> {
    sql: &'a str,
    tokens: &'a [Tok],
    input: FabricLintInput<'a>,
    /// Name index of the catalog, looked up once per run.
    index: Option<Arc<CatalogIndex>>,
    findings: &'a mut Findings,
}

impl Lint<'_> {
    fn word(&self, at: usize, word: &str) -> bool {
        self.tokens.get(at).is_some_and(|t| t.is_word(word))
    }

    fn kind(&self, at: usize, kind: TokKind) -> bool {
        self.tokens.get(at).is_some_and(|t| t.kind == kind)
    }

    /// Whether token `at` is a bare word used as itself, not part of a
    /// dotted name.
    fn stands_alone(&self, at: usize) -> bool {
        at.checked_sub(1)
            .is_none_or(|p| !self.kind(p, TokKind::Dot))
    }

    fn add(&mut self, rule: FabricRule, subject: impl Into<String>, from: usize, to: usize) {
        let (start, end) = (self.tokens[from].start, self.tokens[to].end);
        self.findings.add(rule, subject, start, end);
    }

    fn writes(&mut self) {
        let surface = self.input.context.surface;
        let rule = match surface {
            FabricSurface::SqlAnalyticsEndpoint => FabricRule::EndpointWrite,
            FabricSurface::WarehouseSnapshot => FabricRule::SnapshotWrite,
            FabricSurface::Warehouse | FabricSurface::SqlDatabase => return,
        };
        for write in writes(self.sql, self.tokens) {
            if !write.in_module && write.is_refused_by(surface, self.input.database) {
                self.findings.add(rule, write.verb, write.start, write.end);
            }
        }
    }

    fn walk(&mut self) {
        let mut depth = 0usize;
        // Inside MERGE, where OUTPUT is not available.
        let mut in_merge = false;
        for i in 0..self.tokens.len() {
            match self.tokens[i].kind {
                TokKind::LParen => depth += 1,
                TokKind::RParen => depth = depth.saturating_sub(1),
                TokKind::Semicolon => in_merge = false,
                _ => {}
            }
            if self.tokens[i].kind != TokKind::Word || !self.stands_alone(i) {
                continue;
            }
            let tokens = self.tokens;
            match tokens[i].upper.as_str() {
                "CREATE" => self.create(i),
                // `CREATE OR ALTER` was handled at CREATE.
                "ALTER" if !(i > 0 && self.word(i - 1, "OR")) => self.alter(i),
                "FROM" | "JOIN" | "INTO" | "USING" | "UPDATE" | "MERGE" => {
                    in_merge |= tokens[i].upper == "MERGE"
                        && !self.word(i + 1, "JOIN")
                        && !self.word(i + 1, "UNION");
                    if let Some(name) = object_name(tokens, i + 1) {
                        self.table_name(&name);
                    }
                }
                "OUTPUT" if in_merge && depth == 0 => {
                    self.add(FabricRule::MergeOutput, "", i, i);
                }
                "FOR" if self.word(i + 1, "XML") => self.add(FabricRule::ForXml, "", i, i + 1),
                "FOR" if depth > 0 && self.word(i + 1, "JSON") => {
                    self.add(FabricRule::ForJsonSubquery, "", i, i + 1);
                }
                "WITH" => self.common_tables(i),
                "SET" if self.word(i + 1, "ROWCOUNT") => {
                    self.add(FabricRule::SetRowcount, "", i, i + 1);
                }
                "SET"
                    if self.word(i + 1, "TRANSACTION")
                        && self.word(i + 2, "ISOLATION")
                        && !self.word(i + 4, "SNAPSHOT") =>
                {
                    self.add(FabricRule::IsolationIgnored, "", i, i + 2);
                }
                "SAVE" if self.word(i + 1, "TRAN") || self.word(i + 1, "TRANSACTION") => {
                    self.add(FabricRule::TransactionForm, "", i, i + 1);
                }
                "BEGIN" => self.begin(i),
                "BULK" if self.word(i + 1, "INSERT") => {
                    self.add(FabricRule::UnsupportedFeature, "BULK INSERT", i, i + 1);
                }
                "SP_SHOWSPACEUSED" => {
                    self.add(FabricRule::UnsupportedFeature, "sp_showspaceused", i, i);
                }
                name @ ("OPENQUERY" | "OPENDATASOURCE") if self.kind(i + 1, TokKind::LParen) => {
                    self.add(FabricRule::LinkedServer, name, i, i);
                }
                name @ ("PREDICT"
                | "REGEXP_MATCHES"
                | "REGEXP_SPLIT_TO_TABLE"
                | "VECTOR_DISTANCE"
                | "VECTOR_NORM"
                | "VECTOR_NORMALIZE"
                | "VECTOR_SEARCH"
                | "VECTORPROPERTY")
                    if self.kind(i + 1, TokKind::LParen) =>
                {
                    self.add(FabricRule::UnsupportedFeature, name, i, i);
                }
                _ => {}
            }
        }
    }

    fn table_name(&mut self, name: &ObjectName) {
        if name.parts.len() == 4 {
            self.findings
                .add(FabricRule::LinkedServer, "", name.start, name.end);
            return;
        }
        if name.parts[0].starts_with("##") {
            self.findings
                .add(FabricRule::GlobalTempTable, "", name.start, name.end);
            return;
        }
        let Some(catalog) = self.input.catalog else {
            return;
        };
        let written = &self.sql[name.start..name.end];
        if let Some(database) = name.database() {
            // An empty or one-entry list means the names were not loaded.
            if catalog.databases.len() > 1
                && !matches!(database, "MASTER" | "TEMPDB")
                && !catalog
                    .databases
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(database))
            {
                let shown = written.split('.').next().unwrap_or(written);
                self.findings.add(
                    FabricRule::DatabaseNotInWorkspace,
                    shown.trim_matches(['[', ']', '"']),
                    name.start,
                    name.end,
                );
            }
            return;
        }
        if !self.input.context.is_case_sensitive() {
            return;
        }
        let [schema, table] = name.parts.as_slice() else {
            return;
        };
        let index = self.index.get_or_insert_with(|| catalog.index()).clone();
        let spellings: Vec<String> = index
            .by_schema_name(schema, table)
            .iter()
            .filter_map(|at| catalog.objects.get(*at))
            .filter_map(|o| Some(format!("{}.{}", o.schema.as_deref()?, o.name)))
            .collect();
        let plain: String = written
            .chars()
            .filter(|c| !matches!(c, '[' | ']' | '"') && !c.is_whitespace())
            .collect();
        // Two objects whose names differ only by case can both exist here.
        if let Some(actual) = spellings.first()
            && !spellings
                .iter()
                .any(|s| s.split_whitespace().collect::<String>() == plain)
        {
            self.findings
                .add(FabricRule::NameCase, actual.as_str(), name.start, name.end);
        }
    }

    fn create(&mut self, i: usize) {
        let mut at = i + 1;
        if self.word(at, "OR") {
            at += 2;
        }
        while ["UNIQUE", "CLUSTERED", "NONCLUSTERED", "COLUMNSTORE"]
            .iter()
            .any(|w| self.word(at, w))
        {
            at += 1;
        }
        let Some(kind) = self.tokens.get(at).filter(|t| t.kind == TokKind::Word) else {
            return;
        };
        let two_words = match kind.upper.as_str() {
            "TRIGGER" => return self.add(FabricRule::Trigger, "", i, at),
            "INDEX" => return self.add(FabricRule::Index, "", i, at),
            "TABLE" => return self.create_table(at + 1),
            "STATISTICS" => return self.create_statistics(i, at + 1),
            "SYNONYM" | "SEQUENCE" | "TYPE" | "USER" => {
                let subject = format!("CREATE {}", kind.upper);
                return self.add(FabricRule::UnsupportedObject, subject, i, at);
            }
            "MATERIALIZED" => self.word(at + 1, "VIEW"),
            "PARTITION" => self.word(at + 1, "FUNCTION") || self.word(at + 1, "SCHEME"),
            "EXTERNAL" => self.word(at + 1, "TABLE"),
            _ => false,
        };
        if two_words {
            let subject = format!("CREATE {} {}", kind.upper, self.tokens[at + 1].upper);
            self.add(FabricRule::UnsupportedObject, subject, i, at + 1);
        }
    }

    /// `CREATE STATISTICS name ON table (a, b)`: one column only.
    fn create_statistics(&mut self, from: usize, at: usize) {
        let Some(name) = object_name(self.tokens, at) else {
            return;
        };
        if !self.word(name.next, "ON") {
            return;
        }
        let Some(table) = object_name(self.tokens, name.next + 1) else {
            return;
        };
        if !self.kind(table.next, TokKind::LParen) {
            return;
        }
        let end = skip_parens(self.tokens, table.next);
        if (table.next..end).any(|t| self.kind(t, TokKind::Comma)) {
            self.add(
                FabricRule::UnsupportedFeature,
                "CREATE STATISTICS (a, b)",
                from,
                end - 1,
            );
        }
    }

    fn create_table(&mut self, at: usize) {
        let Some(name) = object_name(self.tokens, at) else {
            return;
        };
        if name.parts.last().is_some_and(|n| n.starts_with("##")) {
            self.findings
                .add(FabricRule::GlobalTempTable, "", name.start, name.end);
            return;
        }
        // Temp tables are not persisted; the type limits are documented for
        // tables only.
        if name.parts.last().is_some_and(|n| n.starts_with('#'))
            || !self.kind(name.next, TokKind::LParen)
        {
            return;
        }
        let end = skip_parens(self.tokens, name.next).saturating_sub(1);
        let mut item = name.next + 1;
        while item < end {
            let mut next = item;
            while next < end && !self.kind(next, TokKind::Comma) {
                next = if self.kind(next, TokKind::LParen) {
                    skip_parens(self.tokens, next)
                } else {
                    next + 1
                };
            }
            self.table_item(item, next.min(end));
            item = next + 1;
        }
    }

    /// One column or table constraint of CREATE TABLE.
    fn table_item(&mut self, from: usize, to: usize) {
        let is_constraint = [
            "CONSTRAINT",
            "PRIMARY",
            "FOREIGN",
            "UNIQUE",
            "CHECK",
            "INDEX",
        ]
        .iter()
        .any(|w| self.word(from, w));
        if !is_constraint {
            if self.word(from + 1, "AS") {
                let last = to.saturating_sub(1).max(from + 1);
                return self.add(
                    FabricRule::UnsupportedFeature,
                    "AS (expression)",
                    from,
                    last,
                );
            }
            self.column_type(from + 1);
        }
        let mut reported = false;
        for at in from..to {
            let label = match self.tokens[at].upper.as_str() {
                _ if self.tokens[at].kind != TokKind::Word => continue,
                "PRIMARY" if self.word(at + 1, "KEY") => "PRIMARY KEY",
                "FOREIGN" if self.word(at + 1, "KEY") => "FOREIGN KEY",
                "REFERENCES" => "FOREIGN KEY",
                // A column may be called `unique` only when quoted.
                "UNIQUE" => "UNIQUE",
                "DEFAULT" if !is_constraint && at > from => {
                    self.add(FabricRule::DefaultConstraint, "", at, at);
                    continue;
                }
                "IDENTITY" if at > from => {
                    self.identity(at);
                    continue;
                }
                _ => continue,
            };
            if !reported {
                reported = true;
                self.add(FabricRule::ConstraintInCreateTable, label, at, at);
            }
        }
    }

    fn identity(&mut self, at: usize) {
        if self.kind(at + 1, TokKind::LParen) {
            let end = skip_parens(self.tokens, at + 1).saturating_sub(1).max(at);
            self.add(FabricRule::IdentityForm, "", at, end);
        } else if !["BIGINT", "NULL"].iter().any(|w| self.word(at - 1, w)) {
            self.add(FabricRule::IdentityForm, "", at, at);
        }
    }

    fn column_type(&mut self, at: usize) {
        let Some(token) = self.tokens.get(at).filter(|t| t.is_ident_like()) else {
            return;
        };
        let name = token.upper.clone();
        if column_type_advice(&name).is_some() {
            self.add(FabricRule::ColumnType, name, at, at);
        } else if matches!(name.as_str(), "DATETIME2" | "TIME")
            && self.kind(at + 1, TokKind::LParen)
        {
            let close = skip_parens(self.tokens, at + 1).saturating_sub(1);
            let digits = &self.sql
                [self.tokens[at + 1].end..self.tokens[close].start.max(self.tokens[at + 1].end)];
            if digits.trim() == "7" {
                self.add(FabricRule::TimePrecision, name, at, close);
            }
        }
    }

    fn alter(&mut self, i: usize) {
        if self.word(i + 1, "TRIGGER") {
            return self.add(FabricRule::Trigger, "", i, i + 1);
        }
        if self.word(i + 1, "INDEX") {
            return self.add(FabricRule::Index, "", i, i + 1);
        }
        if !self.word(i + 1, "TABLE") {
            return;
        }
        let Some(table) = object_name(self.tokens, i + 2) else {
            return;
        };
        let mut at = table.next;
        if self.word(at, "ALTER") && self.word(at + 1, "COLUMN") {
            return self.column_type(at + 3);
        }
        if !self.word(at, "ADD") {
            return;
        }
        at += 1;
        if self.word(at, "CONSTRAINT") {
            at += 2;
        }
        let label = match self.tokens.get(at) {
            Some(t) if t.is_word("PRIMARY") => "PRIMARY KEY",
            Some(t) if t.is_word("FOREIGN") => "FOREIGN KEY",
            Some(t) if t.is_word("UNIQUE") => "UNIQUE",
            Some(t) if t.is_word("DEFAULT") => {
                return self.add(FabricRule::DefaultConstraint, "", at, at);
            }
            _ => {
                self.column_type(at + 1);
                return;
            }
        };
        let (mut enforced, mut clustered) = (true, true);
        for scan in at..self.tokens.len() {
            let token = &self.tokens[scan];
            if token.kind == TokKind::Semicolon
                || is_go(self.sql, token)
                || ["ALTER", "CREATE", "INSERT", "SELECT", "DROP"]
                    .iter()
                    .any(|w| token.is_word(w))
            {
                break;
            }
            enforced &= !(token.is_word("NOT") && self.word(scan + 1, "ENFORCED"));
            clustered &= !token.is_word("NONCLUSTERED");
        }
        if enforced || (clustered && label != "FOREIGN KEY") {
            let last = if label == "UNIQUE" { at } else { at + 1 };
            self.add(
                FabricRule::ConstraintNotEnforced,
                label,
                at,
                last.min(self.tokens.len() - 1),
            );
        }
    }

    fn begin(&mut self, i: usize) {
        if self.word(i + 1, "DISTRIBUTED") {
            return self.add(FabricRule::TransactionForm, "", i, i + 1);
        }
        if !self.word(i + 1, "TRAN") && !self.word(i + 1, "TRANSACTION") {
            return;
        }
        // A name follows on the same line; the next statement may too, but
        // it starts with a reserved word.
        let (keyword, Some(name)) = (&self.tokens[i + 1], self.tokens.get(i + 2)) else {
            return;
        };
        let same_line = !self.sql[keyword.end..name.start].contains('\n');
        if same_line
            && name.is_ident_like()
            && !(name.kind == TokKind::Word && STATEMENT_WORDS.contains(&name.upper.as_str()))
        {
            self.add(FabricRule::TransactionForm, "", i, i + 2);
        }
    }

    /// `WITH a AS (…), b (x) AS (…)`: a body that reads its own name.
    fn common_tables(&mut self, i: usize) {
        let mut at = i + 1;
        loop {
            let Some(name) = self.tokens.get(at).filter(|t| t.is_ident_like()) else {
                return;
            };
            let mut open = at + 1;
            if self.kind(open, TokKind::LParen) {
                open = skip_parens(self.tokens, open);
            }
            if !self.word(open, "AS") || !self.kind(open + 1, TokKind::LParen) {
                return;
            }
            let end = skip_parens(self.tokens, open + 1);
            let recursive = (open + 2..end).any(|t| {
                (self.word(t, "FROM") || self.word(t, "JOIN"))
                    && object_name(self.tokens, t + 1)
                        .is_some_and(|source| source.parts == [name.upper.clone()])
            });
            if recursive {
                let shown = self.sql[name.start..name.end].to_string();
                self.add(FabricRule::RecursiveCte, shown, at, at);
            }
            if !self.kind(end, TokKind::Comma) {
                return;
            }
            at = end + 1;
        }
    }
}

const STATEMENT_WORDS: &[&str] = &[
    "ALTER", "BEGIN", "COMMIT", "COPY", "CREATE", "DECLARE", "DELETE", "DROP", "EXEC", "EXECUTE",
    "IF", "INSERT", "MERGE", "PRINT", "ROLLBACK", "SELECT", "SET", "TRUNCATE", "UPDATE", "WHILE",
    "WITH",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intellisense::CompletionObject;

    fn codes(sql: &str) -> Vec<&'static str> {
        lint_fabric_tsql(sql, FabricSqlMode::Warehouse)
            .iter()
            .map(|d| d.code)
            .collect()
    }

    #[test]
    fn each_rule_fires_on_its_own_example() {
        for (sql, code) in [
            (
                "CREATE OR ALTER TRIGGER dbo.tr ON dbo.t AFTER INSERT AS SELECT 1",
                "FAB001",
            ),
            (
                "CREATE TABLE dbo.t (id BIGINT IDENTITY(1, 1), a INT)",
                "FAB002",
            ),
            ("CREATE TABLE dbo.t (id INT IDENTITY)", "FAB002"),
            ("CREATE TABLE dbo.t (id INT NOT NULL PRIMARY KEY)", "FAB003"),
            (
                "CREATE TABLE dbo.t (id INT, CONSTRAINT pk PRIMARY KEY NONCLUSTERED (id) NOT ENFORCED)",
                "FAB003",
            ),
            ("CREATE TABLE dbo.t (id INT DEFAULT 0)", "FAB003"),
            (
                "ALTER TABLE dbo.t ADD CONSTRAINT pk PRIMARY KEY (id) NOT ENFORCED",
                "FAB003",
            ),
            (
                "ALTER TABLE dbo.t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES dbo.b (a)",
                "FAB003",
            ),
            ("SELECT * FROM srv.db.dbo.t", "FAB004"),
            (
                "MERGE dbo.t AS t USING dbo.s AS s ON t.a = s.a WHEN MATCHED THEN DELETE OUTPUT $action;",
                "FAB005",
            ),
            ("CREATE TABLE dbo.t (a NVARCHAR(20))", "FAB006"),
            ("CREATE TABLE dbo.t (a DATETIME2(7))", "FAB006"),
            ("ALTER TABLE dbo.t ADD doc XML", "FAB006"),
            ("CREATE UNIQUE NONCLUSTERED INDEX ix ON dbo.t (a)", "FAB007"),
            ("CREATE SYNONYM dbo.s FOR dbo.t", "FAB010"),
            ("CREATE MATERIALIZED VIEW dbo.v AS SELECT 1 AS a", "FAB010"),
            ("SELECT a FROM dbo.t FOR XML PATH('')", "FAB011"),
            (
                "WITH c AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c) SELECT * FROM c",
                "FAB012",
            ),
            ("SET ROWCOUNT 10", "FAB013"),
            ("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED", "FAB013"),
            ("SELECT * INTO ##t FROM dbo.a", "FAB014"),
            ("BEGIN TRAN load", "FAB015"),
            ("SAVE TRANSACTION a", "FAB015"),
            ("SELECT (SELECT a FROM dbo.t FOR JSON PATH) AS j", "FAB016"),
            (
                "SELECT VECTOR_DISTANCE('cosine', a, b) FROM dbo.t",
                "FAB017",
            ),
            ("SELECT AI_SUMMARIZE(body) FROM dbo.t", "FAB019"),
        ] {
            assert_eq!(codes(sql), [code], "{sql}");
        }
    }

    #[test]
    fn supported_t_sql_is_clean() {
        for sql in [
            "CREATE TABLE dbo.t (id BIGINT IDENTITY, at DATETIME2(6), doc VARCHAR(MAX))",
            "ALTER TABLE dbo.t ADD CONSTRAINT pk PRIMARY KEY NONCLUSTERED (id) NOT ENFORCED",
            "INSERT INTO ContosoWarehouse.dbo.t SELECT * FROM Lakehouse.dbo.t",
            "MERGE dbo.t AS t USING dbo.s AS s ON t.a = s.a WHEN MATCHED THEN UPDATE SET a = 1;\nDELETE FROM dbo.t OUTPUT deleted.a",
            "DECLARE @x NVARCHAR(10) = N'a', @j XML; SELECT CAST(a AS DATETIMEOFFSET), CONVERT(MONEY, b) FROM dbo.t",
            "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS rn FROM dbo.t QUALIFY rn = 1",
            "WITH a AS (SELECT 1 AS x), b AS (SELECT * FROM a) SELECT * FROM b",
            "SELECT xml, text, money FROM dbo.logs FOR JSON PATH",
            "BEGIN TRAN\nINSERT INTO dbo.t VALUES (1)\nCOMMIT",
            "BEGIN TRANSACTION; COMMIT",
            "CREATE TABLE #t (a NVARCHAR(10), b DATETIME)",
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
            "CREATE STATISTICS s ON dbo.t (a) WITH FULLSCAN",
            "SELECT * FROM a INNER MERGE JOIN b ON a.x = b.x",
            "-- CREATE TRIGGER x\nSELECT 'FOR XML'",
        ] {
            assert_eq!(codes(sql), Vec::<&str>::new(), "{sql}");
        }
    }

    #[test]
    fn a_sql_database_gets_only_the_ai_warning() {
        let context = FabricContext::guess(FabricSurface::SqlDatabase);
        let found = lint_fabric(
            "CREATE TABLE dbo.t (id INT IDENTITY(1,1) PRIMARY KEY, v VECTOR(3));\nSELECT AI_GENERATE_EMBEDDINGS(a USE MODEL m) FROM dbo.t",
            FabricLintInput {
                context: &context,
                database: None,
                catalog: None,
            },
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].code, found[0].line), ("FAB019", 2));
    }

    #[test]
    fn endpoint_writes_are_errors_only_when_the_endpoint_is_confirmed() {
        let sql = "SELECT 1\nDELETE FROM dbo.t";
        let stated = lint_fabric_tsql(sql, FabricSqlMode::SqlAnalyticsEndpoint);
        assert_eq!(stated.len(), 1);
        assert_eq!(stated[0].code, "FAB008");
        assert_eq!((stated[0].line, stated[0].column), (2, 1));
        assert_eq!(stated[0].severity, FabricTsqlSeverity::Error);
        let guess = FabricContext::guess(FabricSurface::SqlAnalyticsEndpoint);
        let guessed = lint_fabric(
            sql,
            FabricLintInput {
                context: &guess,
                database: None,
                catalog: None,
            },
        );
        assert_eq!(guessed[0].severity, FabricTsqlSeverity::Warning);
    }

    #[test]
    fn names_are_checked_against_the_workspace_and_its_spelling() {
        let catalog = CompletionCatalog {
            databases: vec!["Sales".into(), "Bronze".into()],
            objects: vec![CompletionObject {
                database: None,
                schema: Some("dbo".into()),
                name: "Orders".into(),
                kind: sqlly_core::ObjectKind::Table,
                columns: Vec::new(),
                parameters: Vec::new(),
                foreign_keys: Vec::new(),
            }],
            ..CompletionCatalog::default()
        };
        let mut context = FabricContext::guess(FabricSurface::Warehouse);
        context.collation = Some("Latin1_General_100_BIN2_UTF8".into());
        let lint = |sql: &str, context: &FabricContext| {
            lint_fabric(
                sql,
                FabricLintInput {
                    context,
                    database: Some("Sales"),
                    catalog: Some(&catalog),
                },
            )
            .into_iter()
            .map(|d| (d.code, d.subject))
            .collect::<Vec<_>>()
        };
        assert_eq!(
            lint("SELECT * FROM [Other].dbo.t", &context),
            [("FAB009", "Other".to_string())]
        );
        assert!(lint("SELECT * FROM bronze.dbo.t", &context).is_empty());
        assert_eq!(
            lint("SELECT * FROM dbo.orders", &context),
            [("FAB018", "dbo.Orders".to_string())]
        );
        assert!(lint("SELECT * FROM [dbo].[Orders]", &context).is_empty());
        context.collation = Some("Latin1_General_100_CI_AS_KS_WS_SC_UTF8".into());
        assert!(lint("SELECT * FROM dbo.orders", &context).is_empty());
    }

    #[test]
    fn unfinished_text_never_panics() {
        let sql = "CREATE TABLE dbo.t (id INT IDENTITY(1, a DATETIME2(7), b é [x] PRIMARY KEY; ALTER TABLE dbo.t ADD CONSTRAINT p PRIMARY KEY; BEGIN TRAN; WITH c (a) AS (SELECT 1 FROM c); SET TRANSACTION ISOLATION; CREATE STATISTICS s ON t (a, b)";
        for end in 0..=sql.len() {
            if sql.is_char_boundary(end) {
                let _ = lint_fabric_tsql(&sql[..end], FabricSqlMode::SqlAnalyticsEndpoint);
            }
        }
    }
}
