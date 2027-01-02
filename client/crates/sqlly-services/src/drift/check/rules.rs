//! What is dangerous, on which engine and since which version. Each finding
//! names the vendor's page that says so.

use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::DatabaseType;

use super::Severity;
use super::engine::{Family, Version, sql_server_year};
use super::model::{Model, Table, users_of};
use super::statement::{Action, Column, ColumnDefault, ConstraintKind, Name, Statement, Why};
use super::types::{
    Fit, changes_collation, fit, has_character_set, mysql_extends_in_place, postgres_keeps_files,
    sql_server_only_lengthens,
};
use crate::drift::baseline::Baseline;

#[derive(Debug, PartialEq, Eq)]
pub struct Rule {
    pub id: &'static str,
    pub severity: Severity,
    /// One English line for SARIF and `--list-rules`.
    pub summary: &'static str,
}

macro_rules! rules {
    ($($name:ident = $id:literal, $severity:ident, $summary:literal;)*) => {
        $(pub static $name: Rule = Rule {
            id: $id,
            severity: Severity::$severity,
            summary: $summary,
        };)*
        pub static RULES: &[&Rule] = &[$(&$name),*];
    };
}

rules! {
    DROP_TABLE = "drop-table", Error, "A table and its data are dropped.";
    DROP_SCHEMA = "drop-schema", Error, "A schema or database is dropped with everything in it.";
    DROP_COLUMN = "drop-column", Error, "A column and its data are dropped.";
    DROP_PARTITION = "drop-partition", Error, "A partition and its rows are dropped.";
    TRUNCATE = "truncate-table", Error, "Every row of a table is removed.";
    STILL_USED = "still-in-use", Error, "The baseline has code that names what is dropped or renamed.";
    RENAME = "rename", Warning, "A table or column gets a new name while old code still runs.";
    NARROW_TYPE = "narrow-type", Error, "A column gets a type that not every value of the old one fits.";
    TYPE_UNPROVEN = "type-change-unproven", Warning, "A column's type, character set or collation changes, and SQLly cannot tell what that does to its values.";
    TABLE_REWRITE = "table-rewrite", Error, "The whole table is rewritten while others wait.";
    ROWS_REWRITE = "rows-rewrite", Warning, "Every row is written again.";
    NOT_NULL_NO_DEFAULT = "not-null-no-default", Error, "A NOT NULL column is added without a default.";
    SET_NOT_NULL = "set-not-null", Warning, "A column that can hold NULL becomes NOT NULL.";
    VALIDATE_LATER = "constraint-validation", Warning, "Every row is checked under a lock to add a constraint.";
    CONSTRAINT_INDEX = "constraint-index", Warning, "A constraint builds its index under a lock.";
    INDEX_LOCK = "index-lock", Warning, "An index is built while writes wait.";
    DROP_INDEX_LOCK = "drop-index-lock", Warning, "An index is dropped under a lock on its table.";
    TABLE_LOCK = "table-lock", Warning, "A command locks a table while it runs.";
    CONCURRENTLY_TX = "concurrently-in-transaction", Error, "CONCURRENTLY is used inside a transaction.";
    ENUM_VALUE_TX = "enum-value-in-transaction", Warning, "An enum value is added inside a transaction.";
    ALL_ROWS = "all-rows", Warning, "Every row of a table is changed by one statement.";
    LOCK_TIMEOUT = "lock-timeout", Info, "A strong lock is requested without a limit on the wait.";
    PARTIAL_FAILURE = "partial-failure", Info, "The engine commits each schema change by itself.";
    MERGE_DELETE = "merge-delete", Warning, "A MERGE deletes rows.";
    KEY_IGNORED = "ignored-foreign-key", Warning, "The server ignores a foreign key written in a column.";
    REFUSED_COLUMN = "refused-column", Error, "The engine refuses to add the column this way.";
    ALLOW_REASON = "allow-without-reason", Warning, "A comment silences a rule without saying why.";
    ALLOW_UNUSED = "allow-unused", Info, "A comment silences a rule that finds nothing here.";
}

/// The rule id under which statements that were not checked are accepted.
pub const NOT_CHECKED: &str = "not-checked";

/// The versions a finding is true for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applies {
    pub engine: &'static str,
    pub from: Option<Version>,
    /// The first version it is no longer true for.
    pub before: Option<Version>,
}

impl Applies {
    pub fn message(&self) -> DisplayMessage {
        let engine = self.engine;
        match (self.from, self.before) {
            (None, None) => DisplayMessage::new(
                "workbench.drift.applies_all",
                format!("{engine}, every version"),
            )
            .with_arg("engine", engine),
            (Some(from), None) => DisplayMessage::new(
                "workbench.drift.applies_from",
                format!("{engine} {from} and later"),
            )
            .with_arg("engine", engine)
            .with_arg("version", from.to_string()),
            (None, Some(before)) => DisplayMessage::new(
                "workbench.drift.applies_before",
                format!("{engine} before {before}"),
            )
            .with_arg("engine", engine)
            .with_arg("version", before.to_string()),
            (Some(from), Some(before)) => DisplayMessage::new(
                "workbench.drift.applies_between",
                format!("{engine} from {from}, before {before}"),
            )
            .with_arg("engine", engine)
            .with_arg("from", from.to_string())
            .with_arg("before", before.to_string()),
        }
    }
}

/// A finding before it is placed in a file.
#[derive(Clone, Debug)]
pub struct Found {
    pub rule: &'static Rule,
    pub severity: Severity,
    pub message: DisplayMessage,
    pub advice: DisplayMessage,
    pub doc: &'static str,
    pub applies: Applies,
}

/// Who waits while a statement runs.
#[derive(Clone, Copy, PartialEq)]
enum Waits {
    Everyone,
    Writers,
}

mod doc {
    pub const PG_ALTER: &str = "https://www.postgresql.org/docs/current/sql-altertable.html";
    pub const PG_ALTER_NOTES: &str =
        "https://www.postgresql.org/docs/current/sql-altertable.html#SQL-ALTERTABLE-NOTES";
    pub const PG_ALTER_10: &str = "https://www.postgresql.org/docs/10/sql-altertable.html";
    pub const PG_NOT_NULL: &str = "https://www.postgresql.org/docs/current/sql-altertable.html#SQL-ALTERTABLE-DESC-SET-DROP-NOT-NULL";
    pub const PG_CONSTRAINT: &str = "https://www.postgresql.org/docs/current/sql-altertable.html#SQL-ALTERTABLE-DESC-ADD-TABLE-CONSTRAINT";
    pub const PG_USING_INDEX: &str = "https://www.postgresql.org/docs/current/sql-altertable.html#SQL-ALTERTABLE-DESC-ADD-TABLE-CONSTRAINT-USING-INDEX";
    pub const PG_DETACH: &str = "https://www.postgresql.org/docs/current/sql-altertable.html#SQL-ALTERTABLE-DETACH-PARTITION";
    pub const PG_PARTITION_OF: &str =
        "https://www.postgresql.org/docs/current/sql-createtable.html#SQL-CREATETABLE-PARTITION";
    pub const PG_INDEX: &str =
        "https://www.postgresql.org/docs/current/sql-createindex.html#SQL-CREATEINDEX-CONCURRENTLY";
    pub const PG_DROP_INDEX: &str = "https://www.postgresql.org/docs/current/sql-dropindex.html";
    pub const PG_LOCKS: &str =
        "https://www.postgresql.org/docs/current/explicit-locking.html#LOCKING-TABLES";
    pub const PG_REINDEX: &str =
        "https://www.postgresql.org/docs/current/sql-reindex.html#SQL-REINDEX-CONCURRENTLY";
    pub const PG_REFRESH: &str =
        "https://www.postgresql.org/docs/current/sql-refreshmaterializedview.html";
    pub const PG_ENUM: &str = "https://www.postgresql.org/docs/current/sql-altertype.html";
    pub const PG_ENUM_11: &str = "https://www.postgresql.org/docs/11/sql-altertype.html";
    pub const PG_LOCK_TIMEOUT: &str =
        "https://www.postgresql.org/docs/current/runtime-config-client.html#GUC-LOCK-TIMEOUT";
    pub const MYSQL_ONLINE: &str =
        "https://dev.mysql.com/doc/refman/8.4/en/innodb-online-ddl-operations.html";
    pub const MYSQL_ALTER: &str = "https://dev.mysql.com/doc/refman/8.4/en/alter-table.html";
    pub const MYSQL_KEYS: &str =
        "https://dev.mysql.com/doc/refman/8.4/en/ansi-diff-foreign-keys.html";
    pub const MYSQL_DEFAULTS: &str =
        "https://dev.mysql.com/doc/refman/8.4/en/data-type-defaults.html";
    pub const MYSQL_COMMIT: &str = "https://dev.mysql.com/doc/refman/8.4/en/implicit-commit.html";
    pub const MARIA_INPLACE: &str =
        "https://mariadb.com/kb/en/innodb-online-ddl-operations-with-the-inplace-alter-algorithm/";
    pub const MARIA_ONLINE: &str = "https://mariadb.com/kb/en/innodb-online-ddl-overview/";
    pub const MSSQL_ALTER: &str =
        "https://learn.microsoft.com/en-us/sql/t-sql/statements/alter-table-transact-sql";
    pub const MSSQL_INDEX: &str =
        "https://learn.microsoft.com/en-us/sql/t-sql/statements/create-index-transact-sql";
    pub const MSSQL_RENAME: &str = "https://learn.microsoft.com/en-us/sql/relational-databases/system-stored-procedures/sp-rename-transact-sql";
    pub const ORACLE_ALTER: &str =
        "https://docs.oracle.com/en/database/oracle/oracle-database/19/sqlrf/ALTER-TABLE.html";
    pub const ORACLE_INDEX: &str =
        "https://docs.oracle.com/en/database/oracle/oracle-database/19/sqlrf/CREATE-INDEX.html";
    pub const SQLITE_ALTER: &str = "https://www.sqlite.org/lang_altertable.html";
    pub const CLICKHOUSE_COLUMN: &str =
        "https://clickhouse.com/docs/sql-reference/statements/alter/column";
    pub const CLICKHOUSE_ALTER: &str = "https://clickhouse.com/docs/sql-reference/statements/alter";
}

pub struct Rules<'a> {
    pub db: DatabaseType,
    pub family: Family,
    /// `None` is judged as the newest version.
    pub version: Option<Version>,
    pub baseline: Option<&'a Baseline>,
    pub out: Vec<Found>,
    /// Parts of the statement that were read and that no rule is about.
    pub unchecked: Vec<Why>,
}

impl<'a> Rules<'a> {
    pub fn new(db: DatabaseType, version: Option<Version>, baseline: Option<&'a Baseline>) -> Self {
        Self {
            db,
            family: Family::of(db),
            version,
            baseline,
            out: Vec::new(),
            unchecked: Vec::new(),
        }
    }

    /// `what` was read, and nothing is known about it here.
    fn no_rule(&mut self, what: String) {
        self.unchecked.push(Why::NoRule(what));
    }

    fn is_since(&self, major: u32, minor: u32, patch: u32) -> bool {
        self.version
            .is_none_or(|v| v >= Version::new(major, minor, patch))
    }

    fn applies(&self) -> Applies {
        Applies {
            engine: self.db.display_name(),
            from: None,
            before: None,
        }
    }

    fn add(
        &mut self,
        rule: &'static Rule,
        doc: &'static str,
        message: DisplayMessage,
        advice: DisplayMessage,
    ) -> &mut Found {
        let applies = self.applies();
        self.out.push(Found {
            rule,
            severity: rule.severity,
            message,
            advice,
            doc,
            applies,
        });
        self.out.last_mut().expect("just pushed")
    }

    /// The page of this engine that describes `ALTER TABLE`; empty when the
    /// rule needs no vendor to be true.
    fn alter_doc(&self) -> &'static str {
        match self.family {
            Family::Postgres => doc::PG_ALTER,
            Family::MySql => doc::MYSQL_ONLINE,
            Family::MariaDb => doc::MARIA_ONLINE,
            Family::SqlServer => doc::MSSQL_ALTER,
            Family::Oracle => doc::ORACLE_ALTER,
            Family::Sqlite => doc::SQLITE_ALTER,
            Family::ClickHouse => doc::CLICKHOUSE_COLUMN,
            Family::Other => "",
        }
    }

    /// Judge one statement. `model` is the schema before it runs.
    pub fn judge(&mut self, statement: &Statement, model: &Model, in_transaction: bool) {
        match statement {
            Statement::DropTable(names) => {
                for name in names {
                    // A table made and dropped again held nothing, and a temporary
                    // one is gone anyway.
                    if model.is_new(name) || name.last().starts_with('#') {
                        continue;
                    }
                    self.drop_table(name);
                }
            }
            Statement::DropSchema(name) => {
                self.add(
                    &DROP_SCHEMA,
                    "",
                    DisplayMessage::new(
                        "workbench.drift.rule_drop_schema",
                        format!("Drops {name} and everything in it."),
                    )
                    .with_arg("name", name.to_string()),
                    backup_advice(),
                );
            }
            Statement::Truncate(names) => {
                for name in names {
                    if model.is_new(name) || name.last().starts_with('#') {
                        continue;
                    }
                    self.add(
                        &TRUNCATE,
                        if self.family == Family::Postgres {
                            doc::PG_LOCKS
                        } else {
                            ""
                        },
                        DisplayMessage::new(
                            "workbench.drift.rule_truncate",
                            format!("Removes every row of {name}."),
                        )
                        .with_arg("table", name.to_string()),
                        backup_advice(),
                    );
                }
            }
            Statement::RenameTable(name) => self.rename(name.last(), None),
            Statement::RenameColumn(name) => {
                let mut parts: Vec<&str> = name.split('.').collect();
                let column = parts.pop().unwrap_or_default();
                let table = parts.pop().unwrap_or_default();
                self.rename(table, Some(column));
            }
            Statement::CreateIndex {
                name,
                table,
                concurrently,
                online,
                special,
            } => {
                if !model.is_new(table)
                    && self.family == Family::Other
                    && (*concurrently || *online)
                {
                    let option = if *concurrently {
                        "CONCURRENTLY"
                    } else {
                        "ONLINE"
                    };
                    self.no_rule(format!("CREATE INDEX {name} {option}"));
                } else if !model.is_new(table) {
                    self.create_index(name, table, *concurrently, *online, *special);
                }
                if *concurrently && in_transaction {
                    self.concurrently_in_transaction("CREATE INDEX CONCURRENTLY", doc::PG_INDEX);
                }
            }
            Statement::DropIndex { name, concurrently } => {
                if self.family == Family::Other && *concurrently {
                    self.no_rule(format!("DROP INDEX {name} CONCURRENTLY"));
                }
                if self.family == Family::Postgres && !concurrently {
                    self.add(
                        &DROP_INDEX_LOCK,
                        doc::PG_DROP_INDEX,
                        waits_message(&format!("DROP INDEX {name}"), None, Waits::Everyone),
                        DisplayMessage::new(
                            "workbench.drift.advice_drop_index",
                            "Use DROP INDEX CONCURRENTLY, in a migration that does not run in a transaction.",
                        ),
                    );
                }
                if *concurrently && in_transaction {
                    self.concurrently_in_transaction("DROP INDEX CONCURRENTLY", doc::PG_DROP_INDEX);
                }
            }
            Statement::LocksTable { what, concurrently } => {
                self.locks_table(what, *concurrently, in_transaction);
            }
            Statement::AllRows(name) => {
                if !model.is_new(name) {
                    self.add(
                        &ALL_ROWS,
                        "",
                        DisplayMessage::new(
                            "workbench.drift.rule_all_rows",
                            format!("Changes every row of {name} in one statement. Other changes to those rows wait until it ends."),
                        )
                        .with_arg("table", name.to_string()),
                        DisplayMessage::new(
                            "workbench.drift.advice_all_rows",
                            "Change the rows in batches, outside the schema migration.",
                        ),
                    );
                }
            }
            Statement::MergeDeletes(name) => {
                if !model.is_new(name) {
                    self.add(
                        &MERGE_DELETE,
                        "",
                        DisplayMessage::new(
                            "workbench.drift.rule_merge_delete",
                            format!("This MERGE deletes rows of {name}."),
                        )
                        .with_arg("table", name.to_string()),
                        DisplayMessage::new(
                            "workbench.drift.advice_merge_delete",
                            "Count the rows it would delete with a SELECT first, and keep a copy of them.",
                        ),
                    );
                }
            }
            Statement::AddEnumValue(name) if in_transaction && self.family == Family::Postgres => {
                self.enum_value(name);
            }
            Statement::AlterTable {
                table,
                actions,
                refuses_to_lock,
            } => {
                let known = model.table(table);
                let new = model.is_new(table);
                for action in actions {
                    if let Action::AddColumn(column) = action
                        && !new
                    {
                        self.add_column(table, column, *refuses_to_lock);
                        self.column_constraints(table, column, model, *refuses_to_lock);
                        continue;
                    }
                    self.action(table, known, new, action, *refuses_to_lock, in_transaction);
                }
            }
            Statement::CreateTable {
                partition_of: Some(parent),
                ..
            } => {
                if self.family == Family::Postgres && !model.is_new(parent) {
                    self.add(
                        &TABLE_LOCK,
                        doc::PG_PARTITION_OF,
                        waits_message(
                            "CREATE TABLE … PARTITION OF",
                            Some(parent),
                            Waits::Everyone,
                        ),
                        DisplayMessage::new(
                            "workbench.drift.advice_partition_of",
                            "It is quick once it has the lock, so limit the wait with SET lock_timeout. Making the table first and then running ATTACH PARTITION needs a weaker lock.",
                        ),
                    );
                }
            }
            Statement::CreateTable { table, columns, .. } if self.family == Family::MySql => {
                for column in columns.iter().filter(|c| c.references.is_some()) {
                    self.key_ignored(table, column, format!("CREATE TABLE {table} REFERENCES"));
                }
            }
            Statement::CreateTable { .. }
            | Statement::AddEnumValue(_)
            | Statement::SetLockTimeout
            | Statement::Begin
            | Statement::End
            | Statement::Harmless
            | Statement::NotChecked(_) => {}
        }
    }

    fn drop_table(&mut self, name: &Name) {
        self.add(
            &DROP_TABLE,
            "",
            DisplayMessage::new(
                "workbench.drift.rule_drop_table",
                format!("Drops the table {name} and its data."),
            )
            .with_arg("table", name.to_string()),
            backup_advice(),
        );
        self.still_used(name.last(), None);
    }

    fn still_used(&mut self, table: &str, column: Option<&str>) {
        let Some(baseline) = self.baseline else {
            return;
        };
        let users = users_of(baseline, table, column);
        if users.is_empty() {
            return;
        }
        let name = column.map_or(table.to_string(), |c| format!("{table}.{c}"));
        let more = users.len().saturating_sub(5);
        let mut listed = users[..users.len().min(5)].join(", ");
        if more > 0 {
            listed.push_str(&format!(" (+{more})"));
        }
        self.add(
            &STILL_USED,
            "",
            DisplayMessage::new(
                "workbench.drift.rule_still_used",
                format!("The baseline has code that names {name}: {listed}."),
            )
            .with_arg("name", name)
            .with_arg("objects", listed),
            DisplayMessage::new(
                "workbench.drift.advice_still_used",
                "Change that code first, in an earlier migration.",
            ),
        );
    }

    fn rename(&mut self, table: &str, column: Option<&str>) {
        let name = column.map_or(table.to_string(), |c| format!("{table}.{c}"));
        self.add(
            &RENAME,
            if self.family == Family::SqlServer {
                doc::MSSQL_RENAME
            } else {
                ""
            },
            DisplayMessage::new(
                "workbench.drift.rule_rename",
                format!("Renames {name}. Code that still uses the old name fails as soon as this runs."),
            )
            .with_arg("name", name),
            DisplayMessage::new(
                "workbench.drift.advice_rename",
                "Add the new name next to the old one, move the code over, then remove the old name in a later migration.",
            ),
        );
        self.still_used(table, column);
    }

    fn concurrently_in_transaction(&mut self, command: &str, doc: &'static str) {
        self.add(
            &CONCURRENTLY_TX,
            doc,
            DisplayMessage::new(
                "workbench.drift.rule_concurrently_tx",
                format!("{command} cannot run inside a transaction, and this migration runs in one."),
            )
            .with_arg("command", command),
            DisplayMessage::new(
                "workbench.drift.advice_concurrently_tx",
                "Put it in a migration of its own and turn the transaction off in the way your migration tool offers.",
            ),
        );
    }

    fn enum_value(&mut self, name: &Name) {
        let old = !self.is_since(12, 0, 0);
        let v12 = Some(Version::new(12, 0, 0));
        let (message, doc) = if old {
            (
                DisplayMessage::new(
                    "workbench.drift.rule_enum_refused",
                    format!(
                        "ALTER TYPE {name} ADD VALUE cannot run inside a transaction, and this migration runs in one."
                    ),
                )
                .with_arg("type", name.to_string()),
                doc::PG_ENUM_11,
            )
        } else {
            (
                DisplayMessage::new(
                    "workbench.drift.rule_enum_unusable",
                    format!(
                        "The new value of {name} cannot be used until this migration's transaction has ended."
                    ),
                )
                .with_arg("type", name.to_string()),
                doc::PG_ENUM,
            )
        };
        let found = self.add(
            &ENUM_VALUE_TX,
            doc,
            message,
            DisplayMessage::new(
                "workbench.drift.advice_enum",
                "Add the value in a migration of its own, before the one that uses it.",
            ),
        );
        if old {
            found.severity = Severity::Error;
            found.applies.before = v12;
        } else {
            found.applies.from = v12;
        }
    }

    fn create_index(
        &mut self,
        name: &str,
        table: &Name,
        concurrently: bool,
        online: bool,
        special: bool,
    ) {
        let what = if name.is_empty() {
            "CREATE INDEX".to_string()
        } else {
            format!("CREATE INDEX {name}")
        };
        let (doc, advice) = match self.family {
            Family::Postgres if !concurrently => (
                doc::PG_INDEX,
                DisplayMessage::new(
                    "workbench.drift.advice_index_pg",
                    "Use CREATE INDEX CONCURRENTLY, in a migration that does not run in a transaction.",
                ),
            ),
            Family::SqlServer if !online => (doc::MSSQL_INDEX, online_advice()),
            Family::Oracle if !online => (
                doc::ORACLE_INDEX,
                DisplayMessage::new(
                    "workbench.drift.advice_index_oracle",
                    "Add the word ONLINE, so rows can change while the index is built.",
                ),
            ),
            Family::MySql if special => (doc::MYSQL_ONLINE, quiet_advice()),
            Family::MariaDb if special => (doc::MARIA_ONLINE, quiet_advice()),
            _ => return,
        };
        self.add(
            &INDEX_LOCK,
            doc,
            waits_message(&what, Some(table), Waits::Writers),
            advice,
        );
    }

    fn locks_table(&mut self, what: &str, concurrently: bool, in_transaction: bool) {
        if self.family == Family::Other {
            self.no_rule(what.to_string());
            return;
        }
        if self.family != Family::Postgres {
            // `LOCK TABLES` says itself what it does; the rest is
            // PostgreSQL's.
            return;
        }
        if concurrently {
            if in_transaction && what.starts_with("REINDEX") {
                self.concurrently_in_transaction("REINDEX CONCURRENTLY", doc::PG_REINDEX);
            }
            return;
        }
        let (rule, doc, waits, advice) = match what {
            "VACUUM FULL" | "CLUSTER" => (
                &TABLE_REWRITE,
                doc::PG_LOCKS,
                Waits::Everyone,
                quiet_advice(),
            ),
            "REFRESH MATERIALIZED VIEW" => (
                &TABLE_LOCK,
                doc::PG_REFRESH,
                Waits::Everyone,
                DisplayMessage::new(
                    "workbench.drift.advice_refresh",
                    "Use REFRESH MATERIALIZED VIEW CONCURRENTLY. The view needs a unique index for it.",
                ),
            ),
            "REINDEX" | "REINDEX DATABASE" => (
                &TABLE_LOCK,
                doc::PG_REINDEX,
                Waits::Writers,
                DisplayMessage::new(
                    "workbench.drift.advice_reindex",
                    "Use REINDEX CONCURRENTLY, outside a transaction (PostgreSQL 12 and later).",
                ),
            ),
            _ => (&TABLE_LOCK, doc::PG_LOCKS, Waits::Everyone, quiet_advice()),
        };
        self.add(rule, doc, waits_message(what, None, waits), advice);
    }

    fn action(
        &mut self,
        table: &Name,
        known: Option<&Table>,
        new: bool,
        action: &Action,
        refuses_to_lock: bool,
        in_transaction: bool,
    ) {
        match action {
            Action::DropColumn(name) => {
                if new {
                    return;
                }
                let full = format!("{table}.{name}");
                self.add(
                    &DROP_COLUMN,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_drop_column",
                        format!("Drops the column {full} and its data."),
                    )
                    .with_arg("column", full),
                    DisplayMessage::new(
                        "workbench.drift.advice_drop_column",
                        "Release the code that no longer uses the column first, then drop it in a later migration.",
                    ),
                );
                self.still_used(table.last(), Some(name));
                if matches!(self.family, Family::Oracle | Family::Sqlite) {
                    self.rows_rewrite(&format!("DROP COLUMN {name}"), table, self.alter_doc());
                }
            }
            Action::ChangeColumn {
                name,
                column,
                online,
            } => {
                if !new {
                    self.change_column(table, known, name, column, *online, refuses_to_lock);
                }
            }
            Action::SetNotNull(name) => {
                if new {
                    return;
                }
                if self.family != Family::Postgres {
                    self.no_rule(format!("SET NOT NULL {name}"));
                    return;
                }
                // Since 12 a valid check that proves it saves the scan.
                if self.is_since(12, 0, 0) && known.is_some_and(|t| t.proves_not_null(name)) {
                    return;
                }
                self.add(
                    &SET_NOT_NULL,
                    doc::PG_NOT_NULL,
                    scan_message(&format!("SET NOT NULL {name}"), table, Waits::Everyone),
                    DisplayMessage::new(
                        "workbench.drift.advice_set_not_null",
                        "On PostgreSQL 12 and later, add CHECK (column IS NOT NULL) NOT VALID, validate it in a second migration, then set NOT NULL.",
                    ),
                );
            }
            Action::AddConstraint {
                name,
                kind,
                not_valid,
                using_index,
                online,
            } => {
                if !new {
                    self.add_constraint(table, name, kind, *not_valid, *using_index, *online);
                }
            }
            Action::AddIndex { name, special } => {
                if !new && !refuses_to_lock {
                    self.create_index(name, table, false, false, *special);
                }
            }
            Action::DropPrimaryKey if !new && self.family == Family::Other => {
                self.no_rule("DROP PRIMARY KEY".into());
            }
            Action::ConvertCharset if !new && self.family == Family::Other => {
                self.no_rule("CONVERT TO CHARACTER SET".into());
            }
            Action::DropPrimaryKey => {
                if !new && self.family.is_mysql_like() && !refuses_to_lock {
                    self.table_rewrite("DROP PRIMARY KEY", table, Waits::Writers, self.alter_doc());
                }
            }
            Action::RenameColumn(name) => {
                if !new {
                    self.rename(table.last(), Some(name));
                }
            }
            Action::RenameTable => {
                if !new {
                    self.rename(table.last(), None);
                }
            }
            Action::Rewrite(what) => {
                if new || refuses_to_lock {
                    return;
                }
                match self.family {
                    Family::Postgres => {
                        self.table_rewrite(what, table, Waits::Everyone, doc::PG_ALTER_NOTES)
                    }
                    // InnoDB rebuilds the table and lets rows change.
                    Family::MySql | Family::MariaDb => {
                        self.rows_rewrite(what, table, self.alter_doc());
                    }
                    _ => self.no_rule(what.clone()),
                }
            }
            Action::ConvertCharset => {
                if !new && !refuses_to_lock && self.family.is_mysql_like() {
                    self.table_rewrite(
                        "CONVERT TO CHARACTER SET",
                        table,
                        Waits::Writers,
                        self.alter_doc(),
                    );
                }
            }
            Action::DetachPartition { concurrently } => {
                if self.family == Family::Other {
                    self.no_rule("DETACH PARTITION".into());
                }
                if self.family != Family::Postgres {
                    return;
                }
                if *concurrently {
                    if in_transaction {
                        self.concurrently_in_transaction(
                            "DETACH PARTITION CONCURRENTLY",
                            doc::PG_DETACH,
                        );
                    }
                } else if self.is_since(14, 0, 0) {
                    let found = self.add(
                        &TABLE_LOCK,
                        doc::PG_DETACH,
                        waits_message("DETACH PARTITION", Some(table), Waits::Everyone),
                        DisplayMessage::new(
                            "workbench.drift.advice_detach",
                            "Use DETACH PARTITION … CONCURRENTLY, outside a transaction.",
                        ),
                    );
                    found.applies.from = Some(Version::new(14, 0, 0));
                }
            }
            Action::DropPartition(name) => {
                self.add(
                    &DROP_PARTITION,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_drop_partition",
                        format!("Drops the partition {name} of {table} and its rows."),
                    )
                    .with_arg("partition", name.clone())
                    .with_arg("table", table.to_string()),
                    backup_advice(),
                );
            }
            Action::Mutation(what) => self.rows_rewrite(what, table, doc::CLICKHOUSE_ALTER),
            // The lock of the ADD is held until the transaction ends.
            Action::ValidateConstraint(name)
                if in_transaction
                    && self.family == Family::Postgres
                    && !new
                    && known.is_some_and(|t| t.added_unchecked(name)) =>
            {
                self.add(
                    &VALIDATE_LATER,
                    doc::PG_CONSTRAINT,
                    scan_message(
                        &format!("VALIDATE CONSTRAINT {name}"),
                        table,
                        Waits::Writers,
                    ),
                    not_valid_advice(),
                );
            }
            // `judge` reads a new column with the schema at hand.
            Action::AddColumn(_)
            | Action::ValidateConstraint(_)
            | Action::Harmless
            | Action::Unknown(_) => {}
        }
    }

    fn table_rewrite(&mut self, what: &str, table: &Name, waits: Waits, doc: &'static str) {
        self.add(
            &TABLE_REWRITE,
            doc,
            rewrite_message(what, table, waits),
            staged_advice(),
        );
    }

    fn rows_rewrite(&mut self, what: &str, table: &Name, doc: &'static str) {
        self.add(
            &ROWS_REWRITE,
            doc,
            DisplayMessage::new(
                "workbench.drift.rule_rows_rewrite",
                format!("{what} writes every row of {table} again. That takes time and disk space on a large table."),
            )
            .with_arg("change", what)
            .with_arg("table", table.to_string()),
            quiet_advice(),
        );
    }

    fn add_column(&mut self, table: &Name, column: &Column, refuses_to_lock: bool) {
        let what = format!("ADD COLUMN {}", column.name);
        let no_value = matches!(column.default, ColumnDefault::None | ColumnDefault::Null)
            && !column.identity
            && !column.stored_generated
            && !column.virtual_generated;
        if column.not_null && no_value {
            self.not_null_without_default(table, &column.name);
        }
        match self.family {
            Family::Postgres => {
                if column.identity || column.stored_generated {
                    self.table_rewrite(&what, table, Waits::Everyone, doc::PG_ALTER_NOTES);
                    return;
                }
                let v11 = Some(Version::new(11, 0, 0));
                match &column.default {
                    ColumnDefault::None | ColumnDefault::Null => {}
                    ColumnDefault::PerRow(function) => {
                        let what = format!("{what} DEFAULT {function}()");
                        self.table_rewrite(&what, table, Waits::Everyone, doc::PG_ALTER_NOTES);
                    }
                    _ if !self.is_since(11, 0, 0) => {
                        let what = format!("{what} DEFAULT");
                        self.table_rewrite(&what, table, Waits::Everyone, doc::PG_ALTER_10);
                        if let Some(found) = self.out.last_mut() {
                            found.applies.before = v11;
                        }
                    }
                    ColumnDefault::Unknown(function) => {
                        self.add(
                            &TABLE_REWRITE,
                            doc::PG_ALTER_NOTES,
                            DisplayMessage::new(
                                "workbench.drift.rule_unknown_default",
                                format!("{what} rewrites {table} while nobody can use it, unless {function}() is marked STABLE or IMMUTABLE. SQLly does not know that function."),
                            )
                            .with_arg("change", what)
                            .with_arg("table", table.to_string())
                            .with_arg("function", function.clone()),
                            staged_advice(),
                        )
                        .severity = Severity::Warning;
                    }
                    ColumnDefault::Constant => {}
                }
                self.column_index(table, column);
            }
            Family::MySql | Family::MariaDb => {
                if (column.stored_generated || column.identity) && !refuses_to_lock {
                    self.table_rewrite(&what, table, Waits::Writers, self.alter_doc());
                }
                self.column_index(table, column);
            }
            Family::SqlServer => {
                if column.not_null && !no_value && (column.check || column.references.is_some()) {
                    self.add(
                        &TABLE_REWRITE,
                        doc::MSSQL_ALTER,
                        rewrite_message(&what, table, Waits::Everyone),
                        DisplayMessage::new(
                            "workbench.drift.advice_mssql_constraint",
                            "With a CHECK or REFERENCES in the same definition every row is written, in every edition. Add the column first and the constraint in a later migration.",
                        ),
                    );
                } else if column.not_null && !no_value {
                    self.add(
                        &TABLE_REWRITE,
                        doc::MSSQL_ALTER,
                        rewrite_message(&what, table, Waits::Everyone),
                        DisplayMessage::new(
                            "workbench.drift.advice_mssql_default",
                            "Enterprise edition adds a column with a constant default without this. Elsewhere add it as NULL, fill it in batches, then set NOT NULL.",
                        ),
                    )
                    .severity = Severity::Warning;
                }
                self.column_index(table, column);
            }
            Family::Sqlite => {
                let refused = if column.primary_key {
                    Some("PRIMARY KEY")
                } else if column.unique {
                    Some("UNIQUE")
                } else if column.stored_generated {
                    Some("GENERATED … STORED")
                } else {
                    None
                };
                if let Some(clause) = refused {
                    self.add(
                        &REFUSED_COLUMN,
                        doc::SQLITE_ALTER,
                        DisplayMessage::new(
                            "workbench.drift.rule_refused_column",
                            format!("SQLite refuses ADD COLUMN {} with {clause}.", column.name),
                        )
                        .with_arg("column", column.name.clone())
                        .with_arg("clause", clause),
                        DisplayMessage::new(
                            "workbench.drift.advice_refused_column",
                            "Add the plain column and create the index afterwards, or build a new table and copy the rows.",
                        ),
                    );
                }
            }
            Family::Oracle | Family::Other => {
                for (written, clause) in [
                    (column.primary_key, "PRIMARY KEY"),
                    (column.unique, "UNIQUE"),
                    (column.identity, "IDENTITY"),
                ] {
                    if written {
                        self.no_rule(format!("{what} {clause}"));
                    }
                }
            }
            Family::ClickHouse => {}
        }
    }

    /// CHECK and REFERENCES in the definition of a new column.
    fn column_constraints(
        &mut self,
        table: &Name,
        column: &Column,
        model: &Model,
        refuses_to_lock: bool,
    ) {
        let check = format!("ADD COLUMN {} CHECK", column.name);
        let key = format!("ADD COLUMN {} REFERENCES", column.name);
        // Every old row gets a value the constraint has to hold for.
        let filled =
            column.not_null || !matches!(column.default, ColumnDefault::None | ColumnDefault::Null);
        let rewrites = self.out.iter().any(|f| f.rule.id == TABLE_REWRITE.id);
        let parent = column.references.as_ref();
        let old_parent = parent.filter(|parent| !model.is_new(parent));
        match self.family {
            Family::Postgres => {
                let what = if column.check { &check } else { &key };
                if !rewrites && (column.check || parent.is_some() && filled) {
                    self.add(
                        &VALIDATE_LATER,
                        doc::PG_CONSTRAINT,
                        scan_message(what, table, Waits::Everyone),
                        DisplayMessage::new(
                            "workbench.drift.advice_constraint_later",
                            "Add the column alone first, then the constraint with NOT VALID, and run VALIDATE CONSTRAINT in a later migration.",
                        ),
                    );
                }
                if let Some(parent) = old_parent {
                    self.add(
                        &TABLE_LOCK,
                        doc::PG_CONSTRAINT,
                        waits_message(&key, Some(parent), Waits::Writers),
                        DisplayMessage::new(
                            "workbench.drift.advice_parent_lock",
                            "Run it when few people write to that table, and limit the wait for the lock with SET lock_timeout.",
                        ),
                    );
                }
            }
            Family::SqlServer => {
                if column.check && !rewrites {
                    self.add(
                        &TABLE_LOCK,
                        doc::MSSQL_ALTER,
                        waits_message(&check, Some(table), Waits::Everyone),
                        quiet_advice(),
                    );
                }
                if let Some(parent) = old_parent {
                    self.add(
                        &TABLE_LOCK,
                        doc::MSSQL_ALTER,
                        waits_message(&key, Some(parent), Waits::Everyone),
                        quiet_advice(),
                    );
                }
            }
            Family::MySql => {
                if column.check && !self.is_since(8, 4, 0) {
                    self.no_rule(check);
                } else if column.check && !refuses_to_lock && !rewrites {
                    self.table_rewrite(&check, table, Waits::Writers, doc::MYSQL_ALTER);
                    self.true_from(Version::new(8, 4, 0));
                }
                if parent.is_some() {
                    self.key_ignored(table, column, key);
                }
            }
            Family::MariaDb => {
                let measured = self.is_since(11, 2, 0);
                // A new column that is NULL everywhere gets its CHECK at once.
                if column.check && (!measured || filled) {
                    self.no_rule(check);
                }
                if parent.is_some() && measured {
                    self.rows_rewrite(&key, table, doc::MARIA_ONLINE);
                    self.true_from(Version::new(11, 2, 0));
                } else if parent.is_some() {
                    self.no_rule(key);
                }
            }
            Family::Oracle | Family::Sqlite | Family::ClickHouse | Family::Other => {
                if column.check {
                    self.no_rule(check);
                }
                // SQLite takes a key on a column that is NULL everywhere.
                if parent.is_some() && (self.family != Family::Sqlite || filled) {
                    self.no_rule(key);
                }
            }
        }
    }

    /// MySQL before 9 reads REFERENCES in a column and makes no key.
    fn key_ignored(&mut self, table: &Name, column: &Column, what: String) {
        if self.version.is_some_and(|v| v.major >= 9) {
            self.no_rule(what);
            return;
        }
        let full = format!("{table}.{}", column.name);
        self.add(
            &KEY_IGNORED,
            doc::MYSQL_KEYS,
            DisplayMessage::new(
                "workbench.drift.rule_key_ignored",
                format!("The server ignores REFERENCES in the definition of {full}. It makes no foreign key and reports no error."),
            )
            .with_arg("column", full),
            DisplayMessage::new(
                "workbench.drift.advice_key_ignored",
                "Add the key with ADD CONSTRAINT … FOREIGN KEY.",
            ),
        )
        .applies
        .before = Some(Version::new(9, 0, 0));
    }

    /// The finding added last holds from `version` on.
    fn true_from(&mut self, version: Version) {
        if let Some(found) = self.out.last_mut() {
            found.applies.from = Some(version);
        }
    }

    /// `ADD c int UNIQUE` builds an index over every row that is there, unless
    /// the statement was already said to rewrite the table.
    fn column_index(&mut self, table: &Name, column: &Column) {
        let kind = if column.primary_key {
            ConstraintKind::PrimaryKey
        } else if column.unique {
            ConstraintKind::Unique
        } else {
            return;
        };
        if !self.out.iter().any(|f| f.rule.id == TABLE_REWRITE.id) {
            self.add_constraint(table, "", &kind, false, false, false);
        }
    }

    fn not_null_without_default(&mut self, table: &Name, column: &str) {
        let advice = DisplayMessage::new(
            "workbench.drift.advice_not_null",
            "Give the column a default, or add it as NULL, fill it, then set NOT NULL.",
        );
        let full = format!("{table}.{column}");
        match self.family {
            Family::Postgres | Family::SqlServer | Family::Oracle | Family::Sqlite => {
                self.add(
                    &NOT_NULL_NO_DEFAULT,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_not_null_fails",
                        format!("{full} is NOT NULL and has no default. The statement fails if the table has rows."),
                    )
                    .with_arg("column", full),
                    advice,
                );
            }
            Family::MySql | Family::MariaDb => {
                self.add(
                    &NOT_NULL_NO_DEFAULT,
                    doc::MYSQL_DEFAULTS,
                    DisplayMessage::new(
                        "workbench.drift.rule_not_null_insert",
                        format!("{full} is NOT NULL and has no default. In strict mode an INSERT that leaves it out fails."),
                    )
                    .with_arg("column", full),
                    advice,
                )
                .severity = Severity::Warning;
            }
            Family::ClickHouse => {}
            Family::Other => self.no_rule(format!("ADD COLUMN {column} NOT NULL")),
        }
    }

    fn change_column(
        &mut self,
        table: &Name,
        known: Option<&Table>,
        name: &str,
        column: &Column,
        online: bool,
        refuses_to_lock: bool,
    ) {
        self.changed_clauses(known, name, column);
        let becomes_not_null = column.not_null && !known.is_some_and(|t| t.is_not_null(name));
        if becomes_not_null {
            self.column_not_null(table, name);
        }
        let written = column.full_type();
        if written.is_empty() {
            // Oracle's `MODIFY c NOT NULL` leaves the type as it is.
            return;
        }
        let after = known.map_or_else(|| written.clone(), |t| t.type_after(column));
        let new = after.as_str();
        let old = known.and_then(|t| t.type_of(name));
        let full = format!("{table}.{name}");
        let fits = old.map(|old| fit(self.family, old, new));
        if let Some(old) = old
            && matches!(fits, Some(Fit::Same | Fit::Wider))
        {
            self.collation(&full, old, new);
            let left_out = self.family.is_mysql_like()
                && !column.names_set()
                && has_character_set(self.family, new)
                && known.is_some_and(|t| t.may_lose_named_set(name));
            if left_out {
                self.add(
                    &TYPE_UNPROVEN,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_set_left_out",
                        format!("The new definition of {full} names no character set, so the column gets the table's default. SQLly does not know whether that is the one it has now."),
                    )
                    .with_arg("column", full.clone()),
                    DisplayMessage::new(
                        "workbench.drift.advice_set_left_out",
                        "Name the character set and the collation in the statement.",
                    ),
                );
            }
        }
        match (old, fits) {
            (Some(old), Some(Fit::Narrower)) => {
                self.add(
                    &NARROW_TYPE,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_narrow_type",
                        format!("Changes {full} from {old} to {new}. Values that do not fit are refused, cut or rounded."),
                    )
                    .with_arg("column", full)
                    .with_arg("old_type", old)
                    .with_arg("new_type", new),
                    DisplayMessage::new(
                        "workbench.drift.advice_narrow_type",
                        "Look for values that do not fit first, and keep a copy of the column until the change has proved itself.",
                    ),
                );
            }
            (_, None | Some(Fit::Unknown)) => {
                self.type_unproven(&full, new);
            }
            _ => {}
        }
        if fits == Some(Fit::Same) && self.family == Family::SqlServer && column.not_null {
            // The rows are read to prove it, under the lock of ALTER TABLE.
            self.add(
                &SET_NOT_NULL,
                doc::MSSQL_ALTER,
                scan_message(
                    &format!("ALTER COLUMN {name} NOT NULL"),
                    table,
                    Waits::Everyone,
                ),
                quiet_advice(),
            );
        }
        if refuses_to_lock {
            return;
        }
        let what = format!("{name} {written}");
        if fits == Some(Fit::Same) {
            if becomes_not_null && self.family.is_mysql_like() {
                self.rows_rewrite(&format!("{what} NOT NULL"), table, self.alter_doc());
            }
            return;
        }
        match self.family {
            Family::Postgres => {
                if !old.is_some_and(|old| postgres_keeps_files(old, new)) {
                    self.table_rewrite(&what, table, Waits::Everyone, doc::PG_ALTER_NOTES);
                }
            }
            Family::MySql | Family::MariaDb => {
                if !old.is_some_and(|old| mysql_extends_in_place(old, new)) {
                    if self.family == Family::MariaDb && self.is_since(11, 2, 0) {
                        // The table is copied while others write.
                        self.rows_rewrite(&what, table, doc::MARIA_ONLINE);
                        self.true_from(Version::new(11, 2, 0));
                    } else {
                        self.table_rewrite(&what, table, Waits::Writers, self.alter_doc());
                    }
                } else if becomes_not_null {
                    self.rows_rewrite(&format!("{what} NOT NULL"), table, self.alter_doc());
                }
            }
            // Only the catalog changes, unless rows are read for NOT NULL.
            Family::SqlServer
                if !column.not_null
                    && old.is_some_and(|old| sql_server_only_lengthens(old, new)) => {}
            Family::SqlServer if !online => {
                let since_2016 = self.version.is_none_or(|v| sql_server_year(v) >= 2016);
                self.add(
                    &TABLE_LOCK,
                    doc::MSSQL_ALTER,
                    waits_message(
                        &format!("ALTER COLUMN {what}"),
                        Some(table),
                        Waits::Everyone,
                    ),
                    if since_2016 {
                        online_advice()
                    } else {
                        staged_advice()
                    },
                );
            }
            Family::ClickHouse => self.rows_rewrite(&what, table, doc::CLICKHOUSE_COLUMN),
            _ => {}
        }
    }

    /// Another collation for a column whose values all fit.
    fn collation(&mut self, full: &str, old: &str, new: &str) {
        if !changes_collation(self.family, old, new) {
            return;
        }
        // The code page of a SQL Server column that is not national comes from
        // its collation.
        let code_page =
            self.family == Family::SqlServer && !new.trim_start().starts_with(['n', 'N']);
        if code_page {
            self.type_unproven(full, new);
            return;
        }
        self.add(
            &TYPE_UNPROVEN,
            self.alter_doc(),
            DisplayMessage::new(
                "workbench.drift.rule_collation",
                format!("Changes the collation of {full}. Sorting, comparisons and unique indexes follow the new one."),
            )
            .with_arg("column", full),
            DisplayMessage::new(
                "workbench.drift.advice_collation",
                "Look for queries that sort or compare this column, and for values that a unique index would now treat as equal.",
            ),
        );
    }

    fn type_unproven(&mut self, full: &str, new: &str) {
        self.add(
            &TYPE_UNPROVEN,
            self.alter_doc(),
            DisplayMessage::new(
                "workbench.drift.rule_type_unproven",
                format!("Changes {full} to {new}. SQLly could not tell whether every value fits the new type."),
            )
            .with_arg("column", full)
            .with_arg("new_type", new),
            DisplayMessage::new(
                "workbench.drift.advice_type_unproven",
                "Compare the old type with the new one. With a schema baseline SQLly knows the old type.",
            ),
        );
    }

    /// Clauses in the new definition of a column that is there already.
    fn changed_clauses(&mut self, known: Option<&Table>, name: &str, column: &Column) {
        let new_identity = column.identity && !known.is_some_and(|t| t.is_identity(name));
        for (written, clause) in [
            (column.check, "CHECK"),
            (column.references.is_some(), "REFERENCES"),
            (column.unique, "UNIQUE"),
            (column.primary_key, "PRIMARY KEY"),
            (
                column.stored_generated || column.virtual_generated,
                "GENERATED",
            ),
            (new_identity, "AUTO_INCREMENT"),
        ] {
            if written {
                self.no_rule(format!("MODIFY {name} {clause}"));
            }
        }
    }

    /// `name` can hold NULL now, or nobody knows, and gets NOT NULL.
    fn column_not_null(&mut self, table: &Name, name: &str) {
        match self.family {
            Family::MySql | Family::MariaDb => {
                let full = format!("{table}.{name}");
                self.add(
                    &SET_NOT_NULL,
                    self.alter_doc(),
                    DisplayMessage::new(
                        "workbench.drift.rule_mysql_not_null",
                        format!("Makes {full} NOT NULL. If a row holds NULL, the statement fails in strict mode. Without strict mode NULL turns into a value such as 0, and no error is reported."),
                    )
                    .with_arg("column", full),
                    DisplayMessage::new(
                        "workbench.drift.advice_mysql_not_null",
                        "Look for rows with NULL and fill them first.",
                    ),
                );
            }
            // Reported with the type.
            Family::SqlServer => {}
            _ => self.no_rule(format!("MODIFY {name} NOT NULL")),
        }
    }

    fn add_constraint(
        &mut self,
        table: &Name,
        name: &str,
        kind: &ConstraintKind,
        not_valid: bool,
        using_index: bool,
        online: bool,
    ) {
        let word = match kind {
            ConstraintKind::ForeignKey => "FOREIGN KEY",
            ConstraintKind::Check(_) => "CHECK",
            ConstraintKind::Unique => "UNIQUE",
            ConstraintKind::PrimaryKey => "PRIMARY KEY",
            ConstraintKind::Exclude => "EXCLUDE",
            ConstraintKind::NotNull(_) => "NOT NULL",
        };
        let what = if name.is_empty() {
            format!("ADD {word}")
        } else {
            format!("ADD CONSTRAINT {name} {word}")
        };
        let builds_index = matches!(
            kind,
            ConstraintKind::Unique | ConstraintKind::PrimaryKey | ConstraintKind::Exclude
        );
        match self.family {
            Family::Postgres if builds_index && !using_index => {
                self.add(
                    &CONSTRAINT_INDEX,
                    doc::PG_USING_INDEX,
                    waits_message(&what, Some(table), Waits::Everyone),
                    if *kind == ConstraintKind::Exclude {
                        quiet_advice()
                    } else {
                        DisplayMessage::new(
                            "workbench.drift.advice_constraint_index",
                            "Build the index with CREATE UNIQUE INDEX CONCURRENTLY first, then add the constraint with USING INDEX.",
                        )
                    },
                );
            }
            Family::Postgres if !builds_index && !not_valid => {
                let waits = if *kind == ConstraintKind::ForeignKey {
                    Waits::Writers
                } else {
                    Waits::Everyone
                };
                self.add(
                    &VALIDATE_LATER,
                    doc::PG_CONSTRAINT,
                    scan_message(&what, table, waits),
                    not_valid_advice(),
                );
            }
            Family::SqlServer if builds_index && !online => {
                self.add(
                    &CONSTRAINT_INDEX,
                    doc::MSSQL_ALTER,
                    waits_message(&what, Some(table), Waits::Writers),
                    online_advice(),
                );
            }
            Family::SqlServer if !builds_index && !not_valid => {
                self.add(
                    &VALIDATE_LATER,
                    doc::MSSQL_ALTER,
                    scan_message(&what, table, Waits::Everyone),
                    quiet_advice(),
                );
            }
            // In place only while foreign_key_checks is off.
            Family::MySql if *kind == ConstraintKind::ForeignKey => {
                self.table_rewrite(&what, table, Waits::Writers, doc::MYSQL_ONLINE);
                if let Some(found) = self.out.last_mut() {
                    found.severity = Severity::Warning;
                }
            }
            Family::MariaDb if *kind == ConstraintKind::ForeignKey => {
                self.add(
                    &ROWS_REWRITE,
                    doc::MARIA_INPLACE,
                    DisplayMessage::new(
                        "workbench.drift.rule_maria_key",
                        format!("{what} copies the whole table {table}, unless foreign_key_checks is off."),
                    )
                    .with_arg("change", what)
                    .with_arg("table", table.to_string()),
                    quiet_advice(),
                );
            }
            Family::MySql | Family::MariaDb if *kind == ConstraintKind::PrimaryKey => {
                self.rows_rewrite(&what, table, self.alter_doc());
            }
            // The index is built while others write.
            Family::MySql | Family::MariaDb if *kind == ConstraintKind::Unique => {}
            Family::MySql if !not_valid && self.is_since(8, 4, 0) => {
                self.table_rewrite(&what, table, Waits::Writers, doc::MYSQL_ALTER);
                self.true_from(Version::new(8, 4, 0));
            }
            Family::MariaDb if !not_valid && self.is_since(11, 2, 0) => {
                self.rows_rewrite(&what, table, doc::MARIA_ONLINE);
                self.true_from(Version::new(11, 2, 0));
            }
            // NOT VALID, USING INDEX, ONLINE: the way that is advised.
            Family::Postgres | Family::SqlServer => {}
            Family::MySql
            | Family::MariaDb
            | Family::Oracle
            | Family::Sqlite
            | Family::ClickHouse
            | Family::Other => self.no_rule(what),
        }
    }

    /// Said once for a migration that asks for a strong lock and sets no
    /// limit on the wait for it.
    pub fn no_lock_timeout(&mut self) {
        self.add(
            &LOCK_TIMEOUT,
            doc::PG_LOCK_TIMEOUT,
            DisplayMessage::new(
                "workbench.drift.rule_lock_timeout",
                "This migration waits for its lock without a limit, and every later query on the table waits behind it.",
            ),
            DisplayMessage::new(
                "workbench.drift.advice_lock_timeout",
                "Run SET lock_timeout = '5s' first and try again if it is reached.",
            ),
        );
    }

    /// Said once for a migration of several schema changes on an engine that
    /// commits each one.
    pub fn partial_failure(&mut self) {
        let doc = match self.family {
            Family::MySql | Family::MariaDb => doc::MYSQL_COMMIT,
            _ => "",
        };
        self.add(
            &PARTIAL_FAILURE,
            doc,
            DisplayMessage::new(
                "workbench.drift.rule_partial_failure",
                format!("{} commits each schema change by itself. If a later statement fails, the earlier ones stay.", self.db.display_name()),
            )
            .with_arg("engine", self.db.display_name()),
            DisplayMessage::new(
                "workbench.drift.advice_partial_failure",
                "Put one schema change in each migration.",
            ),
        );
    }
}

fn waits_message(what: &str, table: Option<&Name>, waits: Waits) -> DisplayMessage {
    match (table, waits) {
        (Some(table), Waits::Everyone) => DisplayMessage::new(
            "workbench.drift.rule_waits_all",
            format!("While {what} runs, nobody can read or write {table}."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
        (Some(table), Waits::Writers) => DisplayMessage::new(
            "workbench.drift.rule_waits_writes",
            format!("While {what} runs, nobody can write to {table}."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
        (None, Waits::Everyone) => DisplayMessage::new(
            "workbench.drift.rule_waits_all_unnamed",
            format!("While {what} runs, nobody can read or write the table."),
        )
        .with_arg("change", what),
        (None, Waits::Writers) => DisplayMessage::new(
            "workbench.drift.rule_waits_writes_unnamed",
            format!("While {what} runs, nobody can write to the table."),
        )
        .with_arg("change", what),
    }
}

fn scan_message(what: &str, table: &Name, waits: Waits) -> DisplayMessage {
    match waits {
        Waits::Everyone => DisplayMessage::new(
            "workbench.drift.rule_scan_all",
            format!("{what} reads every row of {table}. Until it is done nobody can read or write the table."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
        Waits::Writers => DisplayMessage::new(
            "workbench.drift.rule_scan_writes",
            format!("{what} reads every row of {table}. Until it is done nobody can write to the table."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
    }
}

fn rewrite_message(what: &str, table: &Name, waits: Waits) -> DisplayMessage {
    match waits {
        Waits::Everyone => DisplayMessage::new(
            "workbench.drift.rule_rewrite_all",
            format!("{what} rewrites the whole table {table}. Until it is done nobody can read or write it."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
        Waits::Writers => DisplayMessage::new(
            "workbench.drift.rule_rewrite_writes",
            format!("{what} rewrites the whole table {table}. Until it is done nobody can write to it."),
        )
        .with_arg("change", what)
        .with_arg("table", table.to_string()),
    }
}

fn backup_advice() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.advice_backup",
        "Check that nothing reads it any more and that a backup you have restored before exists.",
    )
}

fn not_valid_advice() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.advice_not_valid",
        "Add it with NOT VALID, then run VALIDATE CONSTRAINT in a second migration.",
    )
}

fn quiet_advice() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.advice_quiet",
        "Run it when the table is not in use, and try it on a copy first to see how long it takes.",
    )
}

fn staged_advice() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.advice_staged",
        "Add a new column without a default, fill it in batches, then move the code over to it.",
    )
}

fn online_advice() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.advice_online",
        "Add WITH (ONLINE = ON). Not every edition of SQL Server has it.",
    )
}
