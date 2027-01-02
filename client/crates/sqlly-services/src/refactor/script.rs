//! The migration script: the rename, then every view, procedure, function
//! and trigger whose text must change. Text only; nothing runs from here.

use sqlly_core::{ConnectionKind, DatabaseType, DisplayMessage, ObjectKind};
use sqlly_lang::sqllex::oracle_script::split_script_spans;
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

use super::resolve::{Target, stored_key, word_spans};
use crate::alter::{
    AlterScript, Change, ChangeSet, DraftColumn, RenderOptions, TableDraft, TableRef,
    TableSnapshot, render,
};
use crate::dump_render::{ends_with_line_comment, script_definition, write_separator};
use crate::script_set::{
    ScriptSetObject, comment_safe, definition_dependencies, order_for_create_with_deps,
};

/// One database object with its definition as the server printed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectText {
    pub kind: ObjectKind,
    pub schema: String,
    pub name: String,
    pub text: String,
    /// SQL Server settings that were off when the object was made. It keeps
    /// them, and an `ALTER` would replace them with those of the session.
    pub off: Vec<&'static str>,
}

impl ObjectText {
    pub fn label(&self) -> String {
        if self.schema.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }
}

/// Whether the engine rewrites this object itself when the table changes, so
/// a script must not touch it.
pub fn follows_by_itself(db: DatabaseType, kind: &ObjectKind) -> bool {
    match db.connection_kind() {
        // Views and triggers are stored by reference, function bodies as text.
        ConnectionKind::PostgresWire => matches!(
            kind,
            ObjectKind::View | ObjectKind::MaterializedView | ObjectKind::Trigger
        ),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => true,
        _ => false,
    }
}

/// An index or constraint whose name contains the old name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarriedName {
    pub index: bool,
    pub old: String,
    pub new: String,
    /// The statement that renames it, when the engine has one.
    pub sql: Option<String>,
}

pub(super) fn quoted_path(db: DatabaseType, parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| db.quote_identifier(p))
        .collect::<Vec<_>>()
        .join(".")
}

/// Indexes and constraints named after the old name, with their renames. The
/// statements run after the rename, so they use the new table name.
pub fn carried_names(target: &Target, snapshot: &TableSnapshot) -> Vec<CarriedName> {
    let old = target.old_name().to_lowercase();
    let table = if target.column.is_none() {
        target.new_name.as_str()
    } else {
        target.table.as_str()
    };
    let mut names: Vec<(bool, &str)> = Vec::new();
    let constraints = snapshot
        .pk_constraint_name
        .iter()
        .chain(snapshot.foreign_keys.iter().map(|f| &f.name))
        .chain(
            snapshot
                .check_constraints
                .iter()
                .filter_map(|c| c.name.as_ref()),
        );
    for name in constraints {
        names.push((false, name));
    }
    for index in &snapshot.indexes {
        // A key's index carries the constraint's name and follows it.
        if !names.iter().any(|(_, n)| *n == index.name) {
            names.push((true, &index.name));
        }
    }
    names
        .into_iter()
        .filter_map(|(index, name)| {
            let at = name.to_lowercase().find(&old)?;
            // Lowercasing can change byte lengths outside ASCII.
            let end = at + target.old_name().len();
            let (head, tail) = (name.get(..at)?, name.get(end..)?);
            let new = format!("{head}{}{tail}", target.new_name);
            let sql = rename_carried(target.db, &target.schema, table, index, name, &new);
            Some(CarriedName {
                index,
                old: name.to_string(),
                new,
                sql,
            })
        })
        .collect()
}

fn rename_carried(
    db: DatabaseType,
    schema: &str,
    table: &str,
    index: bool,
    old: &str,
    new: &str,
) -> Option<String> {
    let q = |s: &str| db.quote_identifier(s);
    let owner = quoted_path(db, &[schema, table]);
    let literal = |s: String| s.replace('\'', "''");
    match (db.connection_kind(), index) {
        (ConnectionKind::Tds, true) => Some(format!(
            "EXEC sp_rename N'{}', N'{}', N'INDEX';",
            literal(quoted_path(db, &[schema, table, old])),
            literal(new.to_string())
        )),
        (ConnectionKind::Tds, false) => Some(format!(
            "EXEC sp_rename N'{}', N'{}', N'OBJECT';",
            literal(quoted_path(db, &[schema, old])),
            literal(new.to_string())
        )),
        (ConnectionKind::PostgresWire, true) => Some(format!(
            "ALTER INDEX {} RENAME TO {};",
            quoted_path(db, &[schema, old]),
            q(new)
        )),
        (ConnectionKind::PostgresWire, false) => Some(format!(
            "ALTER TABLE {owner} RENAME CONSTRAINT {} TO {};",
            q(old),
            q(new)
        )),
        (ConnectionKind::MySqlWire, true) => Some(format!(
            "ALTER TABLE {owner} RENAME INDEX {} TO {};",
            q(old),
            q(new)
        )),
        _ if db.family() == Dialect::Oracle => Some(if index {
            format!(
                "ALTER INDEX {} RENAME TO {};",
                quoted_path(db, &[schema, old]),
                q(new)
            )
        } else {
            format!(
                "ALTER TABLE {owner} RENAME CONSTRAINT {} TO {};",
                q(old),
                q(new)
            )
        }),
        _ => None,
    }
}

/// The statement that renames a table on the engines where the rename dialog's
/// general form is wrong; `None` leaves it to that form.
pub fn table_rename_sql(target: &Target) -> Option<String> {
    let db = target.db;
    let old = quoted_path(db, &[&target.schema, &target.table]);
    let same_schema = quoted_path(db, &[&target.schema, &target.new_name]);
    match db {
        DatabaseType::ClickHouse => Some(format!("RENAME TABLE {old} TO {same_schema};")),
        // A bare new name would be read in the session's schema.
        DatabaseType::Databricks | DatabaseType::Snowflake => {
            Some(format!("ALTER TABLE {old} RENAME TO {same_schema};"))
        }
        // Double quotes are text here, and the new name takes no dataset.
        DatabaseType::BigQuery | DatabaseType::Spanner => Some(format!(
            "ALTER TABLE {old} RENAME TO {};",
            db.quote_identifier(&target.new_name)
        )),
        _ => None,
    }
}

/// The statement that renames a column, from the structure editor's own
/// renderer. Dependent views are left out: they are recreated with new text.
pub fn column_rename_sql(target: &Target, snapshot: &TableSnapshot) -> Result<AlterScript, String> {
    let Some(old) = &target.column else {
        return Err("not a column".to_string());
    };
    let mut snapshot = snapshot.clone();
    snapshot.dependent_views.clear();
    let key = stored_key(target.db, old);
    let stored = snapshot
        .columns
        .iter()
        .find(|c| stored_key(target.db, &c.name) == key)
        .map(|c| c.name.clone())
        .ok_or_else(|| format!("{}.{old} was not found", target.table))?;
    let renamed = |name: &String| {
        if *name == stored {
            target.new_name.clone()
        } else {
            name.clone()
        }
    };
    let draft = TableDraft {
        schema: snapshot.schema.clone(),
        table: snapshot.table.clone(),
        columns: snapshot
            .columns
            .iter()
            .map(|c| {
                let mut def = c.clone();
                def.name = renamed(&c.name);
                DraftColumn {
                    origin: Some(c.name.clone()),
                    def,
                }
            })
            .collect(),
        primary_key: snapshot.primary_key.iter().map(renamed).collect(),
        pk_constraint_name: snapshot.pk_constraint_name.clone(),
        indexes: snapshot
            .indexes
            .iter()
            .map(|i| {
                let mut index = i.clone();
                index.columns = i.columns.iter().map(renamed).collect();
                index.include = i.include.iter().map(renamed).collect();
                index
            })
            .collect(),
        foreign_keys: snapshot
            .foreign_keys
            .iter()
            .map(|f| {
                let mut key = f.clone();
                key.columns = f.columns.iter().map(renamed).collect();
                key
            })
            .collect(),
        table_comment: snapshot.table_comment.clone(),
        column_comments: snapshot
            .column_comments
            .iter()
            .map(|(name, comment)| (renamed(name), comment.clone()))
            .collect(),
        source_ddl: snapshot.stored_table_ddl.clone(),
    };
    let set = ChangeSet {
        table: TableRef {
            schema: snapshot.schema.clone(),
            table: snapshot.table.clone(),
        },
        changes: vec![Change::RenameColumn {
            from: stored,
            to: target.new_name.clone(),
        }],
        manual_review: Vec::new(),
    };
    render(
        target.db,
        &snapshot,
        &draft,
        &set,
        &RenderOptions::default(),
    )
    .map_err(|e| e.message().to_string())
}

/// What the reader must know before running the script.
pub fn warnings(target: &Target, snapshot: Option<&TableSnapshot>) -> Vec<DisplayMessage> {
    let mut out = Vec::new();
    let kind = target.db.connection_kind();
    if kind == ConnectionKind::MySqlWire && target.column.is_none() {
        out.push(DisplayMessage::new(
            "services.refactor.warn_table_grants",
            "Permissions granted on this table by name are not moved to the new name. Grant them again.",
        ));
    }
    if let (Some(column), Some(snapshot)) = (&target.column, snapshot) {
        let blocked: Vec<String> = snapshot
            .check_constraints
            .iter()
            .filter(|c| !word_spans(&c.expression, column).is_empty())
            .map(|c| c.name.clone().unwrap_or_else(|| c.expression.clone()))
            .chain(
                snapshot
                    .column_extras
                    .iter()
                    .filter(|(_, e)| {
                        e.generated
                            .as_ref()
                            .is_some_and(|g| !word_spans(&g.expression, column).is_empty())
                    })
                    .map(|(name, _)| name.clone()),
            )
            .collect();
        if !blocked.is_empty() && matches!(kind, ConnectionKind::MySqlWire | ConnectionKind::Tds) {
            let names = blocked.join(", ");
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_blocked_by",
                    format!("The server refuses this rename while these use the column: {names}. Drop them first and add them back after."),
                )
                .with_arg("names", names),
            );
        }
    }
    out
}

/// The warning that comes with recreating one object.
fn object_warning(db: DatabaseType, object: &ObjectText) -> Option<DisplayMessage> {
    let name = object.label();
    let message = |key: &'static str, text: String| {
        Some(DisplayMessage::new(key, text).with_arg("name", name.clone()))
    };
    let view = matches!(object.kind, ObjectKind::View | ObjectKind::MaterializedView);
    if db.connection_kind() == ConnectionKind::Tds {
        return (!word_spans(&object.text, "SCHEMABINDING").is_empty())
            .then(|| {
                message(
                    "services.refactor.warn_schemabinding",
                    format!("{name} is bound to the table, so the server refuses the rename until SCHEMABINDING is removed from it."),
                )
            })
            .flatten();
    }
    if db.connection_kind() == ConnectionKind::PostgresWire {
        return None;
    }
    if db == DatabaseType::Snowflake {
        return message(
            "services.refactor.warn_copy_grants",
            format!(
                "Recreating {name} drops the permissions granted on it. Add COPY GRANTS or grant them again."
            ),
        );
    }
    if db.connection_kind() == ConnectionKind::MySqlWire
        && !view
        && object.kind != ObjectKind::Event
    {
        return message(
            "services.refactor.warn_routine_grants",
            format!("{name} is dropped and created again, so check the permissions granted on it."),
        );
    }
    if db.family() == Dialect::Oracle && view {
        return message(
            "services.refactor.warn_instead_of",
            format!("Replacing {name} drops its INSTEAD OF triggers. Create them again."),
        );
    }
    None
}

/// `ALTER` for a SQL Server module, under its real name: the stored text keeps
/// the old one after `sp_rename`, and without a schema it would mean an object
/// in the login's own. `None` when the header is not read with certainty.
fn altered(db: DatabaseType, object: &ObjectText, text: &str) -> Option<String> {
    let tokens = StrictLexer::tokenize(text, db.family());
    let words: Vec<&Token<'_>> = tokens.iter().filter(|t| !t.is_trivia()).collect();
    let is = |i: usize, word: &str| {
        words
            .get(i)
            .is_some_and(|t| t.text.eq_ignore_ascii_case(word))
    };
    if !is(0, "CREATE") {
        return None;
    }
    let either = is(1, "OR") && is(2, "ALTER");
    let kind = if either { 3 } else { 1 };
    if !["VIEW", "PROCEDURE", "PROC", "FUNCTION", "TRIGGER"]
        .iter()
        .any(|word| is(kind, word))
    {
        return None;
    }
    let name = |i: usize| words.get(i).copied().filter(|t| t.is_word());
    let dot = |i: usize| words.get(i).is_some_and(|t| t.kind == TokenKind::Dot);
    let mut stated = vec![name(kind + 1)?];
    if dot(kind + 2) {
        stated.push(name(kind + 3)?);
    }
    if dot(kind + 1 + stated.len() * 2 - 1) {
        return None;
    }
    let path = [object.schema.as_str(), object.name.as_str()];
    let own = path.iter().filter(|part| !part.is_empty());
    let (start, end) = (stated[0].span.start, stated[stated.len() - 1].span.end);
    let header = if stated.iter().map(|t| t.ident_text()).eq(own.copied()) {
        text[start..end].to_string()
    } else {
        quoted_path(db, &path)
    };
    let create = words[0].span;
    let verb = if either {
        &text[create.start..create.end]
    } else {
        "ALTER"
    };
    Some(format!(
        "{}{verb}{}{header}{}",
        &text[..create.start],
        &text[create.end..start],
        &text[end..]
    ))
}

/// Each statement with the end SQL*Plus needs: `/` after PL/SQL, `;` after the
/// rest. A trigger comes with an `ALTER TRIGGER`, a package with its body.
fn oracle_statements(text: &str) -> String {
    let mut out = String::new();
    for (statement, start, end) in split_script_spans(text) {
        let sql = text[start..end].trim_end();
        out.push_str(sql);
        if statement.plsql {
            out.push_str("\n/\n");
        } else if ends_with_line_comment(Dialect::Oracle, sql) {
            out.push_str("\n;\n");
        } else {
            out.push_str(";\n");
        }
    }
    out
}

/// Whether SQLLY puts these definitions together from the catalog. They can
/// lack options, comments, properties and default values, which replacing the
/// object would lose.
fn rebuilt(db: DatabaseType, kind: &ObjectKind) -> bool {
    match db.connection_kind() {
        ConnectionKind::BigQueryHttp | ConnectionKind::DatabricksHttp => true,
        // The server keeps the text of its views, not of its macros.
        ConnectionKind::DuckDbFile => {
            !matches!(kind, ObjectKind::View | ObjectKind::MaterializedView)
        }
        _ => false,
    }
}

/// Whether the text names the object with its schema. Without one it could be
/// made in another schema than the one it was read from.
fn names_its_schema(object: &ObjectText, tokens: &[Token<'_>], db: DatabaseType) -> bool {
    let needed = match db.connection_kind() {
        ConnectionKind::SnowflakeHttp | ConnectionKind::RedshiftWire => true,
        ConnectionKind::DuckDbFile => !object.schema.eq_ignore_ascii_case("main"),
        _ => false,
    };
    !needed
        || tokens
            .iter()
            .take_while(|t| t.kind != TokenKind::LParen && !t.text.eq_ignore_ascii_case("AS"))
            .any(|t| t.kind == TokenKind::Dot)
}

/// `text` turned into a statement that replaces the object, or `None` when it
/// has to be recreated by hand.
fn replacement(db: DatabaseType, object: &ObjectText, text: &str) -> Option<String> {
    if object.kind == ObjectKind::Synonym || rebuilt(db, &object.kind) {
        return None;
    }
    if db.connection_kind() == ConnectionKind::Tds {
        return altered(db, object, text);
    }
    let tokens = StrictLexer::tokenize(text, db.family());
    let mut words = tokens.iter().filter(|t| !t.is_trivia());
    let create = words.next()?;
    if !create.text.eq_ignore_ascii_case("CREATE") {
        return None;
    }
    let replaces = words.next()?.text.eq_ignore_ascii_case("OR");
    let head = &text[..create.span.start];
    let tail = &text[create.span.end..];
    if object.kind == ObjectKind::MaterializedView || !names_its_schema(object, &tokens, db) {
        return None;
    }
    if replaces {
        return Some(text.to_string());
    }
    let mysql = db.connection_kind() == ConnectionKind::MySqlWire;
    if mysql && object.kind == ObjectKind::Event {
        // Altered in place, so it is never missing.
        let alter = format!("{head}ALTER{tail}");
        return Some(script_definition(db, &object.kind, &alter));
    }
    if mysql && object.kind != ObjectKind::View {
        let word = match object.kind {
            ObjectKind::StoredProcedure => "PROCEDURE",
            ObjectKind::Trigger => "TRIGGER",
            _ => "FUNCTION",
        };
        return Some(format!(
            "DROP {word} IF EXISTS {};\n{}",
            quoted_path(db, &[&object.schema, &object.name]),
            script_definition(db, &object.kind, text)
        ));
    }
    Some(format!("{head}CREATE OR REPLACE{tail}"))
}

/// Everything the script is made of.
pub struct ScriptParts<'a> {
    pub target: &'a Target,
    /// The rename itself, as the shared renderers wrote it.
    pub rename: &'a str,
    /// Objects with the text they should have afterwards.
    pub objects: &'a [ObjectText],
    /// Objects that return `*` of the table and keep their text.
    pub refresh: &'a [ObjectText],
    pub carried: &'a [CarriedName],
    /// Warnings that apply to the rename as a whole.
    pub warnings: &'a [DisplayMessage],
    /// When the definitions were last read from the database.
    pub read_at: &'a str,
}

/// Whether readers use the names of the columns this object returns.
fn has_columns(kind: &ObjectKind) -> bool {
    matches!(kind, ObjectKind::View | ObjectKind::TableFunction)
}

/// The warning for an object that selects `*` and is altered for another
/// reason.
pub fn star_warning(object: &ObjectText) -> DisplayMessage {
    let name = object.label();
    DisplayMessage::new(
        "services.refactor.warn_star_view",
        format!("{name} selects *, so its own column gets the new name too. Check what reads the old name from it."),
    )
    .with_arg("name", name)
}

/// The warnings the script starts with, objects included.
pub fn script_warnings(parts: &ScriptParts<'_>) -> Vec<DisplayMessage> {
    let db = parts.target.db;
    let mut out = parts.warnings.to_vec();
    out.extend(parts.objects.iter().filter_map(|o| object_warning(db, o)));
    if db.connection_kind() == ConnectionKind::Tds {
        // Only a schema-bound view can have indexes.
        let bound = |o: &&ObjectText| {
            o.kind == ObjectKind::View && !word_spans(&o.text, "SCHEMABINDING").is_empty()
        };
        for object in parts.objects.iter().filter(bound) {
            let name = object.label();
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_view_indexes",
                    format!("Altering {name} drops every index on it. Script those indexes first and create them again."),
                )
                .with_arg("name", name),
            );
        }
        let trigger = |o: &&ObjectText| o.kind == ObjectKind::Trigger;
        for object in parts.objects.iter().filter(trigger) {
            let name = object.label();
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_trigger_order",
                    format!("If {name} is set to run first or last, altering it removes that. Set it again with sp_settriggerorder."),
                )
                .with_arg("name", name),
            );
        }
        for object in parts.refresh.iter().filter(|o| has_columns(&o.kind)) {
            let name = object.label();
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_star_kept",
                    format!("{name} selects *. Refreshing it would rename its own column and break what reads the old name from it, so that statement is in the script as a comment."),
                )
                .with_arg("name", name),
            );
        }
    }
    for object in parts.objects {
        if rebuilt(db, &object.kind) {
            let name = object.label();
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_rebuilt",
                    format!("SQLLY put the definition of {name} together from the catalog, so options, comments and default values can be missing. Its new text is in the script as a comment. Make the change in your own source of it."),
                )
                .with_arg("name", name),
            );
        } else if replacement(db, object, &object.text).is_none() {
            out.push(
                DisplayMessage::new(
                    "services.refactor.warn_by_hand",
                    format!(
                        "{} cannot be replaced in place. Its new text is in the script as a comment.",
                        object.label()
                    ),
                )
                .with_arg("name", object.label()),
            );
        }
    }
    out
}

pub fn build_script(parts: &ScriptParts<'_>) -> String {
    let target = parts.target;
    let db = target.db;
    let mut path = vec![target.schema.as_str(), target.table.as_str()];
    path.extend(target.column.as_deref());
    path.retain(|p| !p.is_empty());
    let mut out = format!(
        "-- Rename {} to {}\n-- Definitions read {}\n-- Review every statement, then run it yourself. Take a backup first.\n",
        comment_safe(&path.join(".")),
        comment_safe(&target.new_name),
        comment_safe(parts.read_at)
    );
    for warning in script_warnings(parts) {
        out.push_str(&format!("-- WARNING: {}\n", comment_safe(&warning)));
    }
    out.push('\n');
    out.push_str(parts.rename.trim());
    out.push('\n');
    write_separator(&mut out, db);

    for name in parts.carried {
        if let Some(sql) = &name.sql {
            out.push_str(sql);
            out.push('\n');
            write_separator(&mut out, db);
        }
    }
    let tds = db.connection_kind() == ConnectionKind::Tds;
    let settings = |out: &mut String, names: &[&str], value: &str| {
        for name in names {
            out.push_str(&format!("SET {name} {value};\n"));
        }
        write_separator(out, db);
    };
    if tds && !parts.objects.is_empty() {
        // Some clients, sqlcmd among them, start with one of these off.
        settings(&mut out, &["QUOTED_IDENTIFIER", "ANSI_NULLS"], "ON");
    }
    for object in ordered(parts.objects) {
        match replacement(db, object, &object.text) {
            Some(sql) if db.family() == Dialect::Oracle => {
                out.push_str(&oracle_statements(&sql));
                write_separator(&mut out, db);
            }
            Some(sql) => {
                // Each in its own batch: the settings count from the next one.
                if !object.off.is_empty() {
                    settings(&mut out, &object.off, "OFF");
                }
                out.push_str(sql.trim_end());
                out.push('\n');
                write_separator(&mut out, db);
                if !object.off.is_empty() {
                    settings(&mut out, &object.off, "ON");
                }
            }
            None => {
                out.push_str(&format!(
                    "-- Recreate {} by hand:\n",
                    comment_safe(&object.label())
                ));
                for name in &object.off {
                    out.push_str(&format!("-- SET {name} OFF;\n"));
                }
                for line in object.text.lines() {
                    out.push_str(&format!("-- {}\n", comment_safe(line)));
                }
                out.push('\n');
            }
        }
    }
    if tds {
        for object in parts.refresh {
            let name = quoted_path(db, &[&object.schema, &object.name]).replace('\'', "''");
            let procedure = if object.kind == ObjectKind::View {
                "sp_refreshview"
            } else {
                "sp_refreshsqlmodule"
            };
            let sql = format!("EXEC {procedure} N'{name}';");
            if has_columns(&object.kind) {
                // It works without: the columns are bound by position.
                let label = comment_safe(&object.label());
                out.push_str(&format!(
                    "-- This gives the column of {label} the new name too. Run it once nothing reads the old one:\n-- {}\n\n",
                    comment_safe(&sql)
                ));
                continue;
            }
            out.push_str(&sql);
            out.push('\n');
            write_separator(&mut out, db);
        }
    }
    out
}

/// Objects in an order where each comes after the ones it reads.
fn ordered(objects: &[ObjectText]) -> Vec<&ObjectText> {
    let set: Vec<ScriptSetObject> = objects
        .iter()
        .map(|o| ScriptSetObject::new(o.schema.clone(), o.name.clone(), o.kind.clone()))
        .collect();
    let bodies: Vec<Option<&str>> = objects.iter().map(|o| Some(o.text.as_str())).collect();
    let deps = definition_dependencies(&set, &bodies);
    let (order, _) = order_for_create_with_deps(&set, &[], &deps);
    let place = |o: &ObjectText| {
        order
            .iter()
            .position(|s| s.schema == o.schema && s.name == o.name && s.kind == o.kind)
            .unwrap_or(usize::MAX)
    };
    let mut out: Vec<&ObjectText> = objects.iter().collect();
    out.sort_by_key(|o| place(o));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alter::{CheckConstraintDef, ColumnDef, IndexDef};

    fn target(db: DatabaseType, column: Option<&str>) -> Target {
        Target {
            db,
            database: "app".into(),
            schema: "sales".into(),
            table: "customers".into(),
            column: column.map(Into::into),
            new_name: "contact".into(),
        }
    }

    fn object(kind: ObjectKind, name: &str, text: &str) -> ObjectText {
        ObjectText {
            kind,
            schema: "sales".into(),
            name: name.into(),
            text: text.into(),
            off: Vec::new(),
        }
    }

    fn script(db: DatabaseType, objects: &[ObjectText], refresh: &[ObjectText]) -> String {
        let target = target(db, Some("email"));
        build_script(&ScriptParts {
            target: &target,
            rename: "RENAME IT;",
            objects,
            refresh,
            carried: &[],
            warnings: &[],
            read_at: "2027-01-02 03:04:05",
        })
    }

    #[test]
    fn sql_server_alters_so_permissions_stay_and_the_base_view_comes_first() {
        let outer = object(
            ObjectKind::View,
            "outer_v",
            "-- note\nCREATE VIEW sales.outer_v AS SELECT id FROM sales.inner_v",
        );
        let inner = object(
            ObjectKind::View,
            "inner_v",
            "CREATE VIEW sales.inner_v AS SELECT id FROM sales.customers",
        );
        let star = object(ObjectKind::View, "all_v", "");
        let routine = object(ObjectKind::StoredProcedure, "all_p", "");
        let sql = script(DatabaseType::SqlServer, &[outer, inner], &[star, routine]);
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        assert!(at("RENAME IT;") < at("ALTER VIEW sales.inner_v"));
        assert!(at("ALTER VIEW sales.inner_v") < at("ALTER VIEW sales.outer_v"));
        assert!(
            at("\nEXEC sp_refreshsqlmodule N'[sales].[all_p]'") > at("ALTER VIEW sales.outer_v")
        );
        assert!(!sql.contains("CREATE VIEW"));
        // Refreshed, it would lose the name its readers use.
        assert!(sql.contains("\n-- EXEC sp_refreshview N'[sales].[all_v]';"));
        assert!(!sql.contains("\nEXEC sp_refreshview"));
        assert!(sql.contains("-- WARNING: sales.all_v selects *"));
    }

    #[test]
    fn sql_server_alters_the_object_that_was_read_whatever_its_text_calls_it() {
        for (text, wanted) in [
            (
                "CREATE  VIEW /* v */ v2 -- CREATE\r\nAS SELECT 1 AS v2",
                "ALTER  VIEW /* v */ [sales].[v] -- CREATE\r\nAS SELECT 1 AS v2\nGO",
            ),
            (
                "create or alter proc [dbo].[old name] as select 1",
                "create or alter proc [sales].[v] as select 1\nGO",
            ),
            (
                "CREATE FUNCTION [Sales].v() RETURNS int AS BEGIN RETURN 1 END",
                "ALTER FUNCTION [sales].[v]() RETURNS int AS BEGIN RETURN 1 END\nGO",
            ),
            (
                "CREATE TRIGGER [sales] . \"v\" ON t AFTER INSERT AS SELECT 1",
                "ALTER TRIGGER [sales] . \"v\" ON t AFTER INSERT AS SELECT 1\nGO",
            ),
        ] {
            let sql = script(
                DatabaseType::SqlServer,
                &[object(ObjectKind::View, "v", text)],
                &[],
            );
            assert!(sql.contains(wanted), "{sql}");
        }
        for text in [
            "CREATE VIEW a.b.v AS SELECT 1 AS a",
            "CREATE VIEW {{name}} AS SELECT 1 AS a",
            "SELECT 1 AS a",
        ] {
            let sql = script(
                DatabaseType::SqlServer,
                &[object(ObjectKind::View, "v", text)],
                &[],
            );
            assert!(sql.contains("-- Recreate sales.v by hand:"), "{sql}");
            assert!(sql.contains("-- WARNING: sales.v cannot be replaced"));
        }
    }

    #[test]
    fn a_sql_server_object_keeps_its_settings_and_the_next_one_does_not_get_them() {
        let mut a = object(
            ObjectKind::StoredProcedure,
            "a",
            "CREATE PROC sales.a AS SELECT 1",
        );
        a.off = vec!["QUOTED_IDENTIFIER"];
        let b = object(
            ObjectKind::StoredProcedure,
            "b",
            "CREATE PROC sales.b AS SELECT 2",
        );
        let sql = script(DatabaseType::SqlServer, &[a, b], &[]);
        let batches: Vec<&str> = sql.split("\nGO\n").collect();
        assert_eq!(
            batches[1..],
            [
                "SET QUOTED_IDENTIFIER ON;\nSET ANSI_NULLS ON;",
                "SET QUOTED_IDENTIFIER OFF;",
                "ALTER PROC sales.a AS SELECT 1",
                "SET QUOTED_IDENTIFIER ON;",
                "ALTER PROC sales.b AS SELECT 2",
                "",
            ]
        );
    }

    #[test]
    fn every_oracle_statement_gets_the_end_it_needs() {
        let view = |text: &str| object(ObjectKind::View, "v", text);
        let create = r#"CREATE OR REPLACE FORCE EDITIONABLE VIEW "sales"."v" ("ID") AS select 1 as id from dual"#;
        let sql = script(DatabaseType::Oracle, &[view(create)], &[]);
        assert!(sql.contains(&format!("{create};\n")), "{sql}");
        let noted = format!("{create} -- all");
        let sql = script(DatabaseType::Oracle, &[view(&noted)], &[]);
        assert!(sql.contains(&format!("{noted}\n;\n")), "{sql}");
        let trigger = object(
            ObjectKind::Trigger,
            "t",
            "\n  CREATE OR REPLACE EDITIONABLE TRIGGER \"sales\".\"t\" before insert on x for each row\nbegin :new.a := 1; end;\nALTER TRIGGER \"sales\".\"t\" ENABLE",
        );
        let sql = script(DatabaseType::Oracle, &[trigger], &[]);
        assert!(
            sql.contains("end;\n/\nALTER TRIGGER \"sales\".\"t\" ENABLE;\n"),
            "{sql}"
        );
    }

    #[test]
    fn the_script_says_when_the_definitions_were_read() {
        let sql = script(DatabaseType::Postgres, &[], &[]);
        assert!(sql.contains("\n-- Definitions read 2027-01-02 03:04:05\n"));
    }

    #[test]
    fn schemabinding_is_a_warning_at_the_top() {
        let bound = object(
            ObjectKind::View,
            "v",
            "CREATE VIEW sales.v WITH SCHEMABINDING AS SELECT 1 AS a",
        );
        let sql = script(DatabaseType::SqlServer, &[bound], &[]);
        let warning = sql.find("-- WARNING: sales.v is bound").expect("warning");
        assert!(warning < sql.find("RENAME IT;").expect("rename"));
        assert!(sql.contains("-- WARNING: Altering sales.v drops every index"));
    }

    #[test]
    fn mysql_routines_are_dropped_and_created_with_a_delimiter() {
        let p = object(
            ObjectKind::StoredProcedure,
            "p",
            "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END;",
        );
        let sql = script(DatabaseType::MySql, &[p], &[]);
        assert!(sql.contains("DROP PROCEDURE IF EXISTS `sales`.`p`;\nDELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END$$\nDELIMITER ;"));
        assert!(sql.contains("check the permissions"));
    }

    #[test]
    fn a_mysql_delimiter_survives_the_body() {
        let p = object(
            ObjectKind::StoredProcedure,
            "p",
            "CREATE PROCEDURE p() SELECT '$$' -- note",
        );
        let sql = script(DatabaseType::MySql, &[p], &[]);
        assert!(sql.contains("-- note\n//\nDELIMITER ;"), "{sql}");
    }

    #[test]
    fn a_mysql_event_is_altered_and_a_synonym_is_left_to_the_reader() {
        let e = object(
            ObjectKind::Event,
            "e",
            "CREATE DEFINER=`a`@`b` EVENT `e` ON SCHEDULE EVERY 1 DAY DO DELETE FROM customers",
        );
        let sql = script(DatabaseType::MySql, &[e], &[]);
        assert!(sql.contains("\nALTER DEFINER=`a`@`b` EVENT `e`"), "{sql}");
        assert!(!sql.contains("DROP EVENT"));
        let s = object(
            ObjectKind::Synonym,
            "s",
            "CREATE SYNONYM [sales].[s] FOR [sales].[contact];",
        );
        let sql = script(DatabaseType::SqlServer, &[s], &[]);
        assert!(sql.contains("-- CREATE SYNONYM"));
        assert!(!sql.contains("\nCREATE SYNONYM") && !sql.contains("ALTER SYNONYM"));
    }

    #[test]
    fn what_cannot_be_replaced_is_a_comment_line_by_line() {
        let v = object(
            ObjectKind::MaterializedView,
            "m",
            "CREATE MATERIALIZED VIEW m AS\nSELECT 1; DROP TABLE x",
        );
        let sql = script(DatabaseType::ClickHouse, &[v], &[]);
        assert!(sql.contains("-- SELECT 1; DROP TABLE x"));
        assert!(!sql.contains("\nSELECT 1"));
    }

    #[test]
    fn a_definition_put_together_by_sqlly_is_never_run() {
        let text = "CREATE OR REPLACE FUNCTION sales.f(x INT) RETURNS INT RETURN x";
        for (db, kind, by_hand) in [
            (DatabaseType::BigQuery, ObjectKind::View, true),
            (DatabaseType::Databricks, ObjectKind::View, true),
            (DatabaseType::Databricks, ObjectKind::ScalarFunction, true),
            (DatabaseType::DuckDb, ObjectKind::ScalarFunction, true),
            (DatabaseType::DuckDb, ObjectKind::TableFunction, true),
            (DatabaseType::DuckDb, ObjectKind::View, false),
            (DatabaseType::Snowflake, ObjectKind::ScalarFunction, false),
            (DatabaseType::ClickHouse, ObjectKind::View, false),
        ] {
            let sql = script(db, &[object(kind, "f", text)], &[]);
            assert_eq!(sql.contains(&format!("\n{text}")), !by_hand, "{sql}");
            assert_eq!(sql.contains(&format!("\n-- {text}")), by_hand, "{sql}");
            assert_eq!(sql.contains("together from the catalog"), by_hand);
        }
    }

    #[test]
    fn a_text_without_its_schema_is_not_run_where_that_could_be_another() {
        let view = |schema: &str| ObjectText {
            schema: schema.into(),
            ..object(
                ObjectKind::View,
                "v",
                "CREATE VIEW v AS SELECT t.a FROM s.t",
            )
        };
        for (db, schema, runs) in [
            (DatabaseType::Snowflake, "PUBLIC", false),
            (DatabaseType::Redshift, "public", false),
            (DatabaseType::DuckDb, "raw", false),
            (DatabaseType::DuckDb, "main", true),
        ] {
            let sql = script(db, &[view(schema)], &[]);
            assert_eq!(sql.contains("\nCREATE OR REPLACE VIEW v"), runs, "{sql}");
        }
    }

    #[test]
    fn an_altered_trigger_may_lose_its_place() {
        let text = "CREATE TRIGGER sales.t ON sales.customers AFTER INSERT AS SELECT 1";
        let trigger = object(ObjectKind::Trigger, "t", text);
        let sql = script(DatabaseType::SqlServer, &[trigger], &[]);
        assert!(sql.contains("-- WARNING: If sales.t is set to run first or last"));
    }

    #[test]
    fn a_new_name_with_a_line_break_stays_in_the_comment() {
        let mut target = target(DatabaseType::Postgres, None);
        target.new_name = "x\nDROP TABLE y".into();
        let sql = build_script(&ScriptParts {
            target: &target,
            rename: "SELECT 1;",
            objects: &[],
            refresh: &[],
            carried: &[],
            warnings: &[],
            read_at: "2027-01-02 03:04:05",
        });
        assert!(!sql.contains("\nDROP TABLE"));
    }

    fn snapshot() -> TableSnapshot {
        let column = |name: &str| ColumnDef {
            name: name.into(),
            data_type: "text".into(),
            nullable: true,
            identity: false,
            default: None,
            default_constraint_name: None,
        };
        TableSnapshot {
            schema: Some("sales".into()),
            table: "customers".into(),
            columns: vec![column("id"), column("email")],
            pk_constraint_name: Some("customers_pkey".into()),
            indexes: vec![index("customers_pkey"), index("ix_customers_Email")],
            check_constraints: vec![CheckConstraintDef {
                name: Some("ck_mail".into()),
                expression: "(email like '%@%')".into(),
            }],
            ..TableSnapshot::default()
        }
    }

    fn index(name: &str) -> IndexDef {
        IndexDef {
            name: name.into(),
            columns: vec!["email".into()],
            unique: false,
            include: Vec::new(),
            filter: None,
            method: None,
            fillfactor: None,
        }
    }

    #[test]
    fn names_that_carry_the_column_are_offered_once() {
        let names = carried_names(&target(DatabaseType::Postgres, Some("email")), &snapshot());
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].new, "ix_customers_contact");
        assert_eq!(
            names[0].sql.as_deref(),
            Some(
                "ALTER INDEX \"sales\".\"ix_customers_Email\" RENAME TO \"ix_customers_contact\";"
            )
        );
        let table = carried_names(&target(DatabaseType::SqlServer, None), &snapshot());
        assert_eq!(table.len(), 2);
        assert!(table.iter().any(|n| !n.index && n.old == "customers_pkey"));
    }

    #[test]
    fn a_table_rename_quotes_the_new_name_the_way_the_engine_reads_it() {
        let sql = |db| table_rename_sql(&target(db, None));
        assert_eq!(
            sql(DatabaseType::ClickHouse).as_deref(),
            Some("RENAME TABLE `sales`.`customers` TO `sales`.`contact`;")
        );
        assert_eq!(
            sql(DatabaseType::Databricks).as_deref(),
            Some("ALTER TABLE `sales`.`customers` RENAME TO `sales`.`contact`;")
        );
        assert_eq!(
            sql(DatabaseType::Snowflake).as_deref(),
            Some("ALTER TABLE \"sales\".\"customers\" RENAME TO \"sales\".\"contact\";")
        );
        assert_eq!(
            sql(DatabaseType::BigQuery).as_deref(),
            Some("ALTER TABLE `sales`.`customers` RENAME TO `contact`;")
        );
        assert_eq!(sql(DatabaseType::Postgres), None);
    }

    #[test]
    fn a_column_rename_is_one_statement_and_a_missing_column_is_an_error() {
        let sql = column_rename_sql(&target(DatabaseType::Postgres, Some("email")), &snapshot())
            .expect("script");
        assert!(sql.sql.contains("RENAME COLUMN \"email\" TO \"contact\""));
        assert!(
            column_rename_sql(&target(DatabaseType::Postgres, Some("nope")), &snapshot()).is_err()
        );
    }

    #[test]
    fn a_check_blocks_the_rename_on_mysql_only_where_it_uses_the_column() {
        let messages = warnings(
            &target(DatabaseType::MySql, Some("email")),
            Some(&snapshot()),
        );
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("ck_mail"));
        assert!(warnings(&target(DatabaseType::MySql, Some("id")), Some(&snapshot())).is_empty());
    }
}
