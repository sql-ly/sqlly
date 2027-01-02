//! What breaks when a table or column changes.
//!
//! Every dependent says how it was found: the server recorded it, SQL that
//! was read uses it, or only the name matches. What was not searched is part
//! of the answer.

use std::collections::BTreeMap;

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use tokio_util::sync::CancellationToken;

use super::DictionaryError;
use super::catalog::{Catalog, Names, ObjectId, same, split_name};
use super::references::{self, References, Shape, Via, mentions};
use super::sources::{self, Source, SourceKind};
use crate::Services;
use crate::metadata::dependencies::dependencies_sql;
use crate::tool_read::{ReadError, ToolTable, read_table};

/// Rows one dependency or definition read keeps.
const ROWS: usize = 50_000;

/// How sure a result is, surest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Evidence {
    /// The server records the dependency.
    Server,
    /// Found by reading the SQL.
    Parsed,
    /// Only the name matches.
    Name,
}

impl Evidence {
    pub const ALL: [Self; 3] = [Self::Server, Self::Parsed, Self::Name];

    pub fn id(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Parsed => "parsed",
            Self::Name => "name",
        }
    }

    pub fn english(self) -> &'static str {
        match self {
            Self::Server => "Confirmed by the server",
            Self::Parsed => "Found by reading the SQL",
            Self::Name => "Only the name matches",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    ForeignKey,
    PrimaryKey,
    View,
    Routine,
    Trigger,
    Index,
    /// A constraint, policy, sequence or other object the server names.
    Other,
    SavedQuery,
    Notebook,
    Script,
    History,
}

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Self::ForeignKey => "foreign_key",
            Self::PrimaryKey => "primary_key",
            Self::View => "view",
            Self::Routine => "routine",
            Self::Trigger => "trigger",
            Self::Index => "index",
            Self::Other => "other",
            Self::SavedQuery => "saved_query",
            Self::Notebook => "notebook",
            Self::Script => "script",
            Self::History => "history",
        }
    }

    pub fn english(self) -> &'static str {
        match self {
            Self::ForeignKey => "Foreign key",
            Self::PrimaryKey => "Primary key",
            Self::View => "View",
            Self::Routine => "Procedure or function",
            Self::Trigger => "Trigger",
            Self::Index => "Index",
            Self::Other => "Other object",
            Self::SavedQuery => "Saved query",
            Self::Notebook => "Notebook",
            Self::Script => "SQL file",
            Self::History => "Past query",
        }
    }

    /// From an engine's own type name.
    fn of(type_name: &str) -> Self {
        let upper = type_name.to_uppercase();
        let has = |word: &str| upper.contains(word);
        if has("TRIGGER") {
            Self::Trigger
        } else if has("INDEX") {
            Self::Index
        } else if has("VIEW") {
            Self::View
        } else if has("PROCEDURE")
            || has("FUNCTION")
            || has("PACKAGE")
            || has("ROUTINE")
            || has("MACRO")
        {
            Self::Routine
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Detail {
    None,
    /// The columns a key joins.
    Columns {
        from: String,
        to: String,
    },
    /// `SELECT *`, or an `INSERT` without a column list.
    EveryColumn,
    /// It uses the table; whether it uses the column could not be read.
    TableOnly,
    /// A past query without its values, how often it ran and when last.
    Ran {
        statement: String,
        runs: u64,
        last: Option<String>,
    },
}

impl Detail {
    pub fn english(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Columns { from, to } => format!("{from} refers to {to}"),
            Self::EveryColumn => "takes every column".to_string(),
            Self::TableOnly => "uses the table; the column could not be checked".to_string(),
            Self::Ran {
                statement,
                runs,
                last,
            } => match last {
                Some(last) => format!("{statement} ({runs} runs, last {last})"),
                None => format!("{statement} ({runs} runs)"),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dependent {
    pub evidence: Evidence,
    pub kind: Kind,
    /// Object, query or file. Empty for a past query, which has no name.
    pub name: String,
    pub detail: Detail,
}

/// Something the answer does not cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gap {
    /// SQL put together while it runs.
    DynamicSql,
    ApplicationCode,
    /// Other databases, other people's queries, and what the server hides.
    Elsewhere,
    /// The engine records no dependencies SQLly can read.
    NoServerRecords,
    ServerRecordsFailed(String),
    /// Stored definitions are not read on this engine.
    NoDefinitions,
    DefinitionsFailed(String),
    /// Definitions the server did not show: encrypted, or not allowed.
    Unreadable(usize),
    /// More came back than one read keeps.
    Truncated,
    HistoryFailed(String),
    HistoryTruncated,
    SavedTruncated,
    /// Library files, folders or the pinned queries that could not be read.
    SavedSkipped(usize),
    /// No folder was given, so no notebook or SQL file was searched.
    NoFolder,
    FolderFailed(String),
    FolderTruncated,
    FilesSkipped(usize),
}

impl Gap {
    pub fn english(&self) -> String {
        match self {
            Self::DynamicSql => "SQL that is put together while it runs".to_string(),
            Self::ApplicationCode => "Application code, reports and other tools".to_string(),
            Self::Elsewhere => {
                "Other databases, objects this login may not see, and queries run on other computers"
                    .to_string()
            },
            Self::NoServerRecords => {
                "The server's own dependency records: SQLly cannot read them on this engine"
                    .to_string()
            }
            Self::ServerRecordsFailed(why) => {
                format!("The server's own dependency records could not be read: {why}")
            }
            Self::NoDefinitions => {
                "Views and procedures: SQLly does not read their SQL on this engine".to_string()
            }
            Self::DefinitionsFailed(why) => {
                format!("The SQL of views and procedures could not be read: {why}")
            }
            Self::Unreadable(count) => {
                format!("Views and procedures whose SQL the server did not show: {count}")
            }
            Self::Truncated => "Part of the database's objects: there were too many".to_string(),
            Self::HistoryFailed(why) => format!("Past queries: {why}"),
            Self::HistoryTruncated => "Older past queries: only the newest were read".to_string(),
            Self::SavedTruncated => {
                "Part of the SQL library: only the first files were read".to_string()
            }
            Self::SavedSkipped(count) => {
                format!("Saved queries, files or folders of the SQL library that could not be read: {count}")
            }
            Self::NoFolder => "Notebooks and SQL files: no folder was chosen".to_string(),
            Self::FolderFailed(why) => format!("Notebooks and SQL files: {why}"),
            Self::FolderTruncated => {
                "Part of the folder: only the first files were read".to_string()
            }
            Self::FilesSkipped(count) => {
                format!("Notebooks and SQL files that could not be read: {count}")
            }
        }
    }
}

/// How much was looked at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Searched {
    pub definitions: usize,
    pub saved: usize,
    pub files: usize,
    pub history: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Impact {
    pub target: ObjectId,
    pub column: Option<String>,
    /// Surest first.
    pub dependents: Vec<Dependent>,
    pub searched: Searched,
    pub gaps: Vec<Gap>,
}

impl Impact {
    pub fn count(&self, evidence: Evidence) -> usize {
        self.dependents
            .iter()
            .filter(|d| d.evidence == evidence)
            .count()
    }

    pub fn target_label(&self) -> String {
        match &self.column {
            Some(column) => format!("{}.{column}", self.target.label()),
            None => self.target.label(),
        }
    }
}

/// Where to look outside the database.
#[derive(Clone, Debug, Default)]
pub struct Outside {
    /// The app's data folder, for history and saved queries.
    pub data_dir: Option<std::path::PathBuf>,
    /// A folder with notebooks and `.sql` files.
    pub folder: Option<std::path::PathBuf>,
}

/// The target as positions in the catalog.
struct Target<'a> {
    id: &'a ObjectId,
    column: Option<&'a str>,
    table_at: usize,
    column_at: Option<usize>,
}

impl Target<'_> {
    fn named_in(&self, text: &str) -> bool {
        mentions(text, &self.id.name) && self.column.is_none_or(|c| mentions(text, c))
    }

    /// The strongest thing the parsed SQL says about the target.
    fn verdict(&self, found: &References) -> Verdict {
        let uses = |set: &std::collections::BTreeSet<references::Use>, via: Option<Via>| {
            set.iter().any(|u| {
                u.table == self.table_at
                    && u.column == self.column_at
                    && via.is_none_or(|v| v == u.via)
            })
        };
        if uses(&found.certain, Some(Via::Name)) {
            Verdict::Uses
        } else if uses(&found.certain, None) {
            Verdict::TakesAll
        } else if uses(&found.possible, None) {
            Verdict::Perhaps
        } else {
            let table = found
                .certain
                .iter()
                .any(|u| u.table == self.table_at && u.column.is_none());
            Verdict::Not {
                table,
                whole: found.whole,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Uses,
    TakesAll,
    /// Fits the target and another table.
    Perhaps,
    Not {
        /// The table itself is used.
        table: bool,
        /// All of the SQL was understood.
        whole: bool,
    },
}

/// Find everything that uses `id`, or its `column`.
pub async fn find(
    services: &Services,
    profile: &ConnectionProfile,
    catalog: &Catalog,
    id: &ObjectId,
    column: Option<&str>,
    outside: &Outside,
    cancel: &CancellationToken,
) -> Result<Impact, DictionaryError> {
    let unknown = || DictionaryError::UnknownTarget(id.label());
    let table_at = catalog
        .tables
        .iter()
        .position(|t| t.id == *id)
        .ok_or_else(unknown)?;
    let column_at = match column {
        None => None,
        Some(name) => Some(
            catalog.tables[table_at]
                .columns
                .iter()
                .position(|c| c.name == name)
                .ok_or_else(unknown)?,
        ),
    };
    let target = Target {
        id,
        column,
        table_at,
        column_at,
    };
    let engine = catalog.engine;
    let database = profile.database.clone().unwrap_or_default();
    let names = Names {
        engine,
        database: database.clone(),
    };
    let shape = Shape::new(catalog, &database);
    let mut gaps = vec![Gap::DynamicSql, Gap::ApplicationCode, Gap::Elsewhere];
    let mut searched = Searched::default();
    let mut dependents = keys(catalog, &target);

    let read = |sql: String| {
        let queries = services.queries.clone();
        async move { read_table(queries, profile, &sql, ROWS, cancel).await }
    };

    let precise = precise_postgres(engine);
    let sql = if precise {
        Some(postgres_dependents_sql(id, column))
    } else {
        dependencies_sql(engine, &id.schema, &id.name, ROWS)
    };
    let mut recorded: Vec<Recorded> = Vec::new();
    match sql {
        None => gaps.push(Gap::NoServerRecords),
        Some(sql) => match read(sql).await {
            Ok(rows) => {
                recorded = recorded_rows(&rows, &names);
                if rows.truncated || rows.rows.len() >= ROWS {
                    gaps.push(Gap::Truncated);
                }
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
            Err(e) => gaps.push(Gap::ServerRecordsFailed(e.to_string())),
        },
    }
    let records_read = !gaps
        .iter()
        .any(|g| matches!(g, Gap::NoServerRecords | Gap::ServerRecordsFailed(_)));

    if column.is_some()
        && let Some(sql) = index_columns_sql(engine, &target)
    {
        match read(sql).await {
            Ok(rows) => {
                for row in 0..rows.rows.len() {
                    if let Some(name) = rows.text(row, &["index_name"]) {
                        recorded.push(Recorded {
                            kind: Kind::Index,
                            name,
                            proven: true,
                            column: true,
                        });
                    }
                }
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
            Err(e) => gaps.push(Gap::ServerRecordsFailed(e.to_string())),
        }
    }

    let mut definitions: Vec<Definition> = Vec::new();
    match definitions_sql(engine, id) {
        None => gaps.push(Gap::NoDefinitions),
        Some(sql) => match read(sql).await {
            Ok(rows) => {
                let (found, unreadable) = definition_rows(&rows, &names);
                definitions = found;
                if unreadable > 0 {
                    gaps.push(Gap::Unreadable(unreadable));
                }
                if rows.truncated && !gaps.contains(&Gap::Truncated) {
                    gaps.push(Gap::Truncated);
                }
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
            Err(e) => gaps.push(Gap::DefinitionsFailed(e.to_string())),
        },
    }
    searched.definitions = definitions.len();
    let texts: Vec<&str> = definitions.iter().map(|d| d.sql.as_str()).collect();
    let parsed = references::find(&shape, &texts);
    // PostgreSQL knows the columns of every view, so its word is final.
    let views_settled = precise && records_read;
    dependents.extend(stored(
        &target,
        &recorded,
        &definitions,
        &parsed,
        views_settled,
    ));

    if let Some(dir) = outside.data_dir.as_deref() {
        let saved = sources::saved(dir, profile);
        if saved.truncated {
            gaps.push(Gap::SavedTruncated);
        }
        if saved.skipped > 0 {
            gaps.push(Gap::SavedSkipped(saved.skipped));
        }
        searched.saved = saved.sources.len();
        dependents.extend(outside_uses(&target, &shape, &saved.sources));
        match sources::history(dir, profile) {
            Ok(history) => {
                if history.truncated {
                    gaps.push(Gap::HistoryTruncated);
                }
                searched.history = history.sources.len();
                dependents.extend(outside_uses(&target, &shape, &history.sources));
            }
            Err(why) => gaps.push(Gap::HistoryFailed(why)),
        }
    }
    match outside
        .folder
        .as_deref()
        .map(|dir| sources::folder(dir, profile))
    {
        None => gaps.push(Gap::NoFolder),
        Some(Err(why)) => gaps.push(Gap::FolderFailed(why)),
        Some(Ok(found)) => {
            if found.truncated {
                gaps.push(Gap::FolderTruncated);
            }
            if found.skipped > 0 {
                gaps.push(Gap::FilesSkipped(found.skipped));
            }
            searched.files = found.sources.len();
            dependents.extend(outside_uses(&target, &shape, &found.sources));
        }
    }
    if cancel.is_cancelled() {
        return Err(ReadError::Cancelled.into());
    }
    dependents.sort();
    dependents.dedup();
    Ok(Impact {
        target: id.clone(),
        column: column.map(str::to_string),
        dependents,
        searched,
        gaps,
    })
}

/// Keys that point at the target, and for a column also its own keys.
fn keys(catalog: &Catalog, target: &Target<'_>) -> Vec<Dependent> {
    let mut found = Vec::new();
    let has = |columns: &[String]| {
        target
            .column
            .is_none_or(|name| columns.iter().any(|c| same(c, name)))
    };
    for r in &catalog.relations {
        let points_here = r.to == *target.id && has(&r.to_columns);
        let own = target.column.is_some() && r.from == *target.id && has(&r.from_columns);
        if points_here || own {
            found.push(Dependent {
                evidence: Evidence::Server,
                kind: Kind::ForeignKey,
                name: r.from.label(),
                detail: Detail::Columns {
                    from: r.from_columns.join(", "),
                    to: format!("{} ({})", r.to.label(), r.to_columns.join(", ")),
                },
            });
        }
    }
    let table = &catalog.tables[target.table_at];
    if target
        .column_at
        .is_some_and(|at| table.columns[at].key.is_some())
    {
        found.push(Dependent {
            evidence: Evidence::Server,
            kind: Kind::PrimaryKey,
            name: table.id.label(),
            detail: Detail::None,
        });
    }
    if let Some(name) = target.column {
        for column in table.columns.iter().filter(|c| c.generated) {
            if column.name != name && column.default.as_ref().is_some_and(|d| mentions(d, name)) {
                found.push(Dependent {
                    evidence: Evidence::Name,
                    kind: Kind::Other,
                    name: format!("{}.{}", table.id.label(), column.name),
                    detail: Detail::None,
                });
            }
        }
    }
    found
}

/// One object the server's catalog names as a user of the target.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Recorded {
    kind: Kind,
    name: String,
    /// Recorded, rather than matched by text inside the catalog query.
    proven: bool,
    /// The record is about the column, not just the table.
    column: bool,
}

/// `Direction`, `Object`, `Type` rows, plus `Column` where the engine knows.
/// Foreign keys are left out: the catalog has them with their columns.
fn recorded_rows(rows: &ToolTable, names: &Names) -> Vec<Recorded> {
    let text_matched = |type_name: &str| {
        type_name.ends_with("DEFINITION MATCH")
            || (names.engine.connection_kind() == ConnectionKind::MySqlWire
                && !type_name.starts_with("FOREIGN KEY"))
    };
    (0..rows.rows.len())
        .filter(|row| rows.text(*row, &["Direction"]).as_deref() == Some("Used by"))
        .filter_map(|row| {
            let type_name = rows.text(row, &["Type"])?;
            if type_name.starts_with("FOREIGN KEY") {
                return None;
            }
            let object = rows.text(row, &["Object"])?;
            Some(Recorded {
                kind: Kind::of(&type_name),
                name: object_label(&object, names),
                proven: !text_matched(&type_name),
                column: rows.integer(row, &["ForColumn"]) == Some(1),
            })
        })
        .collect()
}

/// The label the dictionary uses, from a quoted name. Anything that is not
/// one or two name parts (`f(integer)`, `x on t`) stays as the server wrote it.
fn object_label(object: &str, names: &Names) -> String {
    if object.contains([' ', '(']) && !object.starts_with(['[', '`', '"']) {
        return object.to_string();
    }
    match split_name(object).as_slice() {
        [name] => ObjectId::new("", name.as_str()).label(),
        [schema, name] => names.id(schema, name).label(),
        _ => object.to_string(),
    }
}

/// The SQL of one stored object.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Definition {
    kind: Kind,
    name: String,
    sql: String,
    /// A trigger or index of the target, which can use its columns without
    /// naming it (`NEW.total`).
    on_table: bool,
}

/// Rows of one object follow each other; engines that store source by line
/// send one row per line. Also counts definitions the server hid.
fn definition_rows(rows: &ToolTable, names: &Names) -> (Vec<Definition>, usize) {
    let mut found: Vec<Definition> = Vec::new();
    let mut unreadable = 0;
    let raw = |row: usize| match rows.cell(row, &["definition"]) {
        Some(sqlly_core::CellValue::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    };
    for row in 0..rows.rows.len() {
        let Some(name) = rows.text(row, &["object_name"]) else {
            continue;
        };
        let schema = rows.text(row, &["schema_name"]).unwrap_or_default();
        let kind = Kind::of(&rows.text(row, &["object_type"]).unwrap_or_default());
        let name = names.id(&schema, &name).label();
        let next_line = rows.integer(row, &["line_no"]).is_some_and(|n| n > 1);
        match (raw(row), found.last_mut()) {
            (text, Some(last)) if next_line && last.kind == kind && last.name == name => {
                last.sql.push_str(&text.unwrap_or_default());
            }
            (Some(sql), _) => found.push(Definition {
                kind,
                name,
                sql,
                on_table: rows.integer(row, &["on_table"]) == Some(1),
            }),
            (None, _) if next_line => {}
            (None, _) => unreadable += 1,
        }
    }
    (found, unreadable)
}

/// Join what the server recorded with what the definitions say.
fn stored(
    target: &Target<'_>,
    recorded: &[Recorded],
    definitions: &[Definition],
    parsed: &[References],
    views_settled: bool,
) -> Vec<Dependent> {
    let own = target.id.label();
    let mut found: BTreeMap<(Kind, String), (Evidence, Detail)> = BTreeMap::new();
    let mut add = |kind: Kind, name: &str, evidence: Evidence, detail: Detail| {
        let entry = found
            .entry((kind, name.to_string()))
            .or_insert((evidence, detail.clone()));
        if evidence < entry.0 {
            *entry = (evidence, detail);
        }
    };
    let proven = |name: &str| recorded.iter().any(|r| r.proven && r.name == name);
    for (definition, found) in definitions.iter().zip(parsed) {
        // A view does not depend on itself; a trigger may share its name.
        if definition.name == own && definition.kind != Kind::Trigger {
            continue;
        }
        let (kind, name) = (definition.kind, definition.name.as_str());
        // A table's own indexes are parts of it.
        if kind == Kind::Index && definition.on_table && target.column.is_none() {
            continue;
        }
        if views_settled && kind == Kind::View {
            // The server expands `SELECT *`, so a star left in its text is a
            // whole row (`to_jsonb(o.*)`), which it records for the table only.
            if target.column.is_some() {
                match target.verdict(found) {
                    Verdict::TakesAll => {
                        add(kind, name, Evidence::Parsed, Detail::EveryColumn);
                    }
                    Verdict::Not { whole: false, .. }
                        if definition.sql.contains(".*")
                            && mentions(&definition.sql, &target.id.name) =>
                    {
                        add(kind, name, Evidence::Name, Detail::TableOnly);
                    }
                    _ => {}
                }
            }
            continue;
        }
        match target.verdict(found) {
            Verdict::Uses => add(kind, name, Evidence::Parsed, Detail::None),
            Verdict::TakesAll => add(kind, name, Evidence::Parsed, Detail::EveryColumn),
            Verdict::Perhaps => add(kind, name, Evidence::Name, Detail::None),
            Verdict::Not { .. }
                if definition.on_table
                    && target.column.is_none_or(|c| mentions(&definition.sql, c)) =>
            {
                add(kind, name, Evidence::Name, Detail::None);
            }
            // It uses the table and all of it was read: not this column.
            Verdict::Not {
                table: true,
                whole: true,
            } if target.column.is_some() => {}
            Verdict::Not { .. } if target.named_in(&definition.sql) => {
                add(kind, name, Evidence::Name, Detail::None);
            }
            Verdict::Not { whole: false, .. } if target.column.is_some() && proven(name) => {
                add(kind, name, Evidence::Name, Detail::TableOnly);
            }
            Verdict::Not { .. } => {}
        }
    }
    let read = |name: &str| definitions.iter().any(|d| d.name == name);
    for r in recorded {
        if r.name == own && r.kind != Kind::Trigger {
            continue;
        }
        let evidence = if r.proven {
            Evidence::Server
        } else {
            Evidence::Name
        };
        if target.column.is_none() || r.column {
            // A text match in the catalog query adds nothing to SQL that was
            // read and does not use the target.
            if r.proven || !read(&r.name) {
                add(r.kind, &r.name, evidence, Detail::None);
            }
        } else if !read(&r.name) && !matches!(r.kind, Kind::Index) {
            // Only the table is known, and there is no SQL to look into.
            add(r.kind, &r.name, Evidence::Name, Detail::TableOnly);
        }
    }
    found
        .into_iter()
        .map(|((kind, name), (evidence, detail))| Dependent {
            evidence,
            kind,
            name,
            detail,
        })
        .collect()
}

fn outside_uses(target: &Target<'_>, shape: &Shape, sources: &[Source]) -> Vec<Dependent> {
    // Reading is the slow part, and SQL without the name cannot use it.
    let sources: Vec<&Source> = sources
        .iter()
        .filter(|s| mentions(&s.sql, &target.id.name))
        .collect();
    let texts: Vec<&str> = sources.iter().map(|s| s.sql.as_str()).collect();
    let mut out = Vec::new();
    for (source, found) in sources.iter().zip(references::find(shape, &texts)) {
        let (evidence, every) = match target.verdict(&found) {
            Verdict::Uses => (Evidence::Parsed, false),
            Verdict::TakesAll => (Evidence::Parsed, true),
            Verdict::Perhaps => (Evidence::Name, false),
            Verdict::Not {
                table: true,
                whole: true,
            } => continue,
            Verdict::Not { .. } if target.named_in(&source.sql) => (Evidence::Name, false),
            Verdict::Not { .. } => continue,
        };
        let kind = match source.kind {
            SourceKind::SavedQuery => Kind::SavedQuery,
            SourceKind::Notebook => Kind::Notebook,
            SourceKind::Script => Kind::Script,
            SourceKind::History => Kind::History,
        };
        let detail = if kind == Kind::History {
            Detail::Ran {
                statement: source.shown(),
                runs: source.runs,
                last: source.last.clone(),
            }
        } else if every {
            Detail::EveryColumn
        } else {
            Detail::None
        };
        out.push(Dependent {
            evidence,
            kind,
            name: source.label.clone(),
            detail,
        });
    }
    out
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// For engines that also read a backslash as an escape.
fn literal_backslash(text: &str) -> String {
    literal(&text.replace('\\', "\\\\"))
}

/// Older PostgreSQL settings read a backslash as an escape; `E''` always does.
fn literal_postgres(text: &str) -> String {
    if text.contains('\\') {
        format!("E{}", literal_backslash(text))
    } else {
        literal(text)
    }
}

fn double_quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `pg_depend` with object names, which CockroachDB does not have.
fn precise_postgres(engine: DatabaseType) -> bool {
    engine.connection_kind() == ConnectionKind::PostgresWire && engine != DatabaseType::CockroachDb
}

/// The table as text `to_regclass` reads.
fn postgres_name(id: &ObjectId) -> String {
    literal_postgres(&if id.schema.is_empty() {
        double_quoted(&id.name)
    } else {
        format!("{}.{}", double_quoted(&id.schema), double_quoted(&id.name))
    })
}

/// Everything `pg_depend` records against the table, or against one column.
/// A view is recorded through its rule, so the rule's view is named. For a
/// table, its own indexes, defaults and constraints are parts, not users.
fn postgres_dependents_sql(id: &ObjectId, column: Option<&str>) -> String {
    let table = postgres_name(id);
    let (scope, for_column) = match column {
        None => ("d.deptype = 'n'".to_string(), 0),
        Some(column) => (
            format!(
                "d.deptype IN ('n', 'a') AND d.refobjsubid = (SELECT a.attnum FROM pg_catalog.pg_attribute a WHERE a.attrelid = d.refobjid AND a.attname = {} AND NOT a.attisdropped)",
                literal_postgres(column)
            ),
            1,
        ),
    };
    format!(
        "SELECT DISTINCT 'Used by' AS \"Direction\", i.identity AS \"Object\", i.type AS \"Type\", {for_column} AS \"ForColumn\" FROM pg_catalog.pg_depend d LEFT JOIN pg_catalog.pg_rewrite rw ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND rw.oid = d.objid LEFT JOIN pg_catalog.pg_constraint con ON d.classid = 'pg_catalog.pg_constraint'::regclass AND con.oid = d.objid CROSS JOIN LATERAL pg_catalog.pg_identify_object(CASE WHEN rw.oid IS NULL THEN d.classid ELSE 'pg_catalog.pg_class'::regclass::oid END, CASE WHEN rw.oid IS NULL THEN d.objid ELSE rw.ev_class END, CASE WHEN rw.oid IS NULL THEN d.objsubid ELSE 0 END) i WHERE d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = to_regclass({table}) AND {scope} AND d.classid <> 'pg_catalog.pg_attrdef'::regclass AND (con.oid IS NULL OR con.contype NOT IN ('f', 'p')) AND (rw.oid IS NULL OR rw.ev_class <> d.refobjid) AND i.identity IS NOT NULL ORDER BY 2, 3"
    )
}

/// Indexes on the target column, where the dependency read has none.
fn index_columns_sql(engine: DatabaseType, target: &Target<'_>) -> Option<String> {
    let column = target.column?;
    let (schema, table) = (&target.id.schema, &target.id.name);
    let sql = match engine.connection_kind() {
        ConnectionKind::Tds => format!(
            "SELECT DISTINCT i.name AS index_name FROM sys.indexes i JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id JOIN sys.objects o ON o.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE s.name = N{} AND o.name = N{} AND c.name = N{} AND i.is_primary_key = 0 AND i.name IS NOT NULL ORDER BY i.name",
            literal(schema),
            literal(table),
            literal(column)
        ),
        ConnectionKind::MySqlWire => format!(
            "SELECT DISTINCT s.index_name AS index_name FROM information_schema.statistics s WHERE s.table_schema = {} AND s.table_name = {} AND s.column_name = {} AND s.index_name <> 'PRIMARY' ORDER BY s.index_name",
            if schema.is_empty() {
                "DATABASE()".to_string()
            } else {
                literal_backslash(schema)
            },
            literal_backslash(table),
            literal_backslash(column)
        ),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => format!(
            "SELECT DISTINCT l.name AS index_name FROM pragma_index_list({}) l JOIN pragma_index_info(l.name) c WHERE l.origin <> 'pk' AND lower(c.name) = lower({}) ORDER BY l.name",
            literal(table),
            literal(column)
        ),
        ConnectionKind::OracleNet => format!(
            "SELECT DISTINCT ic.index_name AS index_name FROM all_ind_columns ic WHERE ic.table_owner = {} AND ic.table_name = {} AND ic.column_name = {} ORDER BY ic.index_name",
            literal(schema),
            literal(table),
            literal(column)
        ),
        _ => return None,
    };
    Some(sql)
}

/// The SQL of every view, routine and trigger that has the table's name in
/// it, and a NULL definition for each one the server will not show. A trigger
/// on the table is read whatever its text says, and marked `on_table`.
fn definitions_sql(engine: DatabaseType, id: &ObjectId) -> Option<String> {
    let table = id.name.as_str();
    let sql = match engine.connection_kind() {
        ConnectionKind::Tds => format!(
            "SELECT s.name AS schema_name, o.name AS object_name, o.type_desc AS object_type, m.definition AS definition, CASE WHEN o.parent_object_id = OBJECT_ID(N{}) THEN 1 ELSE 0 END AS on_table FROM sys.sql_modules m JOIN sys.objects o ON o.object_id = m.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0 AND (m.definition IS NULL OR CHARINDEX(LOWER(N{}), LOWER(m.definition)) > 0) ORDER BY s.name, o.name",
            literal(&format!(
                "[{}].[{}]",
                id.schema.replace(']', "]]"),
                table.replace(']', "]]")
            )),
            literal(table)
        ),
        // CASE keeps the definition call away from aggregates, which it
        // refuses with an error.
        ConnectionKind::PostgresWire => {
            let name = literal_postgres(table);
            let own = postgres_name(id);
            format!(
                "SELECT * FROM (SELECT n.nspname AS schema_name, p.proname AS object_name, 'FUNCTION' AS object_type, CASE WHEN g.aggfnoid IS NULL THEN pg_catalog.pg_get_functiondef(p.oid) ELSE '' END AS definition, CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgfoid = p.oid AND t.tgrelid = to_regclass({own})) THEN 1 ELSE 0 END AS on_table FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace JOIN pg_catalog.pg_language l ON l.oid = p.prolang LEFT JOIN pg_catalog.pg_aggregate g ON g.aggfnoid = p.oid WHERE n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' AND l.lanname NOT IN ('c', 'internal') UNION ALL SELECT n.nspname, c.relname, 'VIEW', 'CREATE VIEW x AS ' || pg_catalog.pg_get_viewdef(c.oid), 0 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('v', 'm') AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_') x WHERE strpos(lower(x.definition), lower({name})) > 0 OR x.on_table = 1 ORDER BY 1, 2, 3"
            )
        }
        ConnectionKind::MySqlWire => {
            let hit = |text: &str| {
                format!(
                    "({text} IS NULL OR {text} = '' OR LOCATE(LOWER({}), LOWER({text})) > 0)",
                    literal_backslash(table)
                )
            };
            format!(
                "SELECT schema_name, object_name, object_type, definition, on_table FROM (SELECT v.table_schema AS schema_name, v.table_name AS object_name, 'VIEW' AS object_type, v.view_definition AS definition, 0 AS on_table FROM information_schema.views v WHERE v.table_schema = DATABASE() AND {} UNION ALL SELECT r.routine_schema, r.routine_name, r.routine_type, r.routine_definition, 0 FROM information_schema.routines r WHERE r.routine_schema = DATABASE() AND {} UNION ALL SELECT t.trigger_schema, t.trigger_name, 'TRIGGER', t.action_statement, IF(t.event_object_table = {}, 1, 0) FROM information_schema.triggers t WHERE t.trigger_schema = DATABASE() AND (t.event_object_table = {} OR {})) d ORDER BY schema_name, object_name",
                hit("v.view_definition"),
                hit("r.routine_definition"),
                literal_backslash(table),
                literal_backslash(table),
                hit("t.action_statement"),
            )
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => format!(
            "SELECT 'main' AS schema_name, m.name AS object_name, m.type AS object_type, m.sql AS definition, CASE WHEN m.type <> 'view' AND lower(m.tbl_name) = lower({}) THEN 1 ELSE 0 END AS on_table FROM sqlite_master m WHERE m.type IN ('view', 'trigger', 'index') AND instr(lower(m.sql), lower({})) > 0 ORDER BY m.name",
            literal(table),
            literal(table)
        ),
        ConnectionKind::DuckDbFile => {
            let name = literal(table);
            format!(
                "SELECT schema_name, object_name, object_type, definition FROM (SELECT schema_name, view_name AS object_name, 'VIEW' AS object_type, sql AS definition FROM duckdb_views() WHERE database_name = current_database() AND NOT internal UNION ALL SELECT schema_name, function_name, 'MACRO', macro_definition FROM duckdb_functions() WHERE database_name = current_database() AND NOT internal AND function_type IN ('macro', 'table_macro')) d WHERE contains(lower(definition), lower({name})) ORDER BY schema_name, object_name"
            )
        }
        ConnectionKind::ClickHouseHttp => format!(
            "SELECT database AS schema_name, name AS object_name, 'VIEW' AS object_type, as_select AS definition FROM system.tables WHERE database = currentDatabase() AND engine IN ('View', 'LiveView', 'WindowView', 'MaterializedView') AND positionCaseInsensitive(as_select, {}) > 0 ORDER BY name",
            literal_backslash(table)
        ),
        // Source is stored by line. A view's text is LONG; its searchable
        // copy stops at 4,000 characters, so a longer one may stay unread.
        ConnectionKind::OracleNet => {
            let name = literal(table);
            format!(
                "SELECT schema_name, object_name, object_type, line_no, definition FROM (SELECT s.owner AS schema_name, s.name AS object_name, s.type AS object_type, s.line AS line_no, s.text AS definition FROM all_source s WHERE (s.owner, s.name, s.type) IN (SELECT h.owner, h.name, h.type FROM all_source h WHERE h.owner IN (SELECT username FROM all_users WHERE oracle_maintained = 'N' OR username = USER) AND INSTR(UPPER(h.text), UPPER({name})) > 0) UNION ALL SELECT v.owner, v.view_name, 'VIEW', 1, v.text_vc FROM all_views v WHERE v.owner IN (SELECT username FROM all_users WHERE oracle_maintained = 'N' OR username = USER) AND (v.text_length > 4000 OR INSTR(UPPER(v.text_vc), UPPER({name})) > 0)) ORDER BY schema_name, object_name, object_type, line_no"
            )
        }
        _ => return None,
    };
    Some(sql)
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::{answer, s, shop};
    use super::*;
    use sqlly_core::CellValue;

    fn at<'a>(id: &'a ObjectId, column: Option<&'a str>) -> Target<'a> {
        let shop = shop();
        let table_at = shop.tables.iter().position(|t| t.id == *id).unwrap();
        Target {
            id,
            column,
            table_at,
            column_at: column.map(|name| {
                shop.tables[table_at]
                    .columns
                    .iter()
                    .position(|c| c.name == name)
                    .unwrap()
            }),
        }
    }

    fn view(name: &str, sql: &str) -> Definition {
        Definition {
            kind: Kind::View,
            name: name.to_string(),
            sql: sql.to_string(),
            on_table: false,
        }
    }

    fn record(name: &str, proven: bool, column: bool) -> Recorded {
        Recorded {
            kind: Kind::View,
            name: name.to_string(),
            proven,
            column,
        }
    }

    fn run(
        column: Option<&str>,
        recorded: &[Recorded],
        definitions: &[Definition],
        settled: bool,
    ) -> Vec<(String, Evidence, Detail)> {
        let id = ObjectId::new("public", "orders");
        let shape = Shape::new(&shop(), "db");
        let texts: Vec<&str> = definitions.iter().map(|d| d.sql.as_str()).collect();
        let parsed = references::find(&shape, &texts);
        stored(&at(&id, column), recorded, definitions, &parsed, settled)
            .into_iter()
            .map(|d| (d.name, d.evidence, d.detail))
            .collect()
    }

    #[test]
    fn evidence_is_never_stronger_than_what_was_found() {
        let found = run(
            None,
            &[
                record("public.proven", true, false),
                record("public.guess", false, false),
            ],
            &[
                view("public.proven", "SELECT id FROM orders"),
                view("public.read", "SELECT total FROM public.orders"),
                view("public.comment", "SELECT 1 /* orders */"),
                view("public.guess", "SELECT 1 /* orders */"),
                view("public.orders", "SELECT 1 FROM orders"),
            ],
            false,
        );
        assert_eq!(
            found,
            [
                ("public.comment".to_string(), Evidence::Name, Detail::None),
                ("public.guess".to_string(), Evidence::Name, Detail::None),
                ("public.proven".to_string(), Evidence::Server, Detail::None),
                ("public.read".to_string(), Evidence::Parsed, Detail::None),
            ]
        );
    }

    #[test]
    fn a_recorded_table_use_is_no_proof_for_the_column() {
        let found = run(
            Some("total"),
            &[
                record("public.other", true, false),
                record("public.uses", true, false),
                record("public.hidden", true, false),
            ],
            &[
                view("public.other", "SELECT id FROM orders"),
                view("public.uses", "SELECT total FROM orders"),
                view("public.star", "SELECT * FROM orders"),
            ],
            false,
        );
        assert_eq!(
            found,
            [
                (
                    "public.hidden".to_string(),
                    Evidence::Name,
                    Detail::TableOnly
                ),
                (
                    "public.star".to_string(),
                    Evidence::Parsed,
                    Detail::EveryColumn
                ),
                ("public.uses".to_string(), Evidence::Parsed, Detail::None),
            ]
        );
    }

    #[test]
    fn a_server_that_knows_columns_has_the_last_word_on_views() {
        let found = run(
            Some("total"),
            &[record("public.uses", true, true)],
            &[
                view("public.star", "SELECT * FROM orders"),
                view("public.uses", "SELECT total FROM orders"),
            ],
            true,
        );
        // Its stored text has no `SELECT *`; a star there is a whole row.
        assert_eq!(
            found,
            [
                (
                    "public.star".to_string(),
                    Evidence::Parsed,
                    Detail::EveryColumn
                ),
                ("public.uses".to_string(), Evidence::Server, Detail::None),
            ]
        );
        let whole_row = [
            view("public.other", "SELECT id FROM orders"),
            view("public.row", "SELECT to_jsonb(o.*) AS j FROM orders o"),
        ];
        let found = run(Some("total"), &[], &whole_row, true);
        assert_eq!(
            found,
            [(
                "public.row".to_string(),
                Evidence::Parsed,
                Detail::EveryColumn
            )]
        );
    }

    #[test]
    fn a_trigger_uses_columns_without_naming_its_table() {
        let trigger = |on_table: bool| Definition {
            kind: Kind::Trigger,
            name: "public.audit".to_string(),
            sql: "SET NEW.total = 0".to_string(),
            on_table,
        };
        let expected = [("public.audit".to_string(), Evidence::Name, Detail::None)];
        assert_eq!(run(Some("total"), &[], &[trigger(true)], false), expected);
        assert_eq!(run(None, &[], &[trigger(true)], false), expected);
        assert!(run(Some("id"), &[], &[trigger(true)], false).is_empty());
        assert!(run(Some("total"), &[], &[trigger(false)], false).is_empty());
    }

    #[test]
    fn a_tables_own_index_uses_its_column_but_not_the_table() {
        let index = [Definition {
            kind: Kind::Index,
            name: "open_orders".to_string(),
            sql: "CREATE INDEX open_orders ON orders (id) WHERE total > 0".to_string(),
            on_table: true,
        }];
        assert_eq!(run(Some("total"), &[], &index, false).len(), 1);
        assert!(run(None, &[], &index, false).is_empty());
    }

    #[test]
    fn a_computed_column_depends_on_the_ones_it_reads() {
        let mut shop = shop();
        let mut tax = super::super::catalog::tests::column("tax", "numeric");
        tax.generated = true;
        tax.default = Some("(total * 0.2)".to_string());
        shop.tables[1].columns.push(tax);
        let orders = ObjectId::new("public", "orders");
        let found = keys(&shop, &at(&orders, Some("total")));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "public.orders.tax");
        assert_eq!(found[0].evidence, Evidence::Name);
    }

    #[test]
    fn unreadable_sql_is_a_name_match_not_silence() {
        let found = run(
            Some("total"),
            &[],
            &[view("public.odd", "%% total ?? orders %%")],
            false,
        );
        assert_eq!(
            found,
            [("public.odd".to_string(), Evidence::Name, Detail::None)]
        );
    }

    #[test]
    fn keys_count_in_both_directions_for_a_column() {
        let shop = shop();
        let orders = ObjectId::new("public", "orders");
        let customers = ObjectId::new("public", "customers");
        assert!(keys(&shop, &at(&orders, None)).is_empty());
        assert_eq!(keys(&shop, &at(&customers, None)).len(), 1);
        assert_eq!(keys(&shop, &at(&orders, Some("customer_id"))).len(), 1);
        // Pointed at by a key, and its own primary key.
        assert_eq!(keys(&shop, &at(&customers, Some("id"))).len(), 2);
        assert!(keys(&shop, &at(&customers, Some("name"))).is_empty());
    }

    #[test]
    fn past_queries_are_shown_without_values() {
        let id = ObjectId::new("public", "orders");
        let source = |sql: &str| Source {
            kind: SourceKind::History,
            label: String::new(),
            sql: sql.to_string(),
            runs: 4,
            last: None,
        };
        let shape = Shape::new(&shop(), "db");
        let found = outside_uses(
            &at(&id, Some("total")),
            &shape,
            &[
                source("SELECT total FROM orders WHERE note = 'Ann Secret'"),
                source("SELECT id FROM orders"),
                source("SELECT name FROM customers"),
            ],
        );
        assert_eq!(found.len(), 1);
        let shown = found[0].detail.english();
        assert!(
            shown.contains("4 runs") && !shown.contains("Secret"),
            "{shown}"
        );
    }

    #[test]
    fn catalog_rows_are_graded_and_named_like_the_dictionary() {
        let row =
            |direction: &str, object: &str, kind: &str| vec![s(direction), s(object), s(kind)];
        let columns = ["Direction", "Object", "Type"];
        let names = |engine| Names {
            engine,
            database: "shop".to_string(),
        };
        let mysql = recorded_rows(
            &answer(
                &columns,
                vec![
                    row("Used by", "`shop`.`v`", "VIEW DEFINITION MATCH"),
                    row("Used by", "`shop`.`p`", "PROCEDURE"),
                    row("Used by", "`shop`.`t`", "FOREIGN KEY fk"),
                    row("Uses", "`shop`.`x`", "TABLE"),
                ],
            ),
            &names(DatabaseType::MySql),
        );
        assert_eq!(mysql.len(), 2);
        assert!(mysql.iter().all(|r| !r.proven));
        assert_eq!(mysql[0].name, "v");
        let tds = recorded_rows(
            &answer(&columns, vec![row("Used by", "[dbo].[a]]b]", "VIEW")]),
            &names(DatabaseType::SqlServer),
        );
        assert!(tds[0].proven);
        assert_eq!(tds[0].name, "dbo.a]b");
        let pg = names(DatabaseType::Postgres);
        assert_eq!(object_label("public.f(integer)", &pg), "public.f(integer)");
    }

    #[test]
    fn source_lines_join_and_hidden_source_is_counted() {
        let rows = answer(
            &[
                "schema_name",
                "object_name",
                "object_type",
                "line_no",
                "definition",
            ],
            vec![
                vec![
                    s("S"),
                    s("P"),
                    s("PROCEDURE"),
                    CellValue::I64(1),
                    s("PROCEDURE p IS\n"),
                ],
                vec![
                    s("S"),
                    s("P"),
                    s("PROCEDURE"),
                    CellValue::I64(2),
                    s("BEGIN NULL; END;\n"),
                ],
                vec![
                    s("S"),
                    s("V"),
                    s("VIEW"),
                    CellValue::I64(1),
                    CellValue::Null,
                ],
            ],
        );
        let names = Names {
            engine: DatabaseType::Oracle,
            database: String::new(),
        };
        let (found, unreadable) = definition_rows(&rows, &names);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sql, "PROCEDURE p IS\nBEGIN NULL; END;\n");
        assert_eq!(unreadable, 1);
    }

    #[test]
    fn every_read_is_judged_a_read_whatever_the_name() {
        let id = ObjectId::new("pub'lic", "x'; DROP TABLE y; --\\");
        let target = Target {
            id: &id,
            column: Some("c'\\"),
            table_at: 0,
            column_at: Some(0),
        };
        for engine in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
        ] {
            let mut all = vec![
                definitions_sql(engine, &id),
                index_columns_sql(engine, &target),
            ];
            if precise_postgres(engine) {
                all.push(Some(postgres_dependents_sql(&id, target.column)));
            }
            for sql in all.into_iter().flatten() {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, &sql);
                assert!(
                    verdict.select_only,
                    "{engine:?}: {:?} {sql}",
                    verdict.reason
                );
            }
        }
    }
}
