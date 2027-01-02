//! Migration Preflight: reads migrations statement by statement and reports
//! what would lock, rewrite or lose data. Nothing is run and no database is
//! asked. A statement that was not understood is listed as not checked.

pub mod engine;
pub mod folders;
mod functions;
mod model;
pub mod render;
pub mod rules;
pub mod statement;
pub mod suppress;
pub mod types;

use std::collections::BTreeSet;

use serde::Serialize;
use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::DatabaseType;

use self::engine::{Family, Version, engine_named};
use self::folders::{Migration, Section, Tool, Transaction};
use self::model::Model;
use self::rules::{Applies, NOT_CHECKED, RULES, Rules};
use self::statement::{Action, Located, Statement, Why};
use crate::drift::baseline::Baseline;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn id(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Where something was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub file: String,
    /// Counted from 1.
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    /// The column after the last character, in characters like `column`.
    pub end_column: usize,
    /// Bytes of the file's text.
    pub start: usize,
    pub end: usize,
    /// The statement, shortened.
    pub statement: String,
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub rule: &'static str,
    pub severity: Severity,
    pub place: Place,
    pub message: DisplayMessage,
    pub advice: DisplayMessage,
    /// The vendor's page; empty where the rule needs none.
    pub doc: &'static str,
    pub applies: Applies,
    /// The reason in the comment that accepts it.
    pub allowed: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NotChecked {
    pub place: Place,
    pub why: Why,
    pub allowed: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub db: DatabaseType,
    pub version: Option<Version>,
    pub files: usize,
    /// Statements read, those not checked included.
    pub statements: usize,
    pub findings: Vec<Finding>,
    pub not_checked: Vec<NotChecked>,
    /// Files that could not be read, and why.
    pub unreadable: Vec<(String, String)>,
    /// Parts that undo a migration and were left out.
    pub down_skipped: usize,
    /// Parts that name other engines and were left out.
    pub other_engine_skipped: usize,
}

impl Report {
    /// Findings nobody has accepted.
    pub fn open(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|f| f.allowed.is_none())
    }

    pub fn unchecked(&self) -> usize {
        self.unreadable.len()
            + self
                .not_checked
                .iter()
                .filter(|n| n.allowed.is_none())
                .count()
    }

    pub fn count(&self, severity: Severity) -> usize {
        self.open().filter(|f| f.severity == severity).count()
    }

    /// Whether SQLly has rules about locks and rewrites for the engine. When
    /// it has not, a clean report says nothing about blocking.
    pub fn has_lock_rules(&self) -> bool {
        Family::of(self.db).has_lock_rules()
    }
}

pub struct Options<'a> {
    pub db: DatabaseType,
    /// `None` is judged as the newest version.
    pub version: Option<Version>,
    pub baseline: Option<&'a Baseline>,
    pub include_down: bool,
}

/// Whether the types and names of `baseline` say something about migrations
/// for `db`. One of another engine would clear or accuse the wrong statements.
pub fn baseline_fits(baseline: &Baseline, db: DatabaseType) -> bool {
    let family = Family::of(db);
    baseline.engine == db || family != Family::Other && family == Family::of(baseline.engine)
}

pub fn check(options: &Options<'_>, migrations: &[Migration]) -> Report {
    let mut report = Report {
        db: options.db,
        version: options.version,
        files: 0,
        statements: 0,
        findings: Vec::new(),
        not_checked: Vec::new(),
        unreadable: Vec::new(),
        down_skipped: 0,
        other_engine_skipped: 0,
    };
    let mut model = options
        .baseline
        .map(Model::from_baseline)
        .unwrap_or_default();
    for migration in migrations {
        model.next_migration();
        if migration.checked {
            report.files += 1;
            check_one(options, migration, &mut model, &mut report);
        } else {
            for section in &migration.sections {
                if !section.down && is_for(section, options.db) {
                    for found in read_section(options.db, migration, section) {
                        model.apply(&found.statement);
                    }
                }
            }
        }
    }
    report
}

/// Whether a Liquibase changeset runs on this engine: `postgresql,oracle`
/// names them, `!oracle` leaves one out. A name SQLly does not know keeps it
/// in.
fn is_for(section: &Section, db: DatabaseType) -> bool {
    let named = |name: &str| {
        engine_named(name).map(|named| named == db || Family::of(named) == Family::of(db))
    };
    let (out, only): (Vec<&String>, Vec<&String>) =
        section.only.iter().partition(|name| name.starts_with('!'));
    !out.iter().any(|name| named(&name[1..]) == Some(true))
        && (only.is_empty() || only.iter().any(|name| named(name) != Some(false)))
}

/// The statements of a section, with offsets into the whole file.
fn read_section(db: DatabaseType, migration: &Migration, section: &Section) -> Vec<Located> {
    let sql = fill_placeholders(&migration.text[section.start..section.end]);
    let mut found = statement::read(db, &sql);
    for located in &mut found {
        located.start += section.start;
        located.end += section.start;
    }
    found
}

/// Replace `${name}` by a word of the same length, so a name built from a
/// placeholder is read as a name. One that stands for more than a name makes
/// the statement unreadable, which is reported.
fn fill_placeholders(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(open) = rest.find("${") {
        let Some(close) = rest[open..].find('}').map(|c| open + c) else {
            break;
        };
        out.push_str(&rest[..open]);
        let inner = &rest[open + 2..close];
        if inner.is_empty() || inner.contains(['\n', '\'', '"', '$']) {
            out.push_str(&rest[open..=close]);
        } else {
            out.push_str("p_");
            out.extend(inner.bytes().map(|b| {
                if b.is_ascii_alphanumeric() {
                    b as char
                } else {
                    '_'
                }
            }));
            out.push('_');
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Statements that must run outside a transaction.
fn cannot_run_in_transaction(statement: &Statement) -> bool {
    match statement {
        Statement::CreateIndex { concurrently, .. } | Statement::DropIndex { concurrently, .. } => {
            *concurrently
        }
        Statement::LocksTable { what, concurrently } => {
            what == "VACUUM FULL" || *concurrently && what.starts_with("REINDEX")
        }
        _ => false,
    }
}

fn starts_in_transaction(transaction: Transaction, statements: &[Located]) -> bool {
    match transaction {
        Transaction::Always => true,
        Transaction::Never | Transaction::Unknown => false,
        Transaction::WhenSeveral => statements.len() > 1,
        Transaction::UnlessNoneCan => !statements
            .iter()
            .all(|s| cannot_run_in_transaction(&s.statement)),
    }
}

fn changes_schema(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::CreateTable { .. }
            | Statement::AlterTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::DropTable(_)
            | Statement::RenameTable(_)
            | Statement::RenameColumn(_)
            | Statement::Truncate(_)
    )
}

fn check_one(options: &Options<'_>, migration: &Migration, model: &mut Model, report: &mut Report) {
    let family = Family::of(options.db);
    let text = migration.text.as_str();
    let lines = LineStarts::new(text);
    let (first_finding, first_unchecked) = (report.findings.len(), report.not_checked.len());
    // Every statement of the file, for the comments that belong to one.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut left_out: Vec<(usize, usize)> = Vec::new();

    for (start, end, call) in &migration.not_sql {
        spans.push((*start, *end));
        report.statements += 1;
        report.not_checked.push(NotChecked {
            place: lines.place(&migration.path, text, *start, *end),
            why: Why::NotSql(call.clone()),
            allowed: None,
        });
    }

    for section in &migration.sections {
        if section.down && !options.include_down {
            report.down_skipped += 1;
            left_out.push((section.start, section.end));
            continue;
        }
        if !is_for(section, options.db) {
            report.other_engine_skipped += 1;
            left_out.push((section.start, section.end));
            continue;
        }
        let statements = read_section(options.db, migration, section);
        let mut in_transaction = starts_in_transaction(section.transaction, &statements);
        let mut schema_changes = 0;
        let (mut limit_set, mut limit_missed) = (false, false);
        for Located {
            start,
            end,
            statement,
        } in &statements
        {
            let (start, end) = (*start, *end);
            spans.push((start, end));
            report.statements += 1;
            let place = || lines.place(&migration.path, text, start, end);
            match statement {
                Statement::Begin => in_transaction = true,
                Statement::End => in_transaction = false,
                Statement::SetLockTimeout => limit_set = true,
                _ => {}
            }
            for why in unknown_parts(statement) {
                report.not_checked.push(NotChecked {
                    place: place(),
                    why,
                    allowed: None,
                });
            }
            let mut rules = Rules::new(options.db, options.version, options.baseline);
            rules.judge(statement, model, in_transaction);
            if family == Family::Postgres
                && !limit_set
                && !limit_missed
                && let Statement::AlterTable { table, .. } = statement
                && !model.is_new(table)
            {
                limit_missed = true;
                rules.no_lock_timeout();
            }
            if changes_schema(statement) {
                schema_changes += 1;
                if schema_changes == 2 && (family.is_mysql_like() || family == Family::Oracle) {
                    rules.partial_failure();
                }
            }
            for why in std::mem::take(&mut rules.unchecked) {
                report.not_checked.push(NotChecked {
                    place: place(),
                    why,
                    allowed: None,
                });
            }
            for found in rules.out {
                report.findings.push(Finding {
                    rule: found.rule.id,
                    severity: found.severity,
                    place: place(),
                    message: found.message,
                    advice: found.advice,
                    doc: found.doc,
                    applies: found.applies,
                    allowed: None,
                });
            }
            model.apply(statement);
        }
    }
    accept_allowed(
        options.db,
        migration,
        &lines,
        spans,
        &left_out,
        &mut report.findings,
        first_finding,
        &mut report.not_checked[first_unchecked..],
    );
    report.findings[first_finding..].sort_by_key(|f| f.place.start);
    report.not_checked[first_unchecked..].sort_by_key(|n| n.place.start);
}

/// What of a statement was not understood.
fn unknown_parts(statement: &Statement) -> Vec<Why> {
    match statement {
        Statement::NotChecked(why) => vec![why.clone()],
        Statement::CreateTable { query, .. } => query.iter().cloned().collect(),
        Statement::AlterTable { actions, .. } => actions
            .iter()
            .filter_map(|action| match action {
                Action::Unknown(near) => Some(Why::NotRecognised(near.clone())),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Apply the comments that silence rules to this file's findings, and report
/// the ones without a reason or without effect.
#[allow(clippy::too_many_arguments)]
fn accept_allowed(
    db: DatabaseType,
    migration: &Migration,
    lines: &LineStarts,
    mut spans: Vec<(usize, usize)>,
    left_out: &[(usize, usize)],
    findings: &mut Vec<Finding>,
    first_finding: usize,
    not_checked: &mut [NotChecked],
) {
    let text = migration.text.as_str();
    spans.sort_unstable();
    for allow in suppress::read(db.family(), text, migration.tool == Tool::Rails) {
        let skipped = left_out
            .iter()
            .any(|(start, end)| *start <= allow.start && allow.start < *end);
        if skipped {
            continue;
        }
        let place = lines.place(&migration.path, text, allow.start, allow.end);
        if allow.reason.is_empty() || allow.rules.is_empty() {
            findings.push(about_comment(
                db,
                &rules::ALLOW_REASON,
                place,
                DisplayMessage::new(
                    "workbench.drift.rule_allow_reason",
                    "This comment silences nothing, because it names no rule or gives no reason.",
                ),
            ));
            continue;
        }
        let target = suppress::statement_for(&allow, text, &spans).map(|at| spans[at]);
        let mut unused = BTreeSet::new();
        for id in &allow.rules {
            let mut used = false;
            if id == NOT_CHECKED {
                for item in not_checked.iter_mut() {
                    if Some((item.place.start, item.place.end)) == target {
                        item.allowed = Some(allow.reason.clone());
                        used = true;
                    }
                }
            }
            for finding in findings[first_finding..].iter_mut() {
                if finding.rule == id.as_str()
                    && Some((finding.place.start, finding.place.end)) == target
                {
                    finding.allowed = Some(allow.reason.clone());
                    used = true;
                }
            }
            if !used {
                unused.insert(id.as_str());
            }
        }
        for id in unused {
            let known = id == NOT_CHECKED || RULES.iter().any(|r| r.id == id);
            let message = if known {
                DisplayMessage::new(
                    "workbench.drift.rule_allow_unused",
                    format!(
                        "The rule {id} finds nothing in this statement, so this comment can go."
                    ),
                )
                .with_arg("rule", id)
            } else {
                DisplayMessage::new(
                    "workbench.drift.rule_allow_unknown",
                    format!("There is no rule named {id}."),
                )
                .with_arg("rule", id)
            };
            findings.push(about_comment(
                db,
                &rules::ALLOW_UNUSED,
                place.clone(),
                message,
            ));
        }
    }
}

fn about_comment(
    db: DatabaseType,
    rule: &'static rules::Rule,
    place: Place,
    message: DisplayMessage,
) -> Finding {
    Finding {
        rule: rule.id,
        severity: rule.severity,
        place,
        message,
        advice: DisplayMessage::new(
            "workbench.drift.advice_allow",
            "Write -- sqlly:allow rule-id: reason above the statement.",
        ),
        doc: "",
        applies: Applies {
            engine: db.display_name(),
            from: None,
            before: None,
        },
        allowed: None,
    }
}

struct LineStarts(Vec<usize>);

impl LineStarts {
    fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Self(starts)
    }

    fn line(&self, at: usize) -> usize {
        self.0.partition_point(|start| *start <= at)
    }

    fn place(&self, file: &str, text: &str, start: usize, end: usize) -> Place {
        let line = self.line(start);
        let end_line = self.line(end.saturating_sub(1).max(start));
        // A line end belongs to no column.
        let last = text[self.0[end_line - 1]..end].trim_end_matches(['\r', '\n']);
        Place {
            file: file.to_string(),
            line,
            column: text[self.0[line - 1]..start].chars().count() + 1,
            end_line,
            end_column: last.chars().count() + 1,
            start,
            end,
            statement: statement::excerpt(&text[start..end], 160),
        }
    }
}

/// The findings for a buffer in the editor: only schema changes, because
/// other rules there already watch the rest.
pub fn check_buffer(db: DatabaseType, version: Option<Version>, sql: &str) -> Report {
    let options = Options {
        db,
        version,
        baseline: None,
        include_down: false,
    };
    let mut report = check(&options, &[Migration::plain("", sql)]);
    report.findings.retain(|f| {
        f.rule != rules::ALL_ROWS.id
            && f.rule != rules::PARTIAL_FAILURE.id
            && f.rule != rules::LOCK_TIMEOUT.id
    });
    report.not_checked.retain(|n| {
        n.place
            .statement
            .get(..5)
            .is_some_and(|w| w.eq_ignore_ascii_case("ALTER"))
    });
    report
}

/// Whether the text can hold a schema change; cheap enough for every key.
pub fn may_change_schema(sql: &str) -> bool {
    sql.split(|c: char| !c.is_ascii_alphabetic() && c != '_')
        .any(|word| {
            ["alter", "drop", "truncate", "rename", "create", "sp_rename"]
                .iter()
                .any(|head| word.eq_ignore_ascii_case(head))
        })
}

/// Whether the engine's migrations are SQL that can be read here at all.
pub fn is_supported(db: DatabaseType) -> bool {
    db.speaks_sql() && !db.is_lance()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::baseline::{BaselineColumn, BaselineObject};

    fn options(db: DatabaseType, version: Option<&str>) -> Options<'static> {
        Options {
            db,
            version: version.and_then(Version::parse),
            baseline: None,
            include_down: false,
        }
    }

    fn open(db: DatabaseType, version: Option<&str>, sql: &str) -> Vec<&'static str> {
        let report = check(&options(db, version), &[Migration::plain("a.sql", sql)]);
        assert!(report.not_checked.is_empty(), "{:?}", report.not_checked);
        report
            .open()
            .map(|f| f.rule)
            .filter(|r| *r != "lock-timeout")
            .collect()
    }

    const PG: DatabaseType = DatabaseType::Postgres;

    #[test]
    fn each_rule_fires_on_its_statement_and_not_on_the_safe_way() {
        for (db, version, sql, expected) in [
            (PG, None, "DROP TABLE t", "drop-table"),
            (PG, None, "DROP SCHEMA s CASCADE", "drop-schema"),
            (PG, None, "ALTER TABLE t DROP COLUMN a", "drop-column"),
            (PG, None, "TRUNCATE t", "truncate-table"),
            (PG, None, "ALTER TABLE t RENAME COLUMN a TO b", "rename"),
            (PG, None, "CREATE INDEX i ON t (a)", "index-lock"),
            (PG, None, "DROP INDEX i", "drop-index-lock"),
            (
                PG,
                None,
                "ALTER TABLE t ADD c int NOT NULL",
                "not-null-no-default",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ADD c uuid DEFAULT gen_random_uuid()",
                "table-rewrite",
            ),
            (
                PG,
                Some("10"),
                "ALTER TABLE t ADD c int DEFAULT 1",
                "table-rewrite",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ALTER c SET NOT NULL",
                "set-not-null",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id)",
                "constraint-validation",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ADD CONSTRAINT u UNIQUE (a)",
                "constraint-index",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ADD c int UNIQUE",
                "constraint-index",
            ),
            (
                PG,
                None,
                "BEGIN; ALTER TABLE t ADD CONSTRAINT f CHECK (a > 0) NOT VALID; ALTER TABLE t VALIDATE CONSTRAINT f; COMMIT",
                "constraint-validation",
            ),
            (PG, None, "VACUUM FULL t", "table-rewrite"),
            (PG, None, "REFRESH MATERIALIZED VIEW v", "table-lock"),
            (
                PG,
                None,
                "CREATE TABLE p PARTITION OF t FOR VALUES IN (1)",
                "table-lock",
            ),
            (
                PG,
                None,
                "BEGIN; CREATE INDEX CONCURRENTLY i ON t (a); COMMIT",
                "concurrently-in-transaction",
            ),
            (
                PG,
                Some("11"),
                "BEGIN; ALTER TYPE e ADD VALUE 'x'; COMMIT",
                "enum-value-in-transaction",
            ),
            (PG, None, "UPDATE t SET a = 1", "all-rows"),
            (
                DatabaseType::MySql,
                None,
                "ALTER TABLE t CONVERT TO CHARACTER SET utf8mb4",
                "table-rewrite",
            ),
            (
                DatabaseType::MySql,
                None,
                "CREATE FULLTEXT INDEX i ON t (a)",
                "index-lock",
            ),
            (
                DatabaseType::SqlServer,
                None,
                "CREATE INDEX i ON t (a)",
                "index-lock",
            ),
            (
                DatabaseType::Oracle,
                None,
                "CREATE INDEX i ON t (a)",
                "index-lock",
            ),
            (
                DatabaseType::Sqlite,
                None,
                "ALTER TABLE t ADD COLUMN a int UNIQUE",
                "refused-column",
            ),
            (
                DatabaseType::ClickHouse,
                None,
                "ALTER TABLE t DELETE WHERE a = 1",
                "rows-rewrite",
            ),
            (
                DatabaseType::ClickHouse,
                None,
                "ALTER TABLE t MODIFY TTL d + INTERVAL 1 DAY",
                "rows-rewrite",
            ),
        ] {
            assert_eq!(open(db, version, sql), [expected], "{sql}");
        }
        for (db, version, sql) in [
            (PG, None, "CREATE INDEX CONCURRENTLY i ON t (a)"),
            (PG, Some("16"), "ALTER TABLE t ADD c int NOT NULL DEFAULT 1"),
            (
                PG,
                None,
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id) NOT VALID",
            ),
            (PG, None, "ALTER TABLE t VALIDATE CONSTRAINT f"),
            (
                PG,
                None,
                "ALTER TABLE t ADD CONSTRAINT f CHECK (a > 0) NOT VALID; BEGIN; ALTER TABLE t VALIDATE CONSTRAINT f; COMMIT",
            ),
            (
                PG,
                None,
                "ALTER TABLE t ADD CONSTRAINT u UNIQUE USING INDEX i",
            ),
            (
                PG,
                None,
                "CREATE TABLE n (a int); CREATE INDEX i ON n (a); DROP TABLE n",
            ),
            (
                PG,
                None,
                "CREATE TABLE n (a int) PARTITION BY LIST (a); CREATE TABLE p PARTITION OF n DEFAULT",
            ),
            (DatabaseType::MySql, None, "CREATE INDEX i ON t (a)"),
            (
                DatabaseType::SqlServer,
                None,
                "CREATE INDEX i ON t (a) WITH (ONLINE = ON)",
            ),
            (DatabaseType::Oracle, None, "CREATE INDEX i ON t (a) ONLINE"),
        ] {
            assert!(open(db, version, sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_new_table_does_not_hide_its_namesake_in_another_schema() {
        for (sql, rule) in [
            (
                "CREATE TABLE tmp.orders (a int); DROP TABLE orders",
                "drop-table",
            ),
            (
                "CREATE TEMP TABLE orders (a int); TRUNCATE public.orders",
                "truncate-table",
            ),
            (
                "CREATE TABLE orders (a int); ALTER TABLE app.orders DROP COLUMN a",
                "drop-column",
            ),
        ] {
            assert!(open(PG, None, sql).contains(&rule), "{sql}");
        }
    }

    #[test]
    fn lock_rules_stay_silent_on_an_engine_they_are_not_known_for() {
        let db = DatabaseType::CockroachDb;
        assert!(open(db, None, "CREATE INDEX i ON t (a)").is_empty());
        assert_eq!(open(db, None, "DROP TABLE t"), ["drop-table"]);
        let report = check(&options(db, None), &[Migration::plain("a", "SELECT 1")]);
        assert!(!report.has_lock_rules());
        assert!(!is_supported(DatabaseType::MongoDb));
    }

    #[test]
    fn earlier_migrations_tell_the_old_type() {
        let mut first = Migration::plain("1.sql", "CREATE TABLE t (a varchar(50), b int);");
        first.checked = false;
        let narrow = Migration::plain("2.sql", "ALTER TABLE t ALTER COLUMN a TYPE varchar(10);");
        let known = check(&options(PG, None), &[first, narrow.clone()]);
        assert!(known.open().any(|f| f.rule == "narrow-type"));
        let unknown = check(&options(PG, None), &[narrow]);
        assert!(unknown.open().any(|f| f.rule == "type-change-unproven"));
        assert!(!unknown.open().any(|f| f.rule == "narrow-type"));
    }

    #[test]
    fn not_null_on_a_known_type_still_reads_every_row() {
        let mut first = Migration::plain("1.sql", "CREATE TABLE t (a int);");
        first.checked = false;
        let second = Migration::plain("2.sql", "ALTER TABLE t ALTER COLUMN a int NOT NULL;");
        let report = check(&options(DatabaseType::SqlServer, None), &[first, second]);
        let rules: Vec<_> = report.open().map(|f| f.rule).collect();
        assert_eq!(rules, ["set-not-null"]);
    }

    #[test]
    fn a_longer_varchar_on_sql_server_is_no_finding() {
        let mut first = Migration::plain("1.sql", "CREATE TABLE t (a varchar(50));");
        first.checked = false;
        for (change, rules) in [
            ("varchar(100)", vec![]),
            ("varchar(max)", vec!["table-lock"]),
        ] {
            let sql = format!("ALTER TABLE t ALTER COLUMN a {change};");
            let second = Migration::plain("2.sql", sql);
            let options = options(DatabaseType::SqlServer, None);
            let report = check(&options, &[first.clone(), second]);
            let found: Vec<_> = report.open().map(|f| f.rule).collect();
            assert_eq!(found, rules, "{change}");
        }
    }

    #[test]
    fn a_changeset_that_leaves_an_engine_out_is_left_out() {
        let section = |names: &str| Section {
            start: 0,
            end: 0,
            transaction: Transaction::Always,
            down: false,
            only: names.split(',').map(str::to_string).collect(),
        };
        assert!(!is_for(&section("!postgresql"), PG));
        assert!(is_for(&section("!oracle"), PG));
        assert!(is_for(&section("postgresql,mysql"), PG));
        assert!(!is_for(&section("oracle,mysql"), PG));
        assert!(is_for(&section("somedb"), PG));
    }

    #[test]
    fn a_baseline_names_the_code_that_uses_what_goes() {
        let baseline = Baseline {
            objects: vec![
                BaselineObject {
                    kind: "TABLE".into(),
                    schema: "public".into(),
                    name: "t".into(),
                    columns: vec![BaselineColumn {
                        name: "a".into(),
                        data_type: "text".into(),
                        nullable: true,
                        ..BaselineColumn::default()
                    }],
                    ..BaselineObject::default()
                },
                BaselineObject {
                    kind: "VIEW".into(),
                    schema: "public".into(),
                    name: "v".into(),
                    definition: vec!["CREATE VIEW v AS SELECT a FROM t".into()],
                    ..BaselineObject::default()
                },
            ],
            ..Baseline::empty(PG)
        };
        let options = Options {
            baseline: Some(&baseline),
            ..options(PG, None)
        };
        let sql = "ALTER TABLE t DROP COLUMN a";
        let report = check(&options, &[Migration::plain("1.sql", sql)]);
        let used = report.open().find(|f| f.rule == "still-in-use").unwrap();
        assert!(used.message.contains("public.v"));
    }

    #[test]
    fn a_reason_accepts_a_finding_and_nothing_else_does() {
        let run = |sql: &str| check(&options(PG, None), &[Migration::plain("a.sql", sql)]);
        let good = run("-- sqlly:allow drop-table: replaced by u\nDROP TABLE t;\nDROP TABLE x;");
        assert_eq!(good.findings[0].allowed.as_deref(), Some("replaced by u"));
        assert_eq!(good.open().count(), 1);

        let bare = run("-- sqlly:allow drop-table\nDROP TABLE t;");
        let rules: Vec<_> = bare.open().map(|f| f.rule).collect();
        assert_eq!(rules, ["allow-without-reason", "drop-table"]);

        let wrong = run("-- sqlly:allow drop-tabel: x\nDROP TABLE t;");
        let rules: Vec<_> = wrong.open().map(|f| f.rule).collect();
        assert_eq!(rules, ["allow-unused", "drop-table"]);

        let unread = run("-- sqlly:allow not-checked: read by hand\nDO $$ BEGIN END $$;");
        assert_eq!(unread.not_checked.len(), 1);
        assert_eq!(unread.unchecked(), 0);
    }

    #[test]
    fn what_was_not_understood_is_counted() {
        let sql = "FROB x;\nALTER TABLE t WIBBLE, DROP COLUMN a;";
        let report = check(&options(PG, None), &[Migration::plain("a.sql", sql)]);
        assert_eq!(report.unchecked(), 2);
        assert_eq!(report.not_checked[1].place.line, 2);
        assert!(report.open().any(|f| f.rule == "drop-column"));
    }

    #[test]
    fn a_placeholder_is_a_name_and_nothing_more() {
        let name = "DROP TABLE ${schema}.t;";
        assert_eq!(fill_placeholders(name).len(), name.len());
        assert_eq!(open(PG, None, name), ["drop-table"]);
        let report = check(
            &options(PG, None),
            &[Migration::plain("a", "DROP ${what} t; ${all};")],
        );
        assert_eq!(report.unchecked(), 2);
    }

    #[test]
    fn down_parts_are_left_out_and_said_so() {
        let text = "-- migrate:up\nSELECT 1;\n-- migrate:down\nDROP TABLE t;\n";
        let migration = folders::read("1.sql".into(), text.into(), Tool::Dbmate);
        let up = check(&options(PG, None), std::slice::from_ref(&migration));
        assert_eq!((up.findings.len(), up.down_skipped), (0, 1));
        let both = Options {
            include_down: true,
            ..options(PG, None)
        };
        assert_eq!(check(&both, &[migration]).findings[0].place.line, 4);
    }

    #[test]
    fn flyway_runs_a_lone_concurrent_index_outside_a_transaction() {
        let run = |sql: &str| {
            let m = folders::read("V1__a.sql".into(), sql.into(), Tool::Flyway);
            check(&options(PG, None), &[m]).findings.len()
        };
        assert_eq!(run("CREATE INDEX CONCURRENTLY i ON t (a);"), 0);
        assert_eq!(run("SELECT 1; CREATE INDEX CONCURRENTLY i ON t (a);"), 1);
    }

    #[test]
    fn every_doc_is_an_https_page_and_rule_ids_are_unique() {
        let ids: BTreeSet<_> = RULES.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), RULES.len());
        let sql = "ALTER TABLE t ADD c int NOT NULL, ALTER d TYPE int, DROP COLUMN e";
        for finding in check(&options(PG, None), &[Migration::plain("a", sql)]).findings {
            assert!(finding.doc.starts_with("https://"), "{}", finding.rule);
        }
    }

    /// The statements in `cases` that give no error, no warning and no "Not
    /// checked", on a table `earlier` made in a migration before.
    fn silent<'a>(
        earlier: &str,
        cases: &[(DatabaseType, &'a str)],
    ) -> Vec<(DatabaseType, &'a str)> {
        cases
            .iter()
            .copied()
            .filter(|(db, sql)| {
                let mut first = Migration::plain("1.sql", earlier);
                first.checked = false;
                let report = check(
                    &options(*db, None),
                    &[first, Migration::plain("2.sql", *sql)],
                );
                report.unchecked() == 0
                    && report.count(Severity::Error) == 0
                    && report.count(Severity::Warning) == 0
            })
            .collect()
    }

    const MYSQL: DatabaseType = DatabaseType::MySql;
    const MARIA: DatabaseType = DatabaseType::MariaDb;
    const TSQL: DatabaseType = DatabaseType::SqlServer;
    const ORACLE: DatabaseType = DatabaseType::Oracle;

    #[test]
    fn a_type_that_loses_values_is_reported() {
        let earlier = "CREATE TABLE t (b longblob, d datetime, e datetime2(3), v varchar(10));";
        let found = silent(
            earlier,
            &[
                (MYSQL, "ALTER TABLE t MODIFY b blob"),
                (MYSQL, "ALTER TABLE t MODIFY d timestamp NULL"),
                (TSQL, "ALTER TABLE t ALTER COLUMN e datetime"),
                // The whole table is copied.
                (MYSQL, "ALTER TABLE t MODIFY v char(10)"),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_new_character_set_or_collation_is_reported() {
        let wide = "CREATE TABLE t (a varchar(20) CHARACTER SET utf8mb4);";
        let mut found = silent(
            wide,
            &[
                (
                    MYSQL,
                    "ALTER TABLE t MODIFY a varchar(20) CHARACTER SET latin1",
                ),
                (MARIA, "ALTER TABLE t CHANGE a a varchar(20) CHARSET latin1"),
                (
                    MYSQL,
                    "ALTER TABLE t MODIFY a varchar(20) COLLATE utf8mb4_bin",
                ),
            ],
        );
        found.extend(silent(
            "CREATE TABLE t (a varchar(20));",
            &[
                (
                    PG,
                    "ALTER TABLE t ALTER COLUMN a TYPE varchar(20) COLLATE \"C\"",
                ),
                (
                    TSQL,
                    "ALTER TABLE t ALTER COLUMN a varchar(20) COLLATE Latin1_General_BIN",
                ),
            ],
        ));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn constraints_written_in_a_column_are_reported() {
        let found = silent(
            "CREATE TABLE t (a int);",
            &[
                (PG, "ALTER TABLE t ADD c int DEFAULT 1 REFERENCES u (id)"),
                (PG, "ALTER TABLE t ADD c int REFERENCES u (id)"),
                (PG, "ALTER TABLE t ADD c int DEFAULT 1 CHECK (c > 0)"),
                (TSQL, "ALTER TABLE t ADD c int NULL REFERENCES u (id)"),
                (TSQL, "ALTER TABLE t ADD c int NULL CHECK (c > 0)"),
                (MYSQL, "ALTER TABLE t ADD c int CHECK (c > 0)"),
                (MYSQL, "ALTER TABLE t MODIFY a int CHECK (a > 0)"),
                (MARIA, "ALTER TABLE t ADD c int REFERENCES u (id)"),
                (ORACLE, "ALTER TABLE t ADD (c NUMBER CHECK (c > 0))"),
                (
                    DatabaseType::Sqlite,
                    "ALTER TABLE t ADD COLUMN c int DEFAULT 1 REFERENCES u (id)",
                ),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
        assert!(
            open(
                PG,
                None,
                "CREATE TABLE n (a int); ALTER TABLE n ADD c int CHECK (c > 0)"
            )
            .is_empty()
        );
    }

    #[test]
    fn new_clauses_on_an_old_column_are_reported() {
        let found = silent(
            "CREATE TABLE t (a int, b int);",
            &[
                (MYSQL, "ALTER TABLE t MODIFY a int AUTO_INCREMENT"),
                (
                    MYSQL,
                    "ALTER TABLE t MODIFY a int GENERATED ALWAYS AS (b + 1) STORED",
                ),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_query_that_calls_an_unknown_function_is_not_passed() {
        let found = silent(
            "",
            &[
                (PG, "SELECT purge_orders()"),
                (PG, "SELECT app.purge_orders(30)"),
                (PG, "SELECT * FROM app.purge_orders(30)"),
                (PG, "SELECT 1 WHERE app.purge_orders(30) > 0"),
                (PG, "(SELECT app.purge_orders(30))"),
                (PG, "VALUES (app.purge_orders(30))"),
                (
                    PG,
                    "WITH x AS (SELECT app.purge_orders(30)) SELECT * FROM x",
                ),
                (PG, "INSERT INTO log SELECT app.purge_orders(30)"),
                (PG, "EXPLAIN ANALYZE SELECT app.purge_orders(30)"),
                (MYSQL, "SELECT purge_orders()"),
                (ORACLE, "SELECT app.purge_orders(30) FROM dual"),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_query_with_built_in_functions_still_passes() {
        let cases = [
            (PG, "SELECT setval('s', (SELECT max(id) FROM t))"),
            (PG, "SELECT pg_catalog.set_config('search_path', '', false)"),
            (PG, "SELECT coalesce(max(id), 0) FROM t WHERE a IN (1, 2)"),
            (PG, "SELECT CAST(a AS numeric(10, 2)) FROM t"),
            (PG, "EXPLAIN DELETE FROM t"),
            (TSQL, "SELECT COUNT(*), GETDATE() FROM t"),
        ];
        assert_eq!(silent("", &cases), cases);
    }

    #[test]
    fn statements_that_change_rows_in_another_form_are_reported() {
        let found = silent(
            "",
            &[
                (PG, "EXPLAIN ANALYZE DELETE FROM t"),
                (PG, "EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET a = 1"),
                (MARIA, "ANALYZE DELETE FROM t"),
                (MARIA, "ANALYZE FORMAT=JSON DELETE FROM t"),
                (
                    PG,
                    "MERGE INTO t USING s ON t.id = s.id WHEN NOT MATCHED BY SOURCE THEN DELETE",
                ),
                (
                    TSQL,
                    "MERGE t USING s ON t.id = s.id WHEN NOT MATCHED BY SOURCE THEN DELETE;",
                ),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_new_constraint_is_never_passed_over() {
        let foreign = "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id)";
        let condition = "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0)";
        let found = silent(
            "CREATE TABLE t (a int);",
            &[
                (MARIA, foreign),
                (MYSQL, condition),
                (MARIA, condition),
                (ORACLE, foreign),
                (ORACLE, condition),
                (ORACLE, "ALTER TABLE t ADD CONSTRAINT p PRIMARY KEY (a)"),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_column_that_becomes_not_null_is_reported() {
        let earlier = "CREATE TABLE t (a int, b varchar(10), n int NOT NULL);";
        let found = silent(
            earlier,
            &[
                (MYSQL, "ALTER TABLE t MODIFY a int NOT NULL"),
                (MARIA, "ALTER TABLE t MODIFY a int NOT NULL"),
                (MYSQL, "ALTER TABLE t CHANGE a a int NOT NULL"),
                (MYSQL, "ALTER TABLE t MODIFY b varchar(20) NOT NULL"),
                (ORACLE, "ALTER TABLE t MODIFY a NOT NULL"),
                (ORACLE, "ALTER TABLE t MODIFY (a int NOT NULL)"),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
        // It was NOT NULL before.
        let same = [(MYSQL, "ALTER TABLE t MODIFY n int NOT NULL COMMENT 'x'")];
        assert_eq!(silent(earlier, &same), same);
    }

    #[test]
    fn a_baseline_tells_which_column_could_be_null() {
        let baseline = Baseline {
            objects: vec![BaselineObject {
                kind: "TABLE".into(),
                name: "t".into(),
                columns: vec![BaselineColumn {
                    name: "a".into(),
                    data_type: "int".into(),
                    nullable: true,
                    ..BaselineColumn::default()
                }],
                ..BaselineObject::default()
            }],
            ..Baseline::empty(MYSQL)
        };
        let options = Options {
            baseline: Some(&baseline),
            ..options(MYSQL, None)
        };
        let sql = "ALTER TABLE t MODIFY a int NOT NULL";
        let report = check(&options, &[Migration::plain("1.sql", sql)]);
        assert!(report.open().count() + report.unchecked() > 0);
    }

    /// The rules that find something, and what was not checked, for a change
    /// of a table `earlier` made.
    fn judged(
        db: DatabaseType,
        version: Option<&str>,
        earlier: &str,
        sql: &str,
    ) -> (Vec<&'static str>, usize) {
        let mut first = Migration::plain("1.sql", earlier);
        first.checked = false;
        let report = check(
            &options(db, version),
            &[first, Migration::plain("2.sql", sql)],
        );
        let rules = report.open().map(|f| f.rule).collect();
        (rules, report.unchecked())
    }

    #[test]
    fn a_rule_is_only_used_for_versions_it_is_known_for() {
        let table = "CREATE TABLE t (a int);";
        let key = "ALTER TABLE t ADD c int REFERENCES u (id)";
        let check = "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0)";
        for (db, version, sql, rules, unchecked) in [
            (MYSQL, Some("8.4.11"), key, vec!["ignored-foreign-key"], 0),
            (MYSQL, Some("5.7.44"), key, vec!["ignored-foreign-key"], 0),
            (MYSQL, None, key, vec!["ignored-foreign-key"], 0),
            (MYSQL, Some("9.1"), key, vec![], 1),
            (MYSQL, Some("8.4.11"), check, vec!["table-rewrite"], 0),
            (MYSQL, Some("8.0.36"), check, vec![], 1),
            (MARIA, Some("11.8.9"), key, vec!["rows-rewrite"], 0),
            (MARIA, Some("10.11"), key, vec![], 1),
            (MARIA, Some("11.8.9"), check, vec!["rows-rewrite"], 0),
            (MARIA, Some("10.11"), check, vec![], 1),
            // The column is NULL in every row.
            (
                MARIA,
                Some("11.8.9"),
                "ALTER TABLE t ADD c int CHECK (c > 0)",
                vec![],
                0,
            ),
        ] {
            let found = judged(db, version, table, sql);
            assert_eq!(found, (rules, unchecked), "{db:?} {version:?} {sql}");
        }
    }

    #[test]
    fn a_table_s_default_decides_when_a_definition_names_no_character_set() {
        let baseline = |default: &str| Baseline {
            objects: vec![BaselineObject {
                kind: "TABLE".into(),
                name: "t".into(),
                columns: vec![BaselineColumn {
                    name: "a".into(),
                    data_type: "varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin".into(),
                    nullable: true,
                    ..BaselineColumn::default()
                }],
                default_collation: default.into(),
                ..BaselineObject::default()
            }],
            ..Baseline::empty(MYSQL)
        };
        let rules = |default: &str| {
            let baseline = baseline(default);
            let options = Options {
                baseline: Some(&baseline),
                ..options(MYSQL, None)
            };
            let sql = "ALTER TABLE t MODIFY a varchar(20) COMMENT 'x'";
            let report = check(&options, &[Migration::plain("1.sql", sql)]);
            report.open().map(|f| f.rule).collect::<Vec<_>>()
        };
        assert!(rules("utf8mb4_bin").is_empty());
        assert_eq!(rules("utf8mb4_0900_ai_ci"), ["type-change-unproven"]);
        assert!(rules("latin1_swedish_ci").contains(&"narrow-type"));
        // An older file does not know it.
        assert!(rules("").is_empty());
        let named = "CREATE TABLE t (a varchar(20) CHARACTER SET latin1);";
        let change = "ALTER TABLE t MODIFY a varchar(20)";
        let found = judged(MYSQL, None, named, change);
        assert_eq!(found, (vec!["type-change-unproven"], 0));
    }

    #[test]
    fn a_key_to_a_new_table_keeps_nobody_waiting() {
        let sql = "CREATE TABLE u (id int PRIMARY KEY); ALTER TABLE t ADD c int REFERENCES u (id)";
        assert!(open(PG, None, sql).is_empty());
        let old = "ALTER TABLE t ADD c int REFERENCES u (id)";
        assert_eq!(open(PG, None, old), ["table-lock"]);
    }

    #[test]
    fn a_primary_key_makes_its_columns_not_null() {
        let table = "CREATE TABLE t (id int, PRIMARY KEY (id));";
        let found = judged(MYSQL, None, table, "ALTER TABLE t MODIFY id int NOT NULL");
        assert_eq!(found, (vec![], 0));
    }

    #[test]
    fn a_key_in_the_column_of_a_new_mysql_table_is_reported() {
        for (sql, count) in [
            (
                "CREATE TABLE n (a int REFERENCES u (id), b int REFERENCES w (id))",
                2,
            ),
            // Nothing is known about FROB, but the key is there.
            ("CREATE TABLE n (a int FROB REFERENCES u (id))", 1),
            (
                "CREATE TABLE n (a int, FOREIGN KEY (a) REFERENCES u (id))",
                0,
            ),
        ] {
            let found = open(MYSQL, Some("8.0.36"), sql);
            assert_eq!(found, vec!["ignored-foreign-key"; count], "{sql}");
        }
        let sql = "CREATE TABLE n (a int REFERENCES u (id))";
        assert_eq!(judged(MYSQL, Some("9.1"), "", sql), (vec![], 1));
        assert_eq!(judged(PG, None, "", sql), (vec![], 0));
    }

    #[test]
    fn the_query_that_fills_a_new_table_is_read() {
        let found = silent(
            "",
            &[
                (PG, "CREATE TABLE n AS SELECT app.purge_orders(30)"),
                (
                    PG,
                    "CREATE TABLE n (a) AS WITH x AS (SELECT purge()) SELECT * FROM x",
                ),
                (PG, "CREATE TABLE n AS EXECUTE fill"),
                (
                    MYSQL,
                    "CREATE TABLE n (a int) ENGINE=InnoDB SELECT purge() AS a",
                ),
                (MYSQL, "CREATE TABLE n (SELECT purge())"),
                (ORACLE, "CREATE TABLE n AS SELECT app.purge(1) a FROM dual"),
                (
                    DatabaseType::ClickHouse,
                    "CREATE TABLE n AS remote('h', d.t)",
                ),
            ],
        );
        assert!(found.is_empty(), "{found:?}");
        let fine = [
            (
                PG,
                "CREATE TABLE n AS SELECT count(*) AS c FROM t WITH NO DATA",
            ),
            (
                PG,
                "CREATE TABLE n (a int, b int GENERATED ALWAYS AS (a + 1) STORED) PARTITION BY RANGE (a)",
            ),
            (MYSQL, "CREATE TABLE n (d date) PARTITION BY HASH (YEAR(d))"),
            (
                DatabaseType::ClickHouse,
                "CREATE TABLE n AS u ENGINE = ReplacingMergeTree(v) ORDER BY a",
            ),
        ];
        assert_eq!(silent("", &fine), fine);
    }

    #[test]
    fn what_may_lock_is_not_checked_without_lock_rules() {
        let db = DatabaseType::CockroachDb;
        let cases = [
            "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0)",
            "ALTER TABLE t ADD c int REFERENCES u (id)",
            "ALTER TABLE t ADD c int UNIQUE",
            "ALTER TABLE t ADD c int NOT NULL",
            "ALTER TABLE t ALTER COLUMN a SET NOT NULL",
            "ALTER TABLE t ADD c int, ALGORITHM=INPLACE, LOCK=NONE",
            "CREATE INDEX CONCURRENTLY i ON t (a)",
            "LOCK TABLE t",
        ]
        .map(|sql| (db, sql));
        let found = silent("CREATE TABLE t (a int);", &cases);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_mariadb_foreign_key_copies_the_table_while_keys_are_checked() {
        let sql = "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id)";
        for version in [None, Some("10.11.6"), Some("11.8.9")] {
            let report = check(&options(MARIA, version), &[Migration::plain("a.sql", sql)]);
            let found: Vec<_> = report.open().collect();
            assert_eq!(found.len(), 1);
            assert!(
                found[0]
                    .message
                    .contains("unless foreign_key_checks is off")
            );
        }
    }
}
