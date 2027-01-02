//! The dictionary folder: read it, plan what changes, check it, write it.
//!
//! Nothing here writes until [`Plan::write`], and that refuses when a file
//! changed since it was read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlly_core::ConnectionProfile;

use super::DictionaryError;
use super::catalog::{Catalog, ObjectId, Table, TableKind};
use super::diagram;
use super::merge::{Merged, Outcome, Side, merge, tidy};
use super::page::{
    self, Differs, GENERATED, GoneKey, PageTexts, Part, Paths, has_merge_markers, page_object,
};
use crate::alter::{CommentChange, CommentObjectKind, render_comment_change};
use crate::audit_trail::{AuditAction, AuditEntry};

const SETTINGS: &str = "dictionary.json";
const INDEX: &str = "README.md";
const DIAGRAM: &str = "erd.md";
const ROUTINES: &str = "routines.md";
const GONE: &str = "retired.md";
const USAGE: &str = "usage.md";
const TABLES: &str = "tables";
const FORMAT: u32 = 1;

fn default_title() -> String {
    "Data dictionary".to_string()
}

/// `dictionary.json`: settings people may edit, and the descriptions both
/// sides last agreed on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub format: u32,
    #[serde(default = "default_title")]
    pub title: String,
    /// Schemas to describe; empty means all.
    #[serde(default)]
    pub schemas: Vec<String>,
    /// Write the rounded usage summary. Off unless somebody turns it on.
    #[serde(default)]
    pub include_usage: bool,
    #[serde(default)]
    agreed: Vec<Agreed>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Agreed {
    #[serde(flatten)]
    object: ObjectId,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    columns: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            format: FORMAT,
            title: default_title(),
            schemas: Vec::new(),
            include_usage: false,
            agreed: Vec::new(),
        }
    }
}

/// The folder as it is now.
#[derive(Clone, Debug, Default)]
pub struct Folder {
    root: PathBuf,
    pub settings: Settings,
    /// Every file of the dictionary by relative path, as read.
    files: BTreeMap<String, String>,
    pages: BTreeMap<ObjectId, PageTexts>,
    routines: BTreeMap<String, String>,
    gone: BTreeMap<GoneKey, String>,
}

/// Through a link, a file outside the folder would be read and replaced.
fn refuse_link(path: &Path) -> Result<(), DictionaryError> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(DictionaryError::file(
            path,
            "this is a link; a data dictionary only uses files inside its folder",
        ));
    }
    Ok(())
}

fn read_file(path: &Path) -> Result<Option<String>, DictionaryError> {
    refuse_link(path)?;
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DictionaryError::file(path, e)),
    }
}

impl Folder {
    /// Read `root`. A folder that does not exist yet is an empty dictionary.
    pub fn open(root: &Path) -> Result<Self, DictionaryError> {
        let mut folder = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        let mut take = |name: &str| -> Result<Option<String>, DictionaryError> {
            let path = root.join(name);
            let Some(text) = read_file(&path)? else {
                return Ok(None);
            };
            if has_merge_markers(&text) {
                return Err(DictionaryError::MergeMarkers(name.to_string()));
            }
            folder.files.insert(name.to_string(), text.clone());
            Ok(Some(text))
        };
        let damaged = |name: &str, why: String| DictionaryError::File {
            path: name.to_string(),
            why,
        };

        if let Some(text) = take(SETTINGS)? {
            let settings: Settings = serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(|e| damaged(SETTINGS, e.to_string()))?;
            if settings.format != FORMAT {
                return Err(damaged(
                    SETTINGS,
                    format!("format {} is newer than this SQLly", settings.format),
                ));
            }
            folder.settings = settings;
        }
        for name in [INDEX, DIAGRAM, ROUTINES, GONE, USAGE] {
            let Some(text) = take(name)? else { continue };
            if !text.trim_start_matches('\u{feff}').starts_with(GENERATED) {
                return Err(DictionaryError::NotOurs(name.to_string()));
            }
            match name {
                ROUTINES => {
                    folder.routines = page::parse_routines(&text).map_err(|e| damaged(name, e))?;
                }
                GONE => folder.gone = page::parse_gone(&text).map_err(|e| damaged(name, e))?,
                _ => {}
            }
        }
        let dir = root.join(TABLES);
        refuse_link(&dir)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(folder),
            Err(e) => return Err(DictionaryError::file(&dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| DictionaryError::file(&dir, e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".md") {
                continue;
            }
            let name = format!("{TABLES}/{name}");
            let Some(text) = take(&name)? else { continue };
            // Somebody's own page stays theirs.
            let Some(object) = page_object(&text) else {
                continue;
            };
            let texts = page::parse(&text).map_err(|e| damaged(&name, e))?;
            if folder.pages.insert(object.clone(), texts).is_some() {
                return Err(damaged(
                    &name,
                    format!("another page also describes {}", object.label()),
                ));
            }
        }
        Ok(folder)
    }

    pub fn is_new(&self) -> bool {
        self.files.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Changed,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
}

/// A description where the file and the database are not the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextState {
    pub object: ObjectId,
    pub column: Option<String>,
    pub outcome: Outcome,
    /// What the file says after this plan.
    pub file: String,
    pub database: String,
}

/// What the folder will hold, and how that differs from now.
#[derive(Clone, Debug)]
pub struct Plan {
    root: PathBuf,
    after: BTreeMap<String, String>,
    before: BTreeMap<String, String>,
    pub changes: Vec<FileChange>,
    pub texts: Vec<TextState>,
    pub tables: usize,
    /// Tables, columns and routines without any description.
    pub undescribed: usize,
    pub described: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Settles descriptions both sides changed.
    pub prefer: Option<Side>,
    /// Go on when no documented table is in the database.
    pub replace: bool,
}

/// Blank lines, line endings and trailing space do not make a file stale:
/// git and editors change them. Neither does the padding of a table, which
/// Markdown formatters add.
fn same_content(a: &str, b: &str) -> bool {
    let lines = |text: &str| -> Vec<String> {
        text.trim_start_matches('\u{feff}')
            .lines()
            .map(page::settled_line)
            .filter(|l| !l.is_empty())
            .collect()
    };
    a == b || lines(a) == lines(b)
}

/// Work out every file. `usage` is the finished usage page, or `None` when
/// the caller did not measure it; an existing one is then left alone.
pub fn plan(
    folder: &Folder,
    settings: &Settings,
    catalog: &Catalog,
    usage: Option<String>,
    options: &Options,
) -> Result<Plan, DictionaryError> {
    let mut catalog = catalog.clone();
    if !settings.schemas.is_empty() {
        let wanted = |id: &ObjectId| {
            settings
                .schemas
                .iter()
                .any(|s| super::catalog::same(s, &id.schema))
        };
        // A schema that is misspelled, gone or hidden from this login must not
        // pass as one that is described.
        let missing: Vec<&str> = settings
            .schemas
            .iter()
            .filter(|s| {
                let has = |t: &Table| super::catalog::same(s, &t.id.schema);
                !catalog.tables.iter().any(has)
            })
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(DictionaryError::File {
                path: SETTINGS.to_string(),
                why: format!(
                    "no table or view was found in schema {}; correct the list of schemas or the login's rights",
                    missing.join(", ")
                ),
            });
        }
        catalog.tables.retain(|t| wanted(&t.id));
        catalog.routines.retain(|r| wanted(&r.id));
        catalog.relations.retain(|r| wanted(&r.from));
    }
    let known = folder
        .pages
        .keys()
        .filter(|id| catalog.table(id).is_some())
        .count();
    if known == 0 && !folder.pages.is_empty() && !options.replace {
        return Err(DictionaryError::OtherDatabase(folder.pages.len()));
    }

    let agreed: BTreeMap<&ObjectId, &Agreed> = folder
        .settings
        .agreed
        .iter()
        .map(|a| (&a.object, a))
        .collect();
    let mut gone = folder.gone.clone();
    let mut texts: Vec<TextState> = Vec::new();
    let mut pages: BTreeMap<ObjectId, (PageTexts, Vec<Differs>)> = BTreeMap::new();
    let mut agreed_now: Vec<Agreed> = Vec::new();
    let (mut described, mut undescribed) = (0, 0);

    for table in &catalog.tables {
        let old = folder.pages.get(&table.id);
        let base = agreed.get(&table.id);
        let mut returning = |part: Part, column: Option<&str>| {
            gone.remove(&GoneKey {
                object: table.id.clone(),
                part,
                column: column.map(str::to_string),
            })
            .unwrap_or_default()
        };
        let mut now = PageTexts::default();
        let mut differs = Vec::new();
        let mut next = Agreed {
            object: table.id.clone(),
            ..Agreed::default()
        };
        let mut settle = |column: Option<&str>, file: String, database: &str, base: &str| {
            let merged = if catalog.keeps_comments {
                merge(&file, database, base, options.prefer)
            } else {
                Merged {
                    text: file,
                    base: String::new(),
                    outcome: Outcome::Same,
                }
            };
            if merged.outcome == Outcome::Conflict {
                differs.push(Differs {
                    column: column.map(str::to_string),
                    database: database.to_string(),
                });
            }
            if merged.outcome != Outcome::Same {
                texts.push(TextState {
                    object: table.id.clone(),
                    column: column.map(str::to_string),
                    outcome: merged.outcome,
                    file: merged.text.clone(),
                    database: database.to_string(),
                });
            }
            if merged.text.is_empty() {
                undescribed += 1;
            } else {
                described += 1;
            }
            merged
        };

        let kept = returning(Part::Description, None);
        let file = old
            .map(|p| p.description.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or(kept);
        let merged = settle(
            None,
            file,
            &table.comment,
            base.map_or("", |b| b.description.as_str()),
        );
        now.description = merged.text;
        next.description = merged.base;
        for column in &table.columns {
            let kept = returning(Part::Column, Some(&column.name));
            let file = old
                .and_then(|p| p.columns.get(&column.name).cloned())
                .unwrap_or(kept);
            let merged = settle(
                Some(&column.name),
                file,
                &column.comment,
                base.and_then(|b| b.columns.get(&column.name))
                    .map_or("", String::as_str),
            );
            if !merged.text.is_empty() {
                now.columns.insert(column.name.clone(), merged.text);
            }
            if !merged.base.is_empty() {
                next.columns.insert(column.name.clone(), merged.base);
            }
        }
        let kept = returning(Part::Notes, None);
        now.notes = old
            .map(|p| p.notes.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or(kept);

        // Columns the page describes and the table no longer has.
        for (name, text) in old.into_iter().flat_map(|p| &p.columns) {
            if !table.columns.iter().any(|c| c.name == *name) {
                gone.insert(
                    GoneKey {
                        object: table.id.clone(),
                        part: Part::Column,
                        column: Some(name.clone()),
                    },
                    text.clone(),
                );
            }
        }
        if !next.description.is_empty() || !next.columns.is_empty() {
            agreed_now.push(next);
        }
        pages.insert(table.id.clone(), (now, differs));
    }
    for (id, old) in &folder.pages {
        if pages.contains_key(id) {
            continue;
        }
        let mut keep = |part: Part, column: Option<&String>, text: &String| {
            if !text.is_empty() {
                gone.insert(
                    GoneKey {
                        object: id.clone(),
                        part,
                        column: column.cloned(),
                    },
                    text.clone(),
                );
            }
        };
        keep(Part::Description, None, &old.description);
        keep(Part::Notes, None, &old.notes);
        for (name, text) in &old.columns {
            keep(Part::Column, Some(name), text);
        }
    }

    // Routine pages show a label, so that is what a kept text goes by.
    let routine_key = |label: &str| GoneKey {
        object: ObjectId::new("", label),
        part: Part::Routine,
        column: None,
    };
    let mut routine_texts: BTreeMap<ObjectId, String> = BTreeMap::new();
    let mut labels: BTreeSet<String> = BTreeSet::new();
    for routine in &catalog.routines {
        let label = routine.id.label();
        if !labels.insert(label.clone()) {
            continue;
        }
        let kept = gone.remove(&routine_key(&label));
        match folder.routines.get(&label).cloned().or(kept) {
            Some(text) => {
                described += 1;
                routine_texts.insert(routine.id.clone(), text);
            }
            None => undescribed += 1,
        }
    }
    for (label, text) in &folder.routines {
        if !labels.contains(label) {
            gone.insert(routine_key(label), text.clone());
        }
    }

    let paths = Paths::new(catalog.tables.iter().map(|t| t.id.clone()));
    let mut after: BTreeMap<String, String> = BTreeMap::new();
    for table in &catalog.tables {
        let (Some(file), Some((texts, differs))) = (paths.get(&table.id), pages.get(&table.id))
        else {
            continue;
        };
        after.insert(
            format!("{TABLES}/{file}"),
            page::render(&catalog, table, texts, differs, &paths),
        );
    }
    let mut extra = Vec::new();
    if !catalog.relations.is_empty() {
        extra.push(("Relationships", DIAGRAM));
        after.insert(DIAGRAM.to_string(), diagram::render(&catalog));
    }
    if !catalog.routines.is_empty() {
        extra.push(("Procedures, functions and triggers", ROUTINES));
        after.insert(
            ROUTINES.to_string(),
            page::render_routines(&catalog.routines, &routine_texts),
        );
    }
    if settings.include_usage {
        extra.push(("Usage", USAGE));
        let page = usage
            .or_else(|| folder.files.get(USAGE).cloned())
            .unwrap_or_else(|| {
                format!("{GENERATED}\n# Usage\n\nNot measured yet. Write the dictionary to fill this page.\n")
            });
        after.insert(USAGE.to_string(), page);
    }
    if !gone.is_empty() {
        extra.push(("Kept descriptions", GONE));
        after.insert(GONE.to_string(), page::render_gone(&gone));
    }
    let descriptions = pages
        .iter()
        .map(|(id, (texts, _))| (id.clone(), texts.description.clone()))
        .collect();
    after.insert(
        INDEX.to_string(),
        page::render_index(&settings.title, &catalog, &descriptions, &paths, &extra),
    );
    let saved = Settings {
        format: FORMAT,
        agreed: agreed_now,
        ..settings.clone()
    };
    let mut json = serde_json::to_string_pretty(&saved).map_err(|e| DictionaryError::File {
        path: SETTINGS.to_string(),
        why: e.to_string(),
    })?;
    json.push('\n');
    after.insert(SETTINGS.to_string(), json);

    // A page of somebody's own where one of ours must go.
    for name in after.keys().filter(|n| n.starts_with(TABLES)) {
        if folder
            .files
            .get(name)
            .is_some_and(|text| page_object(text).is_none())
        {
            return Err(DictionaryError::NotOurs(name.clone()));
        }
    }
    let mut changes = Vec::new();
    for (path, text) in &after {
        let kind = match folder.files.get(path) {
            None => ChangeKind::Added,
            Some(old) if !same_content(old, text) => ChangeKind::Changed,
            Some(_) => continue,
        };
        changes.push(FileChange {
            path: path.clone(),
            kind,
        });
    }
    for (path, text) in &folder.files {
        let ours = !path.starts_with(TABLES) || page_object(text).is_some();
        if ours && !after.contains_key(path) {
            changes.push(FileChange {
                path: path.clone(),
                kind: ChangeKind::Removed,
            });
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Plan {
        root: folder.root.clone(),
        before: folder.files.clone(),
        after,
        changes,
        texts,
        tables: catalog.tables.len(),
        undescribed,
        described,
    })
}

impl Plan {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The text a file will have, for a preview.
    pub fn text(&self, path: &str) -> Option<&str> {
        self.after.get(path).map(String::as_str)
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &TextState> {
        self.texts.iter().filter(|t| t.outcome == Outcome::Conflict)
    }

    /// Files that no longer match the database. Usage moves by itself, so it
    /// never makes a check fail.
    pub fn stale(&self) -> impl Iterator<Item = &FileChange> {
        self.changes
            .iter()
            .filter(|c| c.path != USAGE || c.kind != ChangeKind::Changed)
    }

    /// Table pages that go away. A table this login may no longer see looks
    /// the same as a dropped one, so callers say how many there are.
    pub fn pages_removed(&self) -> usize {
        self.changes
            .iter()
            .filter(|c| c.kind == ChangeKind::Removed && c.path.starts_with(TABLES))
            .count()
    }

    /// The removed file that `change` only spells in another case. Where file
    /// names ignore case, both are one file.
    fn respelled(&self, change: &FileChange) -> Option<&FileChange> {
        let path = change.path.to_lowercase();
        self.changes.iter().find(|c| {
            change.kind == ChangeKind::Added
                && c.kind == ChangeKind::Removed
                && c.path.to_lowercase() == path
        })
    }

    pub fn is_current(&self) -> bool {
        self.stale().next().is_none() && self.conflicts().next().is_none()
    }

    /// Write the changed files and remove the ones that have no table any
    /// more. Kept descriptions are written first, so an interrupted run
    /// leaves a text twice rather than nowhere.
    pub fn write(&self, profile: &ConnectionProfile) -> Result<usize, DictionaryError> {
        self.check_unchanged()?;
        if self.changes.is_empty() {
            return Ok(0);
        }
        crate::audit_trail::record(AuditEntry {
            at: Utc::now(),
            action: AuditAction::Export,
            actor: os_user(),
            connection_id: Some(profile.id.0),
            connection_name: Some(profile.name.clone()),
            database: profile.database.clone(),
            sql_sha256: None,
            sql_redacted: None,
            rows: None,
            subject: Some(format!("data dictionary: {}", self.root.display())),
            reason: None,
        })
        .map_err(|e| DictionaryError::Audit(e.to_string()))?;
        self.apply()
    }

    fn check_unchanged(&self) -> Result<(), DictionaryError> {
        refuse_link(&self.root.join(TABLES))?;
        for change in &self.changes {
            let now = read_file(&self.root.join(&change.path))?;
            let same_file = |old: &FileChange| now.as_ref() == self.before.get(&old.path);
            if now.as_ref() != self.before.get(&change.path)
                && !self.respelled(change).is_some_and(same_file)
            {
                return Err(DictionaryError::ChangedMeanwhile(change.path.clone()));
            }
        }
        Ok(())
    }

    fn apply(&self) -> Result<usize, DictionaryError> {
        let mut renamed: BTreeSet<&str> = BTreeSet::new();
        let mut order: Vec<&FileChange> = self.changes.iter().collect();
        order.sort_by_key(|c| (c.kind == ChangeKind::Removed, c.path != GONE));
        for change in &order {
            let path = self.root.join(&change.path);
            let fail = |e: std::io::Error| DictionaryError::file(&path, e);
            match self.after.get(&change.path) {
                Some(text) => {
                    if let Some(old) = self.respelled(change)
                        && renamed.insert(&old.path)
                    {
                        std::fs::rename(self.root.join(&old.path), &path).map_err(fail)?;
                    }
                    replace_file(&path, text)?;
                }
                None if renamed.contains(change.path.as_str()) => {}
                None => std::fs::remove_file(&path).map_err(fail)?,
            }
        }
        Ok(order.len())
    }

    /// Statements that carry the file's newer descriptions into the
    /// database, and what could not be scripted. `table_ddl` is asked for a
    /// table's own `CREATE` text, which MySQL needs to restate a column.
    pub fn comment_script(
        &self,
        catalog: &Catalog,
        table_ddl: &BTreeMap<ObjectId, String>,
    ) -> CommentScript {
        let mut script = CommentScript::default();
        for state in &self.texts {
            if state.outcome != Outcome::FileIsNewer {
                continue;
            }
            let Some(table) = catalog.table(&state.object) else {
                continue;
            };
            let change = CommentChange {
                column: state.column.clone(),
                from: (!state.database.is_empty()).then(|| state.database.clone()),
                to: Some(state.file.clone()),
            };
            let schema = (!table.id.schema.is_empty()).then_some(table.id.schema.as_str());
            match render_comment_change(
                catalog.engine,
                schema,
                &table.id.name,
                comment_kind(table),
                &change,
                table_ddl.get(&table.id).map(String::as_str),
            ) {
                Ok(Some(sql)) => {
                    script.statements += 1;
                    let sql = sql.trim_end();
                    let sql = own_keyword(table.kind, sql);
                    script.sql.push_str(&sql);
                    if !sql.ends_with(';') {
                        script.sql.push(';');
                    }
                    script.sql.push('\n');
                }
                Ok(None) => {}
                Err(why) => {
                    let name = match &state.column {
                        Some(column) => format!("{}.{column}", table.id.label()),
                        None => table.id.label(),
                    };
                    script.left_out.push((name, why));
                }
            }
        }
        script
    }

    /// Tables [`Self::comment_script`] needs the `CREATE` text of.
    pub fn needs_ddl(&self, catalog: &Catalog) -> Vec<ObjectId> {
        if catalog.engine.connection_kind() != sqlly_core::ConnectionKind::MySqlWire {
            return Vec::new();
        }
        let ids: BTreeSet<ObjectId> = self
            .texts
            .iter()
            .filter(|t| t.outcome == Outcome::FileIsNewer && t.column.is_some())
            .map(|t| t.object.clone())
            .collect();
        ids.into_iter().collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommentScript {
    pub sql: String,
    pub statements: usize,
    /// Object and reason.
    pub left_out: Vec<(String, String)>,
}

/// The engine's own `CREATE TABLE` text of each table.
pub async fn read_table_ddl(
    services: &crate::Services,
    profile: &ConnectionProfile,
    tables: &[ObjectId],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<BTreeMap<ObjectId, String>, DictionaryError> {
    let quote = |name: &str| format!("`{}`", name.replace('`', "``"));
    let mut found = BTreeMap::new();
    for id in tables {
        let name = if id.schema.is_empty() {
            quote(&id.name)
        } else {
            format!("{}.{}", quote(&id.schema), quote(&id.name))
        };
        let table = crate::tool_read::read_table(
            services.queries.clone(),
            profile,
            &format!("SHOW CREATE TABLE {name}"),
            1,
            cancel,
        )
        .await?;
        if let Some(ddl) = table.text(0, &["Create Table"]) {
            found.insert(id.clone(), ddl);
        }
    }
    Ok(found)
}

fn comment_kind(table: &Table) -> CommentObjectKind {
    match table.kind {
        TableKind::Table | TableKind::ForeignTable => CommentObjectKind::Table,
        TableKind::View | TableKind::MaterializedView => CommentObjectKind::View,
    }
}

/// PostgreSQL refuses `ON VIEW` for a materialized view and `ON TABLE` for a
/// foreign table. A column's statement is the same for all of them.
fn own_keyword(kind: TableKind, sql: &str) -> String {
    let (plain, own) = match kind {
        TableKind::MaterializedView => ("COMMENT ON VIEW ", "COMMENT ON MATERIALIZED VIEW "),
        TableKind::ForeignTable => ("COMMENT ON TABLE ", "COMMENT ON FOREIGN TABLE "),
        TableKind::Table | TableKind::View => return sql.to_string(),
    };
    match sql.strip_prefix(plain) {
        Some(rest) => format!("{own}{rest}"),
        None => sql.to_string(),
    }
}

fn os_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

/// Replace `path` whole: a reader sees the old text or the new one.
fn replace_file(path: &Path, text: &str) -> Result<(), DictionaryError> {
    let fail = |e: std::io::Error| DictionaryError::file(path, e);
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(fail)?;
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let temporary = dir.join(name);
    let written = std::fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(fail)
}

impl Settings {
    /// These settings with the given ones changed.
    pub fn with(
        mut self,
        title: Option<String>,
        schemas: Option<Vec<String>>,
        include_usage: Option<bool>,
    ) -> Self {
        if let Some(title) = title.map(|t| tidy(&t)).filter(|t| !t.is_empty()) {
            self.title = title;
        }
        if let Some(mut schemas) = schemas {
            schemas.sort();
            schemas.dedup();
            self.schemas = schemas;
        }
        if let Some(on) = include_usage {
            self.include_usage = on;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::shop;
    use super::*;

    fn build(root: &Path, catalog: &Catalog, options: &Options) -> Plan {
        let folder = Folder::open(root).unwrap();
        plan(&folder, &folder.settings, catalog, None, options).unwrap()
    }

    /// [`Plan::write`] without the audit entry, which goes to the real home.
    fn put(plan: &Plan) {
        plan.check_unchanged().unwrap();
        plan.apply().unwrap();
    }

    fn edit(root: &Path, file: &str, from: &str, to: &str) {
        let path = root.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{text}");
        std::fs::write(path, text.replacen(from, to, 1)).unwrap();
    }

    const ORDERS: &str = "tables/public.orders.md";

    #[test]
    fn an_unchanged_schema_changes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = build(dir.path(), &shop(), &Options::default());
        assert!(!first.is_current());
        put(&first);
        let second = build(dir.path(), &shop(), &Options::default());
        assert!(second.changes.is_empty(), "{:?}", second.changes);
        assert!(second.is_current());
        assert_eq!(first.after, second.after);
        // Git on Windows may check the files out with other line endings.
        for path in first.after.keys() {
            let path = dir.path().join(path);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, text.replace('\n', "\r\n")).unwrap();
        }
        assert!(build(dir.path(), &shop(), &Options::default()).is_current());
    }

    #[test]
    fn a_schema_change_makes_the_check_fail() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut changed = shop();
        changed.tables[1].columns[2].type_name = "numeric(12,2)".to_string();
        let plan = build(dir.path(), &changed, &Options::default());
        let paths: Vec<&str> = plan.stale().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, [ORDERS]);
    }

    #[test]
    fn files_name_no_server_or_database_and_no_usage_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let plan = build(dir.path(), &shop(), &Options::default());
        assert!(!plan.after.contains_key(USAGE));
        let folder = Folder::open(dir.path()).unwrap();
        let on = folder.settings.clone().with(None, None, Some(true));
        let page = format!("{GENERATED}\nx\n");
        let plan = super::plan(&folder, &on, &shop(), Some(page), &Options::default()).unwrap();
        assert!(plan.after.contains_key(USAGE));
    }

    #[test]
    fn an_edit_in_the_file_is_kept_and_scripted() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        edit(
            dir.path(),
            "tables/public.customers.md",
            "Full name",
            "It's the \\| full name",
        );
        let plan = build(dir.path(), &shop(), &Options::default());
        assert!(plan.is_current(), "{:?}", plan.changes);
        let script = plan.comment_script(&shop(), &BTreeMap::new());
        assert_eq!(script.statements, 1);
        assert!(
            script.sql.contains("It''s the | full name"),
            "{}",
            script.sql
        );
        assert!(script.left_out.is_empty());
    }

    #[test]
    fn a_materialized_view_is_described_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = shop();
        catalog.tables[0].kind = TableKind::MaterializedView;
        put(&build(dir.path(), &catalog, &Options::default()));
        edit(
            dir.path(),
            "tables/public.customers.md",
            "People who buy",
            "Buyers",
        );
        let plan = build(dir.path(), &catalog, &Options::default());
        let sql = plan.comment_script(&catalog, &BTreeMap::new()).sql;
        assert!(
            sql.starts_with("COMMENT ON MATERIALIZED VIEW \"public\".\"customers\""),
            "{sql}"
        );
    }

    #[test]
    fn a_foreign_table_is_described_as_one_and_its_column_as_any() {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = shop();
        catalog.tables[0].kind = TableKind::ForeignTable;
        put(&build(dir.path(), &catalog, &Options::default()));
        let page = "tables/public.customers.md";
        edit(dir.path(), page, "People who buy", "Buyers");
        edit(dir.path(), page, "Full name", "Whole name");
        let plan = build(dir.path(), &catalog, &Options::default());
        let sql = plan.comment_script(&catalog, &BTreeMap::new()).sql;
        assert!(
            sql.contains("COMMENT ON FOREIGN TABLE \"public\".\"customers\" IS 'Buyers';"),
            "{sql}"
        );
        assert!(
            sql.contains("COMMENT ON COLUMN \"public\".\"customers\".\"name\" IS 'Whole name';"),
            "{sql}"
        );
    }

    #[test]
    fn an_edit_in_the_database_reaches_the_file() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut changed = shop();
        changed.tables[0].comment = "Buyers".to_string();
        let plan = build(dir.path(), &changed, &Options::default());
        assert!(!plan.is_current());
        assert!(
            plan.text("tables/public.customers.md")
                .unwrap()
                .contains("Buyers")
        );
        put(&plan);
        assert!(build(dir.path(), &changed, &Options::default()).is_current());
    }

    #[test]
    fn two_edits_keep_both_texts_until_one_is_chosen() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        edit(
            dir.path(),
            "tables/public.customers.md",
            "People who buy",
            "From the file",
        );
        let mut changed = shop();
        changed.tables[0].comment = "From the database".to_string();
        for _ in 0..2 {
            let plan = build(dir.path(), &changed, &Options::default());
            assert_eq!(plan.conflicts().count(), 1);
            assert!(!plan.is_current());
            let page = plan.text("tables/public.customers.md").unwrap();
            assert!(page.contains("From the file") && page.contains("From the database"));
            put(&plan);
        }
        let options = Options {
            prefer: Some(Side::File),
            ..Options::default()
        };
        let plan = build(dir.path(), &changed, &options);
        assert_eq!(plan.conflicts().count(), 0);
        put(&plan);
        let plan = build(dir.path(), &changed, &Options::default());
        assert!(plan.is_current(), "{:?}", plan.changes);
        assert_eq!(
            plan.comment_script(&changed, &BTreeMap::new()).statements,
            1
        );
    }

    #[test]
    fn texts_of_a_dropped_table_and_column_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut plain = shop();
        for table in &mut plain.tables {
            table.comment.clear();
            for column in &mut table.columns {
                column.comment.clear();
            }
        }
        put(&build(dir.path(), &plain, &Options::default()));
        let path = dir.path().join(ORDERS);
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text
            .replacen(
                "<!-- sqlly:notes -->\n",
                "<!-- sqlly:notes -->\nAsk sales\n",
                1,
            )
            .replacen(
                "| `total` | `numeric(10,2)` | no |  |  |  |",
                "| `total` | `numeric(10,2)` | no |  |  | Net |",
                1,
            );
        std::fs::write(&path, text).unwrap();

        let mut fewer = plain.clone();
        fewer.tables.remove(1);
        fewer.relations.clear();
        put(&build(dir.path(), &fewer, &Options::default()));
        assert!(!path.exists());
        let kept = std::fs::read_to_string(dir.path().join(GONE)).unwrap();
        assert!(kept.contains("Ask sales") && kept.contains("Net"), "{kept}");

        put(&build(dir.path(), &plain, &Options::default()));
        let back = std::fs::read_to_string(&path).unwrap();
        assert!(back.contains("Ask sales") && back.contains("Net"), "{back}");
        assert!(!dir.path().join(GONE).exists());
    }

    #[test]
    fn the_wrong_database_or_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut empty = shop();
        empty.tables.clear();
        empty.relations.clear();
        let folder = Folder::open(dir.path()).unwrap();
        let refused = plan(&folder, &folder.settings, &empty, None, &Options::default());
        assert_eq!(refused.unwrap_err(), DictionaryError::OtherDatabase(2));

        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(INDEX), "# My project\n").unwrap();
        assert!(matches!(
            Folder::open(repo.path()),
            Err(DictionaryError::NotOurs(_))
        ));
        edit(dir.path(), ORDERS, "## Notes", "<<<<<<< HEAD\n## Notes");
        assert!(matches!(
            Folder::open(dir.path()),
            Err(DictionaryError::MergeMarkers(_))
        ));
    }

    #[test]
    fn a_page_of_somebodys_own_is_never_overwritten_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let own = dir.path().join(TABLES).join("own.md");
        std::fs::write(&own, "mine\n").unwrap();
        assert!(build(dir.path(), &shop(), &Options::default()).is_current());
        std::fs::write(dir.path().join(ORDERS), "mine\n").unwrap();
        let folder = Folder::open(dir.path()).unwrap();
        assert!(matches!(
            plan(
                &folder,
                &folder.settings,
                &shop(),
                None,
                &Options::default()
            ),
            Err(DictionaryError::NotOurs(_))
        ));
    }

    #[test]
    fn a_table_renamed_in_case_only_gets_its_file() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut changed = shop();
        changed.tables[1].id.name = "Orders".to_string();
        changed.relations[0].from.name = "Orders".to_string();
        changed.tables.sort_by(|a, b| a.id.cmp(&b.id));
        put(&build(dir.path(), &changed, &Options::default()));
        let mut names: Vec<String> = std::fs::read_dir(dir.path().join(TABLES))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["public.Orders.md", "public.customers.md"]);
        assert!(build(dir.path(), &changed, &Options::default()).is_current());
    }

    #[test]
    fn a_schema_without_tables_is_an_error_not_an_empty_dictionary() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::open(dir.path()).unwrap();
        let settings = |names: &[&str]| {
            let names = names.iter().map(|n| n.to_string()).collect();
            Settings::default().with(None, Some(names), None)
        };
        let run = |names: &[&str]| {
            plan(
                &folder,
                &settings(names),
                &shop(),
                None,
                &Options::default(),
            )
        };
        assert_eq!(run(&["Public"]).unwrap().tables, 2);
        assert!(matches!(
            run(&["publik"]),
            Err(DictionaryError::File { .. })
        ));
        assert!(matches!(
            run(&["public", "sales"]),
            Err(DictionaryError::File { .. })
        ));
    }

    #[test]
    fn padding_and_a_byte_order_mark_do_not_make_a_file_stale() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        edit(
            dir.path(),
            ORDERS,
            "| Column | Type |",
            "| Column   | Type  |",
        );
        edit(dir.path(), ORDERS, "| --- | --- |", "| -------- | ----- |");
        let settings = dir.path().join(SETTINGS);
        let text = std::fs::read_to_string(&settings).unwrap();
        std::fs::write(&settings, format!("\u{feff}{text}")).unwrap();
        let plan = build(dir.path(), &shop(), &Options::default());
        assert!(plan.is_current(), "{:?}", plan.changes);
    }

    #[test]
    fn removed_table_pages_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut fewer = shop();
        fewer.tables.remove(1);
        fewer.relations.clear();
        let plan = build(dir.path(), &fewer, &Options::default());
        assert_eq!(plan.pages_removed(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let linked = |name: &str, target: PathBuf| {
            let dir = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
            Folder::open(dir.path()).map(|_| ())
        };
        let nowhere = outside.path().join("missing.json");
        for (name, target) in [(TABLES, outside.path().to_path_buf()), (SETTINGS, nowhere)] {
            assert!(
                matches!(linked(name, target), Err(DictionaryError::File { .. })),
                "{name}"
            );
        }
    }

    #[test]
    fn a_file_changed_after_the_plan_stops_the_write() {
        let dir = tempfile::tempdir().unwrap();
        put(&build(dir.path(), &shop(), &Options::default()));
        let mut changed = shop();
        changed.tables[1].comment = "New".to_string();
        let plan = build(dir.path(), &changed, &Options::default());
        edit(dir.path(), ORDERS, "## Notes", "## Notes ");
        let refused = plan.write(&super::super::sources::tests::profile("s", "d"));
        assert!(matches!(refused, Err(DictionaryError::ChangedMeanwhile(_))));
    }
}
