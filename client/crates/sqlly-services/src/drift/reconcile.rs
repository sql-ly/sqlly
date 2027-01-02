//! The script that settles a drift, for a person to review and run. Nothing
//! here runs it. What removes something is written as a comment unless drops
//! were asked for, and what could not be proved is listed and left alone.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqllex::{CommentShape, StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType, Dialect};

use super::baseline::{BaselineColumn, BaselineObject};
use super::check::types::{is_text, may_lose};
use super::check::{Report, check, engine::Family, engine::Version, folders::Migration};
use super::collect::{NOT_IN_EFFECT, NOT_TRUSTED, PARTITION_BY};
use super::compare::{Comparison, Drift, DriftKind, describe_column};
use crate::admin::schema_plan::{comment_block, comparable_definition};
use crate::alter::{
    ColumnDef, DraftColumn, RenderOptions, TableDraft, TableSnapshot, diff, render,
};
use crate::identifier_quoting::{qualified_identifier, quote_identifier};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Make the database look like the baseline again.
    Restore,
    /// Keep what the database has: a migration for the other databases that
    /// still look like the baseline.
    Adopt,
}

/// What a script was made from, so it says how old it is and where it
/// belongs. No host and no user: a script is passed on.
#[derive(Clone, Debug)]
pub struct Basis {
    pub read_at: String,
    /// The name of the baseline file, without its folder.
    pub baseline: String,
    pub connection: String,
    pub database: String,
}

impl Basis {
    /// For a comparison that was read just now.
    pub fn now(baseline: &Path, profile: &ConnectionProfile) -> Self {
        // The database can be a path, or an address with options behind it.
        let database = profile.database.as_deref().unwrap_or_default();
        let database = database.split('?').next().unwrap_or_default();
        let database = database.rsplit(['/', '\\']).next().unwrap_or_default();
        Self {
            read_at: chrono::Local::now()
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string(),
            baseline: baseline
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            connection: profile.name.clone(),
            // An Oracle address holds the host.
            database: if database.contains('(') {
                String::new()
            } else {
                database.to_string()
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct Script {
    pub sql: String,
    /// Differences the script settles.
    pub settled: usize,
    /// Differences it only describes in a comment.
    pub manual: usize,
    /// What Migration Preflight says about the script.
    pub preflight: Report,
}

/// Where a step stands: what depends on tables goes first when it is dropped
/// and last when it is made.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    DropForeignKeys,
    DropViews,
    DropDependents,
    DropTables,
    Types,
    Tables,
    /// Defaults, checks and columns that use them are gone by now.
    DropRoutines,
    DropTypes,
    /// Checks and indexes may call them.
    Routines,
    Keys,
    ForeignKeys,
    Views,
    Triggers,
}

/// What the script finds and what it leaves.
type Sides<'a> = (Option<&'a BaselineObject>, Option<&'a BaselineObject>);

struct Step {
    stage: Stage,
    title: String,
    /// The table it makes or adds a primary key to.
    table: Option<(String, bool)>,
    /// `Err` is text for a person, written as a comment.
    sql: Result<String, String>,
}

pub fn script(
    comparison: &Comparison,
    direction: Direction,
    include_drops: bool,
    basis: &Basis,
) -> Script {
    let db = comparison.engine;
    let mut steps: Vec<Step> = Vec::new();
    // `from` is what the script finds, `to` what it leaves.
    let sides: Vec<Sides<'_>> = comparison
        .drifts
        .iter()
        .filter(|drift| drift.kind != DriftKind::Unproven)
        .map(|drift| match direction {
            Direction::Restore => (drift.live.as_ref(), drift.baseline.as_ref()),
            Direction::Adopt => (drift.baseline.as_ref(), drift.live.as_ref()),
        })
        .collect();
    let sides = used_first(sides);
    for (from, to) in &sides {
        if let Some(twin) = case_twin(db, &sides, *from, *to) {
            // Said once, for the one that is there.
            if let Some(from) = from {
                steps.push(Step {
                    stage: Stage::Tables,
                    title: title("Rename", from),
                    table: None,
                    sql: Err(format!(
                        "It should be named {}, which differs only by case. Rename it by hand: dropping it and making it anew would lose what is in it.",
                        twin.full_name()
                    )),
                });
            }
            continue;
        }
        // The table takes them along, and some cannot go before it.
        let goes_with_its_table = include_drops
            && to.is_none()
            && from.is_some_and(|part| {
                part.kind != "FOREIGN KEY"
                    && !part.table.is_empty()
                    && sides.iter().any(|(from, to)| {
                        to.is_none()
                            && from.is_some_and(|t| {
                                matches!(t.kind.as_str(), "TABLE" | "MATERIALIZED VIEW")
                                    && t.schema == part.schema
                                    && t.name == part.table
                            })
                    })
            });
        if !goes_with_its_table {
            settle(db, *from, *to, include_drops, &mut steps);
        }
    }
    if db.connection_kind() == ConnectionKind::MySqlWire {
        inline_primary_keys(&mut steps);
    }
    steps.sort_by_key(|s| s.stage);
    // What is used is made first and dropped last.
    for stage in [Stage::DropViews, Stage::DropRoutines] {
        let from = steps.partition_point(|s| s.stage < stage);
        let to = steps.partition_point(|s| s.stage <= stage);
        steps[from..to].reverse();
    }

    let settled = steps.iter().filter(|s| s.sql.is_ok()).count();
    let manual = steps.len() - settled;
    let mut sql = header(comparison, direction, basis);
    let schemas: BTreeSet<&str> = sides
        .iter()
        .filter(|(from, _)| from.is_none())
        .filter_map(|(_, to)| to.map(|t| t.schema.as_str()))
        .filter(|schema| !schema.is_empty())
        .collect();
    if !schemas.is_empty() {
        let schemas = Vec::from_iter(schemas).join(", ");
        let line = format!("It does not make schemas. These have to be there: {schemas}");
        sql.push_str("--\n");
        sql.push_str(&comment_block(&line));
        sql.push('\n');
    }
    for step in &steps {
        sql.push('\n');
        sql.push_str(&comment_block(&step.title));
        sql.push('\n');
        match &step.sql {
            Ok(text) => sql.push_str(&terminated(db, text)),
            Err(text) => sql.push_str(&comment_block(text)),
        }
        sql.push('\n');
    }
    let options = super::check::Options {
        db,
        version: comparison.live_version.as_deref().and_then(Version::parse),
        baseline: None,
        include_down: false,
    };
    let preflight = check(&options, &[Migration::plain("script.sql", sql.clone())]);
    Script {
        sql,
        settled,
        manual,
        preflight,
    }
}

/// Views and routines behind the ones their text names, as far as names
/// without spaces tell. Where two name each other the order stays.
fn used_first(sides: Vec<Sides<'_>>) -> Vec<Sides<'_>> {
    fn words(text: &str) -> impl Iterator<Item = String> {
        text.split(|c: char| !(c.is_alphanumeric() || "_$#".contains(c)))
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
    }
    let object = |at: usize| {
        let (from, to): Sides<'_> = sides[at];
        to.or(from).filter(|o| {
            matches!(
                o.kind.as_str(),
                "VIEW" | "MATERIALIZED VIEW" | "FUNCTION" | "PROCEDURE"
            )
        })
    };
    let mut named: HashMap<String, Vec<usize>> = HashMap::new();
    for at in 0..sides.len() {
        if let Some(object) = object(at) {
            named
                .entry(object.name.to_lowercase())
                .or_default()
                .push(at);
        }
    }
    let uses = |at: usize| -> BTreeSet<usize> {
        object(at)
            .map(|o| {
                words(&o.text())
                    .filter_map(|word| named.get(&word))
                    .flatten()
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut seen = vec![false; sides.len()];
    let mut order = Vec::with_capacity(sides.len());
    for start in 0..sides.len() {
        let mut open = vec![(start, false)];
        while let Some((at, ready)) = open.pop() {
            if ready {
                order.push(sides[at]);
            } else if !std::mem::replace(&mut seen[at], true) {
                open.push((at, true));
                open.extend(uses(at).into_iter().rev().map(|used| (used, false)));
            }
        }
    }
    order
}

/// Engines where `Orders` and `orders` can be one table, and are one column.
fn ignores_case(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
    )
}

/// The object on the other side whose name differs only by case.
fn case_twin<'a>(
    db: DatabaseType,
    sides: &[Sides<'a>],
    from: Option<&BaselineObject>,
    to: Option<&BaselineObject>,
) -> Option<&'a BaselineObject> {
    let (object, on_the_left) = match (from, to) {
        (Some(object), None) => (object, true),
        (None, Some(object)) => (object, false),
        _ => return None,
    };
    if !ignores_case(db) {
        return None;
    }
    sides
        .iter()
        .filter_map(|side| match side {
            (None, Some(other)) if on_the_left => Some(*other),
            (Some(other), None) if !on_the_left => Some(*other),
            _ => None,
        })
        .find(|other| {
            other.kind == object.kind
                && other.table.to_lowercase() == object.table.to_lowercase()
                && other.full_name().to_lowercase() == object.full_name().to_lowercase()
        })
}

/// MySQL accepts an AUTO_INCREMENT column only together with its key, so a
/// new table gets its primary key at once.
fn inline_primary_keys(steps: &mut Vec<Step>) {
    let mut keys = Vec::new();
    steps.retain(|step| match (&step.table, &step.sql) {
        (Some((table, true)), Ok(sql)) => {
            keys.push((table.clone(), sql.clone()));
            false
        }
        _ => true,
    });
    for (table, sql) in keys {
        let made = steps
            .iter_mut()
            .find_map(|step| match (&step.table, &mut step.sql) {
                (Some((name, false)), Ok(made)) if *name == table => Some(made),
                _ => None,
            });
        // The key's text ends in `ADD PRIMARY KEY (…)`.
        match (made, sql.find(" ADD PRIMARY KEY (")) {
            (Some(made), Some(at)) => {
                let key = &sql[at + " ADD ".len()..];
                if let Some(end) = made.rfind("\n)") {
                    made.insert_str(end, &format!(",\n    {key}"));
                }
            }
            _ => steps.push(Step {
                stage: Stage::Keys,
                title: format!("Create PRIMARY KEY {table}"),
                table: None,
                sql: Ok(sql),
            }),
        }
    }
}

fn header(comparison: &Comparison, direction: Direction, basis: &Basis) -> String {
    let mut out = String::from(match direction {
        Direction::Restore => {
            "-- Makes the database match its schema baseline.\n-- Review every statement before you run it.\n"
        }
        Direction::Adopt => {
            "-- Brings a database that matches the baseline to the schema of the one compared.\n-- Review every statement before you run it.\n"
        }
    });
    out.push_str(
        "-- The statements do not run as one transaction. If one fails, those before it stay:\n-- correct the cause and compare again.\n",
    );
    out.push_str("--\n");
    for (what, value) in [
        ("Schema read", &basis.read_at),
        ("Baseline", &basis.baseline),
        ("Connection", &basis.connection),
        ("Database", &basis.database),
    ] {
        if !value.is_empty() {
            out.push_str(&comment_block(&format!("{what}: {value}")));
            out.push('\n');
        }
    }
    let unproven: Vec<&Drift> = comparison
        .drifts
        .iter()
        .filter(|d| d.kind == DriftKind::Unproven)
        .collect();
    if !unproven.is_empty() {
        out.push_str("--\n-- Not touched, because it could not be compared:\n");
        for drift in unproven {
            let object = drift.object();
            let line = format!("{} {}: {}", object.kind, object.full_name(), drift.reason);
            out.push_str(&comment_block(&line));
            out.push('\n');
        }
    }
    out
}

fn title(verb: &str, object: &BaselineObject) -> String {
    format!("{verb} {} {}", object.kind, object.full_name())
}

fn drop_stage(kind: &str) -> Stage {
    match kind {
        "TABLE" => Stage::DropTables,
        "FOREIGN KEY" => Stage::DropForeignKeys,
        "VIEW" | "MATERIALIZED VIEW" | "TRIGGER" => Stage::DropViews,
        "FUNCTION" | "PROCEDURE" | "PACKAGE" | "PACKAGE BODY" => Stage::DropRoutines,
        "TYPE" | "TYPE BODY" => Stage::DropTypes,
        _ => Stage::DropDependents,
    }
}

fn create_stage(kind: &str) -> Stage {
    match kind {
        "TYPE" => Stage::Types,
        "TABLE" => Stage::Tables,
        "FOREIGN KEY" => Stage::ForeignKeys,
        "FUNCTION" | "PROCEDURE" | "PACKAGE" | "PACKAGE BODY" | "TYPE BODY" => Stage::Routines,
        "VIEW" | "MATERIALIZED VIEW" | "DICTIONARY" => Stage::Views,
        "TRIGGER" => Stage::Triggers,
        _ => Stage::Keys,
    }
}

fn settle(
    db: DatabaseType,
    from: Option<&BaselineObject>,
    to: Option<&BaselineObject>,
    include_drops: bool,
    steps: &mut Vec<Step>,
) {
    match (from, to) {
        (None, Some(to)) => {
            let sql = if to.kind == "TABLE" {
                create_table(db, to)
            } else {
                create(db, to, false)
            };
            let table = match to.kind.as_str() {
                "TABLE" => Some((to.name.clone(), false)),
                "PRIMARY KEY" => Some((to.table.clone(), true)),
                _ => None,
            };
            steps.push(Step {
                stage: create_stage(&to.kind),
                title: title("Create", to),
                table,
                sql,
            });
        }
        (Some(from), None) => steps.push(Step {
            stage: drop_stage(&from.kind),
            title: title("Drop", from),
            table: None,
            sql: drop(db, from, include_drops),
        }),
        (Some(from), Some(to)) if to.kind == "TABLE" => steps.push(Step {
            stage: Stage::Tables,
            title: title("Change", to),
            table: None,
            sql: alter_table(db, from, to, include_drops),
        }),
        (Some(from), Some(to)) => {
            let stage = create_stage(&to.kind);
            if let Some(why) = by_hand(db, from, to) {
                steps.push(Step {
                    stage,
                    title: title("Change", to),
                    table: None,
                    sql: Err(why),
                });
                return;
            }
            if let Ok(mut sql) = replace(db, to) {
                if db.connection_kind() == ConnectionKind::MySqlWire {
                    sql = format!("-- The account that runs this becomes its DEFINER.\n{sql}");
                }
                steps.push(Step {
                    stage,
                    title: title("Replace", to),
                    table: None,
                    sql: Ok(sql),
                });
                return;
            }
            // Made anew: the old one goes first, but only if the new one can
            // be made and drops are allowed.
            let created = create(db, to, true).map(|text| {
                if to.kind == "MATERIALIZED VIEW" {
                    format!("-- Its indexes went with the old one. Make them again too.\n{text}")
                } else {
                    text
                }
            });
            let dropped = drop(db, from, include_drops);
            let both = created.is_ok() && dropped.is_ok();
            let as_text = |sql: Result<String, String>| match sql {
                Ok(text) if both => Ok(text),
                Ok(text) | Err(text) => Err(text),
            };
            steps.push(Step {
                stage: drop_stage(&from.kind),
                title: title("Drop to change", from),
                table: None,
                sql: as_text(dropped),
            });
            steps.push(Step {
                stage,
                title: title("Create again", to),
                table: None,
                sql: as_text(created),
            });
        }
        (None, None) => {}
    }
}

/// Why the change of an object that is not a table is left to a person.
fn by_hand(db: DatabaseType, from: &BaselineObject, to: &BaselineObject) -> Option<String> {
    let bare = |object: &BaselineObject| {
        let text = object.text().replace(NOT_IN_EFFECT, "");
        comparable_definition(&text.replace(NOT_TRUSTED, ""))
    };
    let marks = |mark: &str| (from.text().contains(mark), to.text().contains(mark));
    if bare(from) == bare(to) {
        let why = match (marks(NOT_IN_EFFECT), marks(NOT_TRUSTED)) {
            ((false, true), _) => {
                "It should be there but disabled or not valid. Switch it off by hand."
            }
            ((true, false), _) => {
                "It is disabled or not valid. Switch it on, or build it again, by hand."
            }
            (_, (true, false)) => {
                "SQL Server has not checked the rows that were there against it. Use ALTER TABLE ... WITH CHECK CHECK CONSTRAINT by hand. It reads every row."
            }
            (_, (false, true)) => {
                "Here SQL Server has checked every row against it, on the other side it has not. Nothing has to be done."
            }
            _ => "",
        };
        if !why.is_empty() {
            return Some(why.into());
        }
    }
    let why = match (db.connection_kind(), to.kind.as_str()) {
        (ConnectionKind::PostgresWire, "TYPE") => {
            "Columns use the type, so it cannot be dropped. Use ALTER TYPE by hand."
        }
        (ConnectionKind::ClickHouseHttp, "MATERIALIZED VIEW") => {
            "It can hold rows of its own, which dropping it would lose. Its text names the database it was read from. Change it by hand."
        }
        (ConnectionKind::Tds, "VIEW") if has_word(db, &from.text(), "SCHEMABINDING") => {
            "A view with SCHEMABINDING can have indexes. Replacing it drops them, and SQLly does not read them. Change it by hand and make its indexes again."
        }
        _ => not_run(db, to)?,
    };
    Some(format!("{why} It should be:\n{}", to.text()))
}

fn has_word(db: DatabaseType, text: &str, word: &str) -> bool {
    StrictLexer::tokenize(text, db.family())
        .iter()
        .any(|t| t.text.eq_ignore_ascii_case(word))
}

/// ClickHouse gives these with the name of the database they were read from.
fn names_its_database(db: DatabaseType, object: &BaselineObject) -> bool {
    db.connection_kind() == ConnectionKind::ClickHouseHttp
        && matches!(
            object.kind.as_str(),
            "VIEW" | "MATERIALIZED VIEW" | "DICTIONARY"
        )
}

/// Why the stored text of an object is shown and not run: it would act in
/// another place, or make something else than what was read.
fn not_run(db: DatabaseType, object: &BaselineObject) -> Option<&'static str> {
    let text = object.text();
    let stored = matches!(
        object.kind.as_str(),
        "VIEW" | "MATERIALIZED VIEW" | "INDEX" | "FUNCTION" | "PROCEDURE" | "TRIGGER"
    );
    if names_its_database(db, object) || db == DatabaseType::CockroachDb && stored {
        return Some(
            "Its text can name the database it was read from. Check the names and run it by hand.",
        );
    }
    if db.connection_kind() == ConnectionKind::OracleNet {
        if object.kind == "VIEW" {
            return Some(
                "SQLly does not read the column names given to an Oracle view. Add them if it has any, and run it by hand.",
            );
        }
        if names_an_owner(db, object, &text) {
            return Some(
                "Its text names a schema and would act there. Check the name and run it by hand.",
            );
        }
    }
    text.contains(NOT_IN_EFFECT).then_some(
        "It should be there but disabled or not valid. Make it and switch it off by hand.",
    )
}

/// Whether Oracle source has a schema before its own name, or a trigger one
/// before its table.
fn names_an_owner(db: DatabaseType, object: &BaselineObject, text: &str) -> bool {
    let tokens: Vec<_> = StrictLexer::tokenize(text, db.family())
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect();
    let find = |word: &str| {
        tokens
            .iter()
            .position(|t| t.text.eq_ignore_ascii_case(word))
    };
    let has_owner = |name: usize| {
        tokens
            .get(name + 1)
            .is_some_and(|t| t.kind == TokenKind::Dot)
    };
    let words = object.kind.split(' ').count();
    let own_name = object.kind.split(' ').next().and_then(find);
    own_name.is_some_and(|at| has_owner(at + words))
        || object.kind == "TRIGGER" && find("ON").is_some_and(|at| has_owner(at + 1))
}

/// Whether the stored text is a statement that makes the object.
fn is_runnable(db: DatabaseType, object: &BaselineObject, text: &str) -> bool {
    // MySQL's catalog has the body of a routine only, which may itself begin
    // with CREATE.
    let body_only = db.connection_kind() == ConnectionKind::MySqlWire
        && matches!(object.kind.as_str(), "PROCEDURE" | "FUNCTION");
    if body_only {
        return false;
    }
    StrictLexer::tokenize(text, db.family())
        .iter()
        .find(|t| !t.is_trivia())
        .is_some_and(|t| {
            ["CREATE", "ALTER"]
                .iter()
                .any(|w| t.text.eq_ignore_ascii_case(w))
        })
}

/// The name in the text of a SQL Server module, when it is not the object's:
/// `sp_rename` and `ALTER SCHEMA … TRANSFER` leave the text as it was, so
/// running it would make or replace another object.
fn other_name(db: DatabaseType, object: &BaselineObject, text: &str) -> Option<String> {
    if db.connection_kind() != ConnectionKind::Tds || !is_module(object) {
        return None;
    }
    let tokens: Vec<_> = StrictLexer::tokenize(text, db.family())
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect();
    let at = tokens.iter().position(|t| {
        ["VIEW", "TRIGGER", "PROCEDURE", "PROC", "FUNCTION"]
            .iter()
            .any(|word| t.text.eq_ignore_ascii_case(word))
    })?;
    let mut parts: Vec<String> = Vec::new();
    for pair in tokens[at + 1..].chunks(2) {
        parts.push(pair[0].ident_text().into_owned());
        if !pair.get(1).is_some_and(|t| t.kind == TokenKind::Dot) {
            break;
        }
    }
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let schema = match parts.len() {
        // A trigger goes to the schema of its table, the others to that of
        // whoever runs the text.
        0 | 1 if object.kind == "TRIGGER" => object.schema.as_str(),
        0 | 1 => "dbo",
        n => parts[n - 2].as_str(),
    };
    let right = parts.last().is_some_and(|name| same(name, &object.name))
        && (object.schema.is_empty() || same(schema, &object.schema));
    (!right).then(|| parts.join("."))
}

fn is_module(object: &BaselineObject) -> bool {
    matches!(
        object.kind.as_str(),
        "VIEW" | "TRIGGER" | "PROCEDURE" | "FUNCTION"
    )
}

fn create(db: DatabaseType, object: &BaselineObject, again: bool) -> Result<String, String> {
    let text = object.text();
    if let Some(name) = other_name(db, object, &text) {
        return Err(format!(
            "Its text names {name}, not {}: it was renamed or moved after it was made. Correct the name and run it by hand:\n{text}",
            object.full_name()
        ));
    }
    if let Some(why) = not_run(db, object) {
        return Err(format!("{why} Its definition is:\n{text}"));
    }
    if is_runnable(db, object, &text) {
        return Ok(text);
    }
    let verb = if again { "change" } else { "create" };
    Err(format!(
        "SQLly cannot write the statement to {verb} it. Its definition is:\n{text}"
    ))
}

/// A statement that replaces the old one in place, where the engine has it.
fn replace(db: DatabaseType, object: &BaselineObject) -> Result<String, ()> {
    let text = object.text();
    if !is_runnable(db, object, &text) || other_name(db, object, &text).is_some() {
        return Err(());
    }
    let tokens: Vec<_> = StrictLexer::tokenize(&text, db.family())
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect();
    let word = |at: usize, word: &str| {
        tokens
            .get(at)
            .is_some_and(|t| t.text.eq_ignore_ascii_case(word))
    };
    if !word(0, "CREATE") {
        return Err(());
    }
    if word(1, "OR") {
        return Ok(text);
    }
    // SQL Server 2016 SP1 and later.
    if db.connection_kind() == ConnectionKind::Tds && is_module(object) {
        let end = tokens[0].span.end;
        return Ok(format!("{} OR ALTER{}", &text[..end], &text[end..]));
    }
    Err(())
}

fn drop(db: DatabaseType, object: &BaselineObject, allowed: bool) -> Result<String, String> {
    let Some(sql) = drop_sql(db, object) else {
        return Err("SQLly cannot write the statement to drop it.".into());
    };
    if names_its_database(db, object) {
        return Err(format!(
            "SQLly leaves the views and dictionaries of ClickHouse to you. To drop it:\n{sql}"
        ));
    }
    if allowed { Ok(sql) } else { Err(sql) }
}

fn drop_sql(db: DatabaseType, object: &BaselineObject) -> Option<String> {
    let kind = db.connection_kind();
    let schema = Some(object.schema.as_str());
    let full = qualified_identifier(db, schema, &object.name);
    let table = qualified_identifier(db, schema, &object.table);
    let name = quote_identifier(db, &object.name);
    // A name the server made up is not the same everywhere.
    let unnamed = object.name.starts_with('(');
    Some(match object.kind.as_str() {
        "TABLE" | "VIEW" | "MATERIALIZED VIEW" | "TYPE" | "DICTIONARY" | "PACKAGE"
        | "PACKAGE BODY" | "TYPE BODY" => format!("DROP {} {full}", object.kind),
        "INDEX" => match kind {
            ConnectionKind::Tds | ConnectionKind::MySqlWire => {
                format!("DROP INDEX {name} ON {table}")
            }
            ConnectionKind::ClickHouseHttp => format!("ALTER TABLE {table} DROP INDEX {name}"),
            _ => format!("DROP INDEX {full}"),
        },
        "PRIMARY KEY" if kind == ConnectionKind::MySqlWire => {
            format!("ALTER TABLE {table} DROP PRIMARY KEY")
        }
        "FOREIGN KEY" if kind == ConnectionKind::MySqlWire => {
            format!("ALTER TABLE {table} DROP FOREIGN KEY {name}")
        }
        "PRIMARY KEY"
        | "UNIQUE CONSTRAINT"
        | "FOREIGN KEY"
        | "CHECK CONSTRAINT"
        | "EXCLUSION CONSTRAINT"
            if !unnamed =>
        {
            format!("ALTER TABLE {table} DROP CONSTRAINT {name}")
        }
        // PostgreSQL names a routine with its arguments, already SQL.
        "FUNCTION" | "PROCEDURE" if kind == ConnectionKind::PostgresWire => {
            let (routine, arguments) = object.name.split_once('(')?;
            format!(
                "DROP {} {}({arguments}",
                object.kind,
                qualified_identifier(db, schema, routine)
            )
        }
        "FUNCTION" | "PROCEDURE" => format!("DROP {} {full}", object.kind),
        "TRIGGER" if kind == ConnectionKind::PostgresWire => {
            format!("DROP TRIGGER {name} ON {table}")
        }
        "TRIGGER" => format!("DROP TRIGGER {full}"),
        _ => return None,
    })
}

/// Engines whose tables are made from their columns here. The others keep
/// the statement that made the table.
fn builds_tables(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::OracleNet
    )
}

fn create_table(db: DatabaseType, table: &BaselineObject) -> Result<String, String> {
    if !builds_tables(db) {
        return create(db, table, false);
    }
    if table.columns.is_empty() {
        return Err("Its columns are not known.".into());
    }
    let lines: Vec<String> = table
        .columns
        .iter()
        .map(|c| format!("    {}", column_sql(db, c)))
        .collect();
    let text = table.text();
    let partitions = text
        .strip_prefix(PARTITION_BY)
        .map(|key| format!(" PARTITION BY {key}"))
        .unwrap_or_default();
    Ok(format!(
        "{}CREATE TABLE {} (\n{}\n){partitions}",
        sequences(db, table, &table.columns.iter().collect::<Vec<_>>()),
        qualified_identifier(db, Some(&table.schema), &table.name),
        lines.join(",\n")
    ))
}

/// A PostgreSQL `serial` column draws from a sequence, which is not in the
/// baseline and has to be there first.
fn sequences(db: DatabaseType, table: &BaselineObject, columns: &[&BaselineColumn]) -> String {
    if Family::of(db) != Family::Postgres {
        return String::new();
    }
    let mut out = String::new();
    for column in columns {
        let Some(name) = column
            .default
            .as_deref()
            .and_then(|d| d.strip_prefix("nextval('")?.strip_suffix("'::regclass)"))
        else {
            continue;
        };
        let name = name.replace("''", "'");
        out.push_str(&format!("CREATE SEQUENCE IF NOT EXISTS {name};\n"));
        out.push_str(&comment_block(&format!(
            "If only this column uses it, run afterwards: ALTER SEQUENCE {name} OWNED BY {}.{}",
            qualified_identifier(db, Some(&table.schema), &table.name),
            quote_identifier(db, &column.name)
        )));
        out.push('\n');
    }
    out
}

fn is_computed(column: &BaselineColumn) -> bool {
    column.extra.starts_with("AS ") || column.extra.contains(" AS (")
}

fn column_sql(db: DatabaseType, column: &BaselineColumn) -> String {
    let name = quote_identifier(db, &column.name);
    let null = if column.nullable { "" } else { " NOT NULL" };
    if is_computed(column) {
        // SQL Server takes the type from the expression.
        return if db.connection_kind() == ConnectionKind::Tds {
            format!("{name} {}", column.extra)
        } else {
            format!("{name} {} {}{null}", column.data_type, column.extra)
        };
    }
    let mut out = format!("{name} {}", column.data_type);
    // Oracle wants the default before NOT NULL; the others take it there too.
    if let Some(default) = &column.default {
        out.push_str(&format!(" DEFAULT {default}"));
    }
    if db.connection_kind() == ConnectionKind::OracleNet && !column.extra.is_empty() {
        out.push_str(&format!(" {}", column.extra));
        out.push_str(null);
    } else {
        out.push_str(null);
        if !column.extra.is_empty() {
            out.push_str(&format!(" {}", column.extra));
        }
    }
    out
}

fn alter_table(
    db: DatabaseType,
    from: &BaselineObject,
    to: &BaselineObject,
    include_drops: bool,
) -> Result<String, String> {
    let wanted = || {
        let columns: Vec<String> = to
            .columns
            .iter()
            .map(|c| format!("{} {}", c.name, describe_column(c)))
            .collect();
        format!(
            "SQLly cannot write this change. The table should be:\n{}\n{}",
            columns.join("\n"),
            to.text()
        )
    };
    let by_name =
        |object: &BaselineObject, name: &str| object.columns.iter().any(|c| c.name == name);
    // Identity, AUTO_INCREMENT and generated columns cannot be changed here
    // without losing that clause, and a table SQLly knows only by its stored
    // statement would lose what is in it.
    let clause_changes = to.columns.iter().any(|c| {
        from.columns
            .iter()
            .find(|f| f.name == c.name)
            .map_or(!c.extra.is_empty(), |f| {
                f.extra != c.extra
                    || !c.extra.is_empty() && describe_column(f) != describe_column(c)
            })
    });
    // `Name` for `name` is a rename; a drop would lose the values.
    let renamed = ignores_case(db)
        && to.columns.iter().any(|c| {
            !by_name(from, &c.name)
                && from
                    .columns
                    .iter()
                    .any(|f| f.name.to_lowercase() == c.name.to_lowercase())
        });
    // How a table is partitioned cannot be changed.
    let other_text = comparable_definition(&from.text()) != comparable_definition(&to.text());
    if !builds_tables(db) || clause_changes || renamed || other_text {
        return Err(wanted());
    }
    let def = |c: &BaselineColumn| ColumnDef {
        name: c.name.clone(),
        data_type: c.data_type.clone(),
        nullable: c.nullable,
        identity: false,
        default: c.default.clone(),
        default_constraint_name: c.default_name.clone(),
    };
    let snapshot = TableSnapshot {
        schema: Some(from.schema.clone()).filter(|s| !s.is_empty()),
        table: from.name.clone(),
        columns: from.columns.iter().map(def).collect(),
        // MySQL clears a description that a change does not repeat; this
        // makes the renderer say so.
        comment_read_error: Some("it is not in a baseline".into()),
        ..TableSnapshot::default()
    };
    // A type that may cut, round or refuse a value waits like a drop. The
    // column's other changes do not.
    let family = Family::of(db);
    let old = |c: &BaselineColumn| from.columns.iter().find(|f| f.name == c.name);
    let narrows =
        |c: &BaselineColumn| old(c).is_some_and(|f| may_lose(family, &f.data_type, &c.data_type));
    let base = |t: &str| t.split('(').next().unwrap_or(t).trim().to_ascii_lowercase();
    let kind = db.connection_kind();
    // Changes that take off what a baseline does not hold, with or without
    // drops.
    let loses_more = |c: &BaselineColumn| {
        old(c).is_some_and(|f| {
            let other_type = f.data_type != c.data_type || f.nullable != c.nullable;
            match kind {
                ConnectionKind::Tds => other_type,
                ConnectionKind::MySqlWire => other_type || f.default != c.default,
                _ => false,
            }
        })
    };
    let waiting = |c: &BaselineColumn| loses_more(c) || !include_drops && narrows(c);
    let now = |c: &BaselineColumn| match old(c).filter(|_| waiting(c)) {
        Some(f) if kind == ConnectionKind::MySqlWire => def(f),
        Some(f) => {
            // The new default need not suit another type.
            let default_of = if base(&f.data_type) == base(&c.data_type) {
                c
            } else {
                f
            };
            ColumnDef {
                data_type: f.data_type.clone(),
                ..def(&BaselineColumn {
                    nullable: if loses_more(c) {
                        f.nullable
                    } else {
                        c.nullable
                    },
                    ..default_of.clone()
                })
            }
        }
        None => def(c),
    };
    let mut columns: Vec<DraftColumn> = to
        .columns
        .iter()
        .map(|c| DraftColumn {
            origin: by_name(from, &c.name).then(|| c.name.clone()),
            def: now(c),
        })
        .collect();
    let dropped: Vec<&BaselineColumn> = from
        .columns
        .iter()
        .filter(|c| !by_name(to, &c.name))
        .collect();
    if !include_drops {
        columns.extend(dropped.iter().map(|c| DraftColumn {
            origin: Some(c.name.clone()),
            def: def(c),
        }));
    }
    let draft = TableDraft {
        schema: snapshot.schema.clone(),
        table: snapshot.table.clone(),
        columns,
        primary_key: Vec::new(),
        pk_constraint_name: None,
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        table_comment: None,
        column_comments: Default::default(),
        source_ddl: None,
    };
    let set = diff(&snapshot, &draft);
    // With a bare column PostgreSQL refuses a text that is too long; the
    // cast `render` writes by itself would cut it.
    let options = RenderOptions {
        pg_using: to
            .columns
            .iter()
            .filter(|c| {
                narrows(c)
                    && is_text(family, &c.data_type)
                    && old(c).is_some_and(|f| is_text(family, &f.data_type))
            })
            .map(|c| (c.name.clone(), quote_identifier(db, &c.name)))
            .collect(),
        ..RenderOptions::default()
    };
    let mut waits: Vec<String> = Vec::new();
    let added: Vec<&BaselineColumn> = to
        .columns
        .iter()
        .filter(|c| !by_name(from, &c.name))
        .collect();
    let mut out = sequences(db, to, &added);
    if !include_drops && !dropped.is_empty() {
        let table = qualified_identifier(db, Some(&from.schema), &from.name);
        let drops: Vec<String> = dropped
            .iter()
            .map(|c| {
                format!(
                    "ALTER TABLE {table} DROP COLUMN {}",
                    quote_identifier(db, &c.name)
                )
            })
            .collect();
        waits.push(drops.join("\n"));
    }
    if kind == ConnectionKind::MySqlWire {
        let columns: Vec<String> = to
            .columns
            .iter()
            .filter(|c| waiting(c))
            .map(|c| format!("{} {}", c.name, describe_column(c)))
            .collect();
        if !columns.is_empty() {
            waits.push(format!(
                "A change of type, NULL or default replaces the whole definition of a column, and a baseline does not hold all of it. Write it by hand. It should be:\n{}",
                columns.join("\n")
            ));
        }
    } else if to.columns.iter().any(waiting) {
        let before = TableSnapshot {
            columns: draft.columns.iter().map(|c| c.def.clone()).collect(),
            ..snapshot.clone()
        };
        let mut after = draft.clone();
        for column in &mut after.columns {
            column.origin = Some(column.def.name.clone());
            if let Some(wanted) = to.columns.iter().find(|c| c.name == column.def.name) {
                column.def = def(wanted);
            }
        }
        let text = render(db, &before, &after, &diff(&before, &after), &options).map_or_else(
            |_| wanted(),
            |narrowed| without_header(&narrowed.sql, false),
        );
        let mut why = Vec::new();
        if to.columns.iter().any(loses_more) {
            why.push("SQL Server can take a mask, SPARSE or an XML schema collection off a column whose type or NULL changes, and SQLly does not read them. Look at the column first.");
        }
        if to.columns.iter().any(narrows) {
            why.push("Not every value may fit the new type. Look at the rows first.");
        }
        waits.push(format!("{}\n{}", why.join("\n"), text.trim_end()));
    }
    if !waits.is_empty() {
        let waits = waits.join("\n");
        if set.changes.is_empty() {
            return Err(waits);
        }
        out.push_str(&comment_block(&waits));
        out.push('\n');
    }
    let rendered = render(db, &snapshot, &draft, &set, &options)
        .map_err(|e| format!("{}\n{}", e.message(), wanted()))?;
    for warning in &rendered.warnings {
        out.push_str(&comment_block(warning));
        out.push('\n');
    }
    out.push_str(without_header(&rendered.sql, true).trim_end());
    Ok(out)
}

/// `sql` without the line that names the structure editor, and without the
/// warnings below it when the script `says` them already.
fn without_header(sql: &str, says: bool) -> String {
    let rest = match sql.split_once('\n') {
        Some((first, rest)) if first.starts_with("-- Generated by SQLLY structure editor") => rest,
        _ => return sql.to_string(),
    };
    rest.split_inclusive('\n')
        .skip_while(|line| says && line.starts_with("-- WARNING: "))
        .collect()
}

/// The statement with what ends it in a script of this engine.
fn terminated(db: DatabaseType, sql: &str) -> String {
    let sql = sql.trim_end();
    let creates = sql.to_ascii_uppercase().starts_with("CREATE");
    // A `;` before the last character means statements inside.
    let has_body = creates && sql.trim_end_matches(';').contains(';');
    // A `;` behind a `--` comment would be a part of the comment.
    let tokens = StrictLexer::tokenize(sql, db.family());
    let in_comment = tokens
        .last()
        .is_some_and(|t| t.kind == TokenKind::Comment(CommentShape::Line));
    let ended = tokens
        .iter()
        .rev()
        .find(|t| !t.is_trivia())
        .is_some_and(|t| t.kind == TokenKind::Semicolon);
    let sql = if in_comment && !ended {
        format!("{sql}\n")
    } else {
        sql.to_string()
    };
    match db.family() {
        Dialect::SqlServer => format!("{sql}\nGO"),
        Dialect::Oracle if has_body || creates && sql.ends_with(';') => format!("{sql}\n/"),
        Dialect::MySql if has_body && db.connection_kind() == ConnectionKind::MySqlWire => {
            let mark = ["$$", "//", "$sqlly$"]
                .into_iter()
                .find(|mark| !sql.contains(mark))
                .unwrap_or("$sqlly-end$");
            format!("DELIMITER {mark}\n{sql}{mark}\nDELIMITER ;")
        }
        _ if ended => sql,
        _ => format!("{sql};"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::baseline::Baseline;
    use super::super::compare::compare;
    use super::*;

    fn column(name: &str, data_type: &str) -> BaselineColumn {
        BaselineColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
            ..BaselineColumn::default()
        }
    }

    fn object(kind: &str, name: &str, text: &str) -> BaselineObject {
        BaselineObject {
            kind: kind.into(),
            schema: "public".into(),
            table: if kind == "INDEX" {
                "t".into()
            } else {
                String::new()
            },
            name: name.into(),
            definition: text.lines().map(str::to_string).collect(),
            ..BaselineObject::default()
        }
    }

    fn table(columns: Vec<BaselineColumn>) -> BaselineObject {
        BaselineObject {
            columns,
            ..object("TABLE", "t", "")
        }
    }

    fn basis() -> Basis {
        Basis {
            read_at: "2026-12-31 10:00:00 +01:00".into(),
            baseline: "shop.json".into(),
            connection: "Shop\nDROP TABLE t".into(),
            database: "shop".into(),
        }
    }

    fn run(
        db: DatabaseType,
        baseline: Vec<BaselineObject>,
        live: Vec<BaselineObject>,
        drops: bool,
    ) -> Script {
        let schema = |objects| Baseline {
            kinds: ["TABLE", "VIEW", "INDEX", "PROCEDURE", "TRIGGER"]
                .map(String::from)
                .to_vec(),
            objects,
            ..Baseline::empty(db)
        };
        let found = compare(&schema(baseline), &schema(live)).unwrap();
        script(&found, Direction::Restore, drops, &basis())
    }

    const PG: DatabaseType = DatabaseType::Postgres;

    /// The lines that would run.
    fn active(script: &Script) -> String {
        script
            .sql
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn nothing_is_dropped_unless_asked() {
        let extra = || {
            vec![
                table(vec![column("a", "integer"), column("b", "text")]),
                object("VIEW", "v", "CREATE VIEW v AS SELECT 1"),
            ]
        };
        let wanted = || vec![table(vec![column("a", "integer")])];
        let careful = run(PG, wanted(), extra(), false);
        assert!(
            !active(&careful).to_uppercase().contains("DROP"),
            "{}",
            careful.sql
        );
        assert!(careful.sql.contains("DROP VIEW"));
        assert!(careful.sql.contains("DROP COLUMN"));
        assert_eq!(careful.settled, 0);

        let full = active(&run(PG, wanted(), extra(), true));
        assert!(full.contains("DROP VIEW") && full.contains("DROP COLUMN"));
        assert!(full.find("DROP VIEW") < full.find("DROP COLUMN"));
    }

    #[test]
    fn a_narrower_type_waits_until_drops_are_allowed() {
        let text = |t: &str, nullable| {
            vec![table(vec![BaselineColumn {
                nullable,
                ..column("a", t)
            }])]
        };
        let only = run(
            PG,
            text("varchar(10)", true),
            text("varchar(50)", true),
            false,
        );
        assert_eq!(active(&only).trim(), "", "{}", only.sql);
        assert!(only.sql.contains("varchar(10)"), "{}", only.sql);
        assert_eq!((only.settled, only.manual), (0, 1));

        // The other changes of the table still come out.
        let mut wanted = text("varchar(10)", false);
        wanted[0].columns.push(column("b", "integer"));
        let some = run(PG, wanted.clone(), text("varchar(50)", true), false);
        let runs = active(&some);
        assert!(
            runs.contains("SET NOT NULL") && runs.contains("ADD COLUMN"),
            "{}",
            some.sql
        );
        assert!(!runs.contains("varchar(10)"), "{}", some.sql);
        assert!(some.sql.contains("varchar(10)"), "{}", some.sql);

        // An explicit cast would cut the text without a word.
        let full = active(&run(PG, wanted, text("varchar(50)", true), true));
        assert!(
            full.contains("TYPE varchar(10) USING \"a\"") && !full.contains("::varchar"),
            "{full}"
        );
        let wider = run(
            PG,
            text("varchar(90)", true),
            text("varchar(50)", true),
            false,
        );
        assert!(active(&wider).contains("varchar(90)"), "{}", wider.sql);
    }

    #[test]
    fn a_mysql_routine_body_never_runs() {
        let body = |sql: &str| vec![object("PROCEDURE", "p", sql)];
        let wanted = || body("CREATE TEMPORARY TABLE x (a int)");
        for live in [Vec::new(), body("SELECT 1")] {
            let made = run(DatabaseType::MySql, wanted(), live, true);
            assert_eq!(active(&made).trim(), "", "{}", made.sql);
            assert!(made.sql.contains("CREATE TEMPORARY TABLE x"));
        }
    }

    #[test]
    fn a_renamed_sql_server_module_is_left_to_a_person() {
        let view = |sql: &str| vec![object("VIEW", "v", sql)];
        for sql in [
            "CREATE VIEW public.old_v AS SELECT 1 a",
            "CREATE VIEW [sales].[v] AS SELECT 1 a",
            "CREATE VIEW v AS SELECT 1 a",
        ] {
            let live = view("CREATE VIEW public.v AS SELECT 2 a");
            for live in [Vec::new(), live] {
                let made = run(DatabaseType::SqlServer, view(sql), live, true);
                assert_eq!(active(&made).trim(), "", "{}", made.sql);
                assert!(made.sql.contains("renamed or moved"), "{}", made.sql);
            }
        }
    }

    #[test]
    fn a_replaced_mysql_view_says_who_its_definer_is() {
        let view = |sql: &str| vec![object("VIEW", "v", sql)];
        let made = run(
            DatabaseType::MySql,
            view("CREATE OR REPLACE SQL SECURITY INVOKER VIEW `v` AS select 1"),
            view("CREATE OR REPLACE VIEW `v` AS select 1"),
            false,
        );
        assert!(active(&made).contains("SQL SECURITY INVOKER VIEW"));
        assert!(made.sql.contains("DEFINER"), "{}", made.sql);
    }

    #[test]
    fn the_header_says_what_the_script_was_made_from() {
        let wanted = vec![table(vec![column("a", "integer")])];
        let made = run(PG, wanted, Vec::new(), false);
        for part in [
            "-- Schema read: 2026-12-31 10:00:00 +01:00\n",
            "-- Baseline: shop.json\n",
            "-- Connection: Shop\n-- DROP TABLE t\n",
            "-- Database: shop\n",
        ] {
            assert!(made.sql.contains(part), "{part}\n{}", made.sql);
        }
        let mut profile = crate::tool_read::test_support::postgres();
        profile.database = Some("/home/ann/shop.db?key=hunter2".into());
        let basis = Basis::now(Path::new("/home/ann/base.json"), &profile);
        assert_eq!(
            (basis.baseline.as_str(), basis.database.as_str()),
            ("base.json", "shop.db")
        );
    }

    #[test]
    fn a_missing_table_comes_before_its_index() {
        let wanted = vec![
            object("INDEX", "i", "CREATE INDEX i ON public.t (a)"),
            table(vec![BaselineColumn {
                nullable: false,
                default: Some("0".into()),
                ..column("we\"ird", "integer")
            }]),
        ];
        let made = active(&run(PG, wanted, Vec::new(), false));
        assert!(
            made.contains("\"we\"\"ird\" integer DEFAULT 0 NOT NULL"),
            "{made}"
        );
        assert!(made.find("CREATE TABLE") < made.find("CREATE INDEX"));
    }

    #[test]
    fn a_changed_index_is_made_anew_only_with_drops() {
        let index = |columns: &str| {
            vec![object(
                "INDEX",
                "i",
                &format!("CREATE INDEX i ON public.t ({columns})"),
            )]
        };
        let careful = run(PG, index("a"), index("b"), false);
        assert_eq!(active(&careful).trim(), "");
        assert_eq!((careful.settled, careful.manual), (0, 2));
        let full = active(&run(PG, index("a"), index("b"), true));
        assert!(full.find("DROP INDEX") < full.find("CREATE INDEX"));
    }

    #[test]
    fn sql_server_modules_are_replaced_in_their_own_batch() {
        let procedure = |body: &str| {
            vec![object(
                "PROCEDURE",
                "p",
                &format!("-- what it does\nCREATE PROCEDURE [public].P AS {body}"),
            )]
        };
        let made = run(
            DatabaseType::SqlServer,
            procedure("SELECT 1"),
            procedure("SELECT 2"),
            false,
        );
        assert!(
            made.sql
                .contains("CREATE OR ALTER PROCEDURE [public].P AS SELECT 1\nGO")
        );
    }

    #[test]
    fn a_mysql_trigger_with_a_body_gets_a_delimiter() {
        let body =
            "CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW BEGIN SET @a = 1; SET @b = 2; END";
        let made = run(
            DatabaseType::MySql,
            vec![object("TRIGGER", "g", body)],
            Vec::new(),
            false,
        );
        assert!(made.sql.contains("DELIMITER $$\nCREATE TRIGGER"));
        assert!(made.sql.contains("END$$\nDELIMITER ;"));
    }

    #[test]
    fn a_new_mysql_table_has_its_key_from_the_start() {
        let key = BaselineObject {
            table: "t".into(),
            ..object(
                "PRIMARY KEY",
                "PRIMARY",
                "ALTER TABLE `t` ADD PRIMARY KEY (`id`)",
            )
        };
        let id = BaselineColumn {
            nullable: false,
            extra: "auto_increment".into(),
            ..column("id", "int")
        };
        let baseline = Baseline {
            kinds: vec!["TABLE".into(), "PRIMARY KEY".into()],
            objects: vec![table(vec![id]), key],
            ..Baseline::empty(DatabaseType::MySql)
        };
        let live = Baseline {
            objects: Vec::new(),
            ..baseline.clone()
        };
        let found = compare(&baseline, &live).unwrap();
        let made = script(&found, Direction::Restore, false, &basis()).sql;
        assert!(
            made.contains("auto_increment,\n    PRIMARY KEY (`id`)\n)"),
            "{made}"
        );
        assert!(!made.contains("ADD PRIMARY KEY"));
    }

    #[test]
    fn auto_increment_is_not_lost_with_a_change_of_type() {
        let id = |t: &str| {
            vec![table(vec![BaselineColumn {
                nullable: false,
                extra: "auto_increment".into(),
                ..column("id", t)
            }])]
        };
        let made = run(DatabaseType::MySql, id("bigint"), id("int"), true);
        assert_eq!(active(&made).trim(), "", "{}", made.sql);
        assert_eq!(made.manual, 1);
    }

    #[test]
    fn a_name_that_differs_by_case_is_never_dropped() {
        let db = DatabaseType::SqlServer;
        let named = |name: &str| {
            vec![BaselineObject {
                name: name.into(),
                ..table(vec![column("a", "int")])
            }]
        };
        let made = run(db, named("Orders"), named("orders"), true);
        assert_eq!(active(&made).trim(), "", "{}", made.sql);
        assert_eq!((made.settled, made.manual), (0, 1));
        let columns = |name: &str| vec![table(vec![column(name, "int")])];
        let made = run(db, columns("Total"), columns("total"), true);
        assert_eq!(active(&made).trim(), "", "{}", made.sql);
        // PostgreSQL has two tables then.
        assert!(active(&run(PG, named("Orders"), named("orders"), true)).contains("DROP TABLE"));
    }

    #[test]
    fn a_serial_column_brings_its_sequence() {
        let wanted = vec![table(vec![BaselineColumn {
            default: Some("nextval('t_id_seq'::regclass)".into()),
            ..column("id", "integer")
        }])];
        let made = active(&run(PG, wanted.clone(), Vec::new(), false));
        let sequence = made
            .find("CREATE SEQUENCE IF NOT EXISTS t_id_seq;")
            .unwrap();
        assert!(sequence < made.find("CREATE TABLE").unwrap(), "{made}");
        let made = active(&run(PG, wanted, vec![table(Vec::new())], false));
        assert!(made.contains("CREATE SEQUENCE"), "{made}");
    }

    #[test]
    fn a_dropped_table_takes_its_index_along() {
        let gone = vec![
            table(vec![column("a", "int")]),
            object("INDEX", "i", "CREATE INDEX i ON public.t (a)"),
        ];
        let made = active(&run(PG, Vec::new(), gone, true));
        assert!(made.contains("DROP TABLE") && !made.contains("DROP INDEX"));
    }

    #[test]
    fn what_is_only_switched_off_is_not_made_anew() {
        let index = |state: &str| {
            let text = format!("CREATE INDEX i ON public.t (a){state}");
            vec![object("INDEX", "i", &text)]
        };
        for mark in [NOT_IN_EFFECT, NOT_TRUSTED] {
            let made = run(PG, index(""), index(&format!(" {mark}")), true);
            assert_eq!(active(&made).trim(), "", "{}", made.sql);
            assert_eq!(made.manual, 1);
        }
    }

    #[test]
    fn a_view_comes_behind_the_view_it_reads() {
        let views = || {
            vec![
                object("VIEW", "a", "CREATE VIEW a AS SELECT * FROM public.z"),
                object("VIEW", "z", "CREATE VIEW z AS SELECT 1"),
            ]
        };
        let made = run(PG, views(), Vec::new(), false);
        let text = active(&made);
        assert!(text.find("VIEW z") < text.find("VIEW a"), "{text}");
        assert!(made.sql.contains("These have to be there: public"));
        let gone = active(&run(PG, Vec::new(), views(), true));
        let order: Vec<char> = gone
            .lines()
            .filter(|l| l.contains("DROP VIEW"))
            .filter_map(|l| l.trim_end_matches([';', '"']).chars().last())
            .collect();
        assert_eq!(order, ['a', 'z'], "{gone}");
    }

    #[test]
    fn views_that_name_each_other_are_all_kept() {
        let views = vec![
            object("VIEW", "a", "CREATE VIEW a AS SELECT * FROM b"),
            object("VIEW", "b", "CREATE VIEW b AS SELECT * FROM a"),
        ];
        assert_eq!(run(PG, views, Vec::new(), false).settled, 2);
    }

    #[test]
    fn a_comment_at_the_end_does_not_take_the_terminator() {
        assert_eq!(
            terminated(PG, "CREATE VIEW v AS SELECT 1 -- one;"),
            "CREATE VIEW v AS SELECT 1 -- one;\n;"
        );
        assert_eq!(terminated(PG, "DROP VIEW v;"), "DROP VIEW v;");
        let body = "CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW BEGIN SET @a = '$$'; END";
        assert!(terminated(DatabaseType::MySql, body).starts_with("DELIMITER //\n"));
    }

    #[test]
    fn clickhouse_views_and_dictionaries_are_only_described() {
        let schema = |objects| Baseline {
            kinds: ["VIEW", "MATERIALIZED VIEW", "DICTIONARY"]
                .map(String::from)
                .to_vec(),
            objects,
            ..Baseline::empty(DatabaseType::ClickHouse)
        };
        for kind in ["VIEW", "MATERIALIZED VIEW", "DICTIONARY"] {
            let one = |body: &str| {
                let text = format!("CREATE {kind} shop.v AS SELECT {body}");
                vec![object(kind, "v", &text)]
            };
            for (baseline, live) in [
                (one("1"), Vec::new()),
                (Vec::new(), one("1")),
                (one("1"), one("2")),
            ] {
                let found = compare(&schema(baseline), &schema(live)).unwrap();
                let made = script(&found, Direction::Restore, true, &basis());
                assert_eq!(active(&made).trim(), "", "{}", made.sql);
                assert_eq!((made.settled, made.manual), (0, 1), "{}", made.sql);
            }
        }
    }

    #[test]
    fn text_that_can_name_another_place_is_only_described() {
        let cockroach = object("INDEX", "i", "CREATE INDEX i ON shop.public.t (a)");
        let made = run(DatabaseType::CockroachDb, vec![cockroach], Vec::new(), true);
        assert_eq!(active(&made).trim(), "", "{}", made.sql);

        let oracle = |kind: &str, text: &str| {
            let made = run(
                DatabaseType::Oracle,
                vec![object(kind, "P", text)],
                Vec::new(),
                true,
            );
            active(&made).trim().is_empty()
        };
        let body = "AS BEGIN NULL; END;";
        assert!(oracle(
            "PROCEDURE",
            &format!("CREATE OR REPLACE PROCEDURE hr.p {body}")
        ));
        assert!(!oracle(
            "PROCEDURE",
            &format!("CREATE OR REPLACE PROCEDURE p {body}")
        ));
        let trigger = |table: &str| {
            format!("CREATE OR REPLACE TRIGGER p BEFORE INSERT ON {table} BEGIN NULL; END;")
        };
        assert!(oracle("TRIGGER", &trigger("hr.t")));
        assert!(!oracle("TRIGGER", &trigger("t")));
    }

    #[test]
    fn an_oracle_view_is_only_described() {
        let view = |sql: &str| {
            let text = format!("CREATE OR REPLACE VIEW \"V\" AS {sql}");
            vec![object("VIEW", "V", &text)]
        };
        for live in [Vec::new(), view("SELECT 2 FROM dual")] {
            let made = run(DatabaseType::Oracle, view("SELECT 1 FROM dual"), live, true);
            assert_eq!(active(&made).trim(), "", "{}", made.sql);
            assert!(made.sql.contains("column names"), "{}", made.sql);
        }
    }

    #[test]
    fn a_sql_server_type_or_null_change_is_a_comment_and_the_rest_comes_out() {
        let db = DatabaseType::SqlServer;
        let wanted = |t: &str, nullable| {
            vec![table(vec![
                BaselineColumn {
                    nullable,
                    ..column("a", t)
                },
                column("b", "int"),
            ])]
        };
        let live = || vec![table(vec![column("a", "nvarchar(50)")])];
        for (t, nullable) in [("nvarchar(90)", true), ("nvarchar(50)", false)] {
            let made = run(db, wanted(t, nullable), live(), true);
            let runs = active(&made);
            assert!(!runs.contains("ALTER COLUMN"), "{}", made.sql);
            assert!(runs.contains("[b]"), "{}", made.sql);
            assert!(made.sql.contains("ALTER COLUMN"), "{}", made.sql);
            assert!(made.sql.contains("mask"), "{}", made.sql);
        }
    }

    #[test]
    fn a_mysql_column_change_is_a_comment_and_the_rest_comes_out() {
        let wanted = vec![table(vec![column("a", "bigint"), column("b", "int")])];
        let live = vec![table(vec![column("a", "int")])];
        let made = run(DatabaseType::MySql, wanted, live, true);
        let runs = active(&made);
        assert!(runs.contains("`b`") && !runs.contains("bigint"), "{runs}");
        assert!(made.sql.contains("a bigint"), "{}", made.sql);
        assert!(!made.sql.contains("editor"), "{}", made.sql);
    }

    #[test]
    fn a_schema_bound_view_is_not_replaced() {
        let view = |options: &str, body: &str| {
            let text = format!("CREATE VIEW public.v {options} AS SELECT {body} a");
            vec![object("VIEW", "v", &text)]
        };
        let db = DatabaseType::SqlServer;
        let bound = view("with schemabinding", "2");
        let made = run(db, view("", "1"), bound, true);
        assert_eq!(active(&made).trim(), "", "{}", made.sql);
        assert!(made.sql.contains("indexes"), "{}", made.sql);
        let made = run(db, view("", "1"), view("", "2"), false);
        assert!(active(&made).contains("OR ALTER VIEW"), "{}", made.sql);
    }

    #[test]
    fn what_should_be_switched_off_is_not_made_switched_on() {
        let trigger = |body: &str, mark: &str| {
            let text =
                format!("CREATE TRIGGER public.g ON public.t AFTER INSERT AS {body}\n{mark}");
            vec![object("TRIGGER", "g", &text)]
        };
        let wanted = || trigger("SELECT 1", NOT_IN_EFFECT);
        for live in [Vec::new(), trigger("SELECT 2", "")] {
            let made = run(DatabaseType::SqlServer, wanted(), live, true);
            assert_eq!(active(&made).trim(), "", "{}", made.sql);
            assert!(made.sql.contains("by hand"), "{}", made.sql);
        }
    }

    #[test]
    fn a_table_known_only_by_its_statement_is_left_to_a_person() {
        let sqlite = |sql: &str, t: &str| {
            vec![BaselineObject {
                definition: vec![sql.into()],
                ..table(vec![column("a", t)])
            }]
        };
        let made = run(
            DatabaseType::Sqlite,
            sqlite("CREATE TABLE t (a int)", "int"),
            sqlite("CREATE TABLE t (a text)", "text"),
            true,
        );
        assert_eq!(active(&made).trim(), "");
        assert_eq!(made.manual, 1);
    }

    #[test]
    fn the_script_is_checked_too() {
        let made = run(
            PG,
            vec![table(vec![column("a", "integer")])],
            vec![table(vec![column("a", "integer"), column("b", "text")])],
            true,
        );
        assert!(made.preflight.open().any(|f| f.rule == "drop-column"));
    }
}
