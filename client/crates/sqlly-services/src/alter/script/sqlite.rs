//! SQLite ALTER and table-rebuild script generation.
//!
//! SQLite changes a type, a key or a default only by writing the table anew.
//! That happens only for a table whose stored text [`sqlite_table`] accounts
//! for in full; any other table is refused with what would be lost.
//!
//! When `foreign_key_check` runs twice (step 1b and step 10), compare the
//! result grids in the editor — new violation rows after the rebuild were
//! caused by this change; pre-existing violations appear in both outputs.

use sqlly_lang::sqlmodel::DatabaseType;

use crate::admin::schema_plan::comment_block;
use crate::alter::diff::{Change, ChangeSet};
use crate::alter::script::sqlite_table::{self, StoredColumn, default_sql};
use crate::alter::script::{
    AlterError, AlterScript, RenderOptions, header, qualified_table, render_comment_changes,
};
use crate::alter::snapshot::{ForeignKeyDef, IndexDef, TableDraft, TableSnapshot};

pub fn render(
    db: DatabaseType,
    snapshot: &TableSnapshot,
    draft: &TableDraft,
    set: &ChangeSet,
    _opts: &RenderOptions,
) -> Result<AlterScript, AlterError> {
    // SQLite has no server-side comments; a staged description change (the
    // editor hides the field, so this is only a guard) fails honestly rather
    // than vanishing from the script.
    let _ = render_comment_changes(db, snapshot, set, draft)?;
    replaced_indexes_are_plain(snapshot, set)?;
    let set = &without_renamed_key(draft, set);
    if use_fast_path(set) {
        return Ok(render_fast_path(db, set));
    }
    render_rebuild(db, snapshot, draft, set)
}

/// SQLite follows a renamed column into the primary key too.
fn without_renamed_key(draft: &TableDraft, set: &ChangeSet) -> ChangeSet {
    let old_name = |name: &String| {
        let column = draft.columns.iter().find(|c| c.def.name == *name);
        column.and_then(|c| c.origin.clone())
    };
    let mut set = set.clone();
    set.changes.retain(|change| match change {
        Change::ReplacePrimaryKey { from, to, .. } => {
            to.iter().map(old_name).collect::<Option<Vec<_>>>().as_ref() != Some(from)
        }
        _ => true,
    });
    set
}

fn loses(table: &str, detail: &str) -> AlterError {
    AlterError::Localized(
        sqlly_core::DisplayMessage::new(
            "services.alter.errors.sqlite_rebuild_loses",
            format!(
                "SQLite has to write {table} anew for this change, and SQLly can't carry over: {detail}. No script was written. Write the change yourself, starting from the table's CREATE TABLE text."
            ),
        )
        .with_arg("table_name", table)
        .with_arg("detail", detail),
    )
}

fn unread(table: &str) -> AlterError {
    AlterError::Localized(
        sqlly_core::DisplayMessage::new(
            "services.alter.errors.sqlite_rebuild_unread",
            format!(
                "SQLite has to write {table} anew for this change, and SQLly couldn't read the table's CREATE TABLE text. No script was written. Open the editor again."
            ),
        )
        .with_arg("table_name", table),
    )
}

fn over_the_network(table: &str) -> AlterError {
    AlterError::Localized(
        sqlly_core::DisplayMessage::new(
            "services.alter.errors.sqlite_rebuild_remote",
            format!(
                "Changing a type, NULL, a default or a key means writing {table} anew. SQLly does that only for SQLite files, not for libSQL / Turso. No script was written. Adding, renaming and removing columns works here."
            ),
        )
        .with_arg("table_name", table),
    )
}

fn columns_first(table: &str) -> AlterError {
    AlterError::Localized(
        sqlly_core::DisplayMessage::new(
            "services.alter.errors.sqlite_rebuild_columns_first",
            format!(
                "SQLite has to write {table} anew for part of these changes. Renamed and removed columns need a script of their own first. No script was written. Undo the other changes, run the script for these columns, then open the editor again."
            ),
        )
        .with_arg("table_name", table),
    )
}

/// A changed index is written from its name and columns, so its stored text
/// may hold nothing else.
fn replaced_indexes_are_plain(snapshot: &TableSnapshot, set: &ChangeSet) -> Result<(), AlterError> {
    for change in &set.changes {
        if let Change::AddIndex(new) = change
            && snapshot.indexes.iter().any(|old| old.name == new.name)
            && !stored_index(snapshot, &new.name).is_some_and(sqlite_table::is_plain_index)
        {
            return Err(loses(&snapshot.table, &new.name));
        }
    }
    Ok(())
}

fn stored_index<'a>(snapshot: &'a TableSnapshot, name: &str) -> Option<&'a str> {
    snapshot
        .stored_index_ddl
        .iter()
        .map(String::as_str)
        .find(|ddl| sqlite_table::index_name(ddl).as_deref() == Some(name))
}

fn use_fast_path(set: &ChangeSet) -> bool {
    set.changes.iter().all(|c| match c {
        Change::AddColumn(col) => col.nullable || col.default.is_some(),
        Change::RenameColumn { .. } => true,
        Change::DropColumn { .. } => true,
        Change::DropIndex { .. } | Change::AddIndex(_) => true,
        _ => false,
    })
}

/// SQLite follows a renamed column into views, triggers and indexes itself,
/// and refuses to drop one that is still in use.
fn render_fast_path(db: DatabaseType, set: &ChangeSet) -> AlterScript {
    let table_q = qualified_table(db, set.table.schema.as_deref(), &set.table.table);
    let mut warnings = Vec::new();
    let mut body = String::from("BEGIN;\n");
    for c in &set.changes {
        match c {
            Change::AddColumn(col) => {
                let mut line = format!(
                    "ALTER TABLE {table_q} ADD COLUMN {} {}",
                    db.quote_identifier(&col.name),
                    col.data_type
                );
                if !col.nullable {
                    line.push_str(" NOT NULL");
                }
                if let Some(def) = &col.default {
                    line.push_str(&format!(" DEFAULT {}", default_sql(def)));
                }
                body.push_str(&format!("{line};\n"));
            }
            Change::RenameColumn { from, to } => {
                body.push_str(&format!(
                    "ALTER TABLE {table_q} RENAME COLUMN {} TO {};\n",
                    db.quote_identifier(from),
                    db.quote_identifier(to)
                ));
            }
            Change::DropColumn { name } => {
                body.push_str(&format!(
                    "ALTER TABLE {table_q} DROP COLUMN {};\n",
                    db.quote_identifier(name)
                ));
            }
            Change::DropIndex { name } => {
                body.push_str(&format!("DROP INDEX {};\n", db.quote_identifier(name)));
            }
            Change::AddIndex(idx) => {
                body.push_str(&render_create_index(db, &table_q, idx, &mut warnings));
            }
            _ => {}
        }
    }
    body.push_str("COMMIT;\n");
    AlterScript {
        sql: header(
            set.table.schema.as_deref(),
            &set.table.table,
            &warnings,
            &set.manual_review,
        ) + &body,
        warnings,
    }
}

fn render_rebuild(
    db: DatabaseType,
    snapshot: &TableSnapshot,
    draft: &TableDraft,
    set: &ChangeSet,
) -> Result<AlterScript, AlterError> {
    let table = &draft.table;
    // Dropping the table is safe only while the setting and the transaction
    // before it hold, which a server in between doesn't promise.
    if db != DatabaseType::Sqlite {
        return Err(over_the_network(table));
    }
    // Everything here is read from the main database.
    let in_main = draft
        .schema
        .as_deref()
        .is_none_or(|schema| schema.is_empty() || schema.eq_ignore_ascii_case("main"));
    if !in_main || *table != snapshot.table {
        return Err(unread(table));
    }
    // Indexes, triggers and views still use the old names.
    let moves_columns = set.changes.iter().any(|change| {
        matches!(
            change,
            Change::RenameColumn { .. } | Change::DropColumn { .. }
        )
    });
    if moves_columns {
        return Err(columns_first(table));
    }
    let ddl = snapshot
        .stored_table_ddl
        .as_deref()
        .ok_or_else(|| unread(table))?;
    let stored = sqlite_table::read(snapshot, ddl).map_err(|lost| loses(table, &lost))?;
    let indexes = render_indexes(db, snapshot, draft)?;

    let mut warnings = Vec::new();
    for col in &draft.columns {
        if col.origin.is_none() && !col.def.nullable && col.def.default.is_none() {
            warnings.push(format!(
                "Step 5 will fail for existing rows on column {}; add a default",
                col.def.name
            ));
        }
    }
    warnings.extend(indexes.warnings);

    let table_q = qualified_table(db, draft.schema.as_deref(), table);
    let new_name = format!("new_{table}");
    let new_q = qualified_table(db, draft.schema.as_deref(), &new_name);

    let checks_keys = snapshot.sqlite_foreign_keys_on;
    let restore = if checks_keys {
        "PRAGMA legacy_alter_table=OFF;\nPRAGMA foreign_keys=ON;\n"
    } else {
        "PRAGMA legacy_alter_table=OFF;\n"
    };
    let mut body = String::from(
        "-- Run this script whole, with a tool that stops at the first error. If you go on after the copy in Step 5 failed, Step 6 drops the table with its rows.\n-- After an error, run ROLLBACK and then the statements of Step 12. The table is then unchanged.\n",
    );
    body.push_str("-- Step 1: PRAGMA foreign_keys=OFF; so that DROP TABLE leaves the rows of other tables alone\nPRAGMA foreign_keys=OFF;\n");
    body.push_str(
        "-- Step 1a: views and triggers that use this table stay as they are\nPRAGMA legacy_alter_table=ON;\n",
    );
    if checks_keys {
        body.push_str(
            "-- Step 1b: baseline violations (compare with Step 10 output; new rows there are caused by this change)\nPRAGMA foreign_key_check;\n",
        );
    }
    body.push_str("-- Step 2: BEGIN TRANSACTION;\nBEGIN TRANSACTION;\n");

    body.push_str(&render_guard(db, snapshot, draft, ddl));

    body.push_str("-- Step 3: remember indexes/triggers:\n");
    for ddl in &snapshot.stored_index_ddl {
        body.push_str(&format!(
            "--   index DDL captured\n{}\n",
            comment_block(ddl)
        ));
    }
    for ddl in &snapshot.stored_trigger_ddl {
        body.push_str(&format!(
            "--   trigger DDL captured\n{}\n",
            comment_block(ddl)
        ));
    }

    body.push_str("-- Step 4: CREATE TABLE new_<t> (...);\n");
    body.push_str(&format!(
        "CREATE TABLE {new_q} (\n{}\n);\n",
        render_create_columns(db, snapshot, draft, &stored)
    ));

    body.push_str("-- Step 5: INSERT INTO new_<t> SELECT ... FROM <t>;\n");
    let (insert_cols, select_cols) = insert_mapping(draft, db);
    body.push_str(&format!(
        "INSERT INTO {new_q} ({insert_cols}) SELECT {select_cols} FROM {table_q};\n"
    ));

    body.push_str("-- Step 6: DROP TABLE <t>;\n");
    body.push_str(&format!("DROP TABLE {table_q};\n"));

    body.push_str("-- Step 7: ALTER TABLE new_<t> RENAME TO <t>;\n");
    body.push_str(&format!(
        "ALTER TABLE {new_q} RENAME TO {};\n",
        db.quote_identifier(table)
    ));

    body.push_str("-- Step 8: replay indexes and triggers;\n");
    body.push_str(&indexes.sql);
    for ddl in &snapshot.stored_trigger_ddl {
        push_statement(&mut body, ddl);
    }

    body.push_str("-- Step 9: views that use this table read the new one.\n");
    if checks_keys {
        body.push_str("-- Step 10: PRAGMA foreign_key_check;\nPRAGMA foreign_key_check;\n");
    }
    body.push_str("-- Step 11: COMMIT;\nCOMMIT;\n");
    body.push_str(&format!("-- Step 12: restore the settings;\n{restore}"));

    Ok(AlterScript {
        sql: header(
            set.table.schema.as_deref(),
            &set.table.table,
            &warnings,
            &set.manual_review,
        ) + &body,
        warnings,
    })
}

/// Stops the script, inside its transaction, when the table is no longer the
/// one it was written for. The old table is dropped later, so a column,
/// index or trigger added in between would be gone.
fn render_guard(
    db: DatabaseType,
    snapshot: &TableSnapshot,
    draft: &TableDraft,
    table_ddl: &str,
) -> String {
    let literal = |text: &str| format!("'{}'", text.replace('\r', "").replace('\'', "''"));
    let texts: Vec<String> = std::iter::once(table_ddl)
        .chain(
            snapshot
                .stored_index_ddl
                .iter()
                .map(|ddl| ddl.strip_suffix(';').unwrap_or(ddl)),
        )
        .chain(snapshot.stored_trigger_ddl.iter().map(String::as_str))
        .map(literal)
        .collect();
    let table = &draft.table;
    let unchanged = db.quote_identifier(&format!(
        "{table} has changed since this script was written. Open Edit Structure again"
    ));
    let mut sql = format!(
        "-- Step 2a: stop if the table, an index or a trigger has changed since this script was written\nCREATE TEMP TABLE sqlly_check (ok INTEGER CONSTRAINT {unchanged} CHECK (ok = 1));\nINSERT INTO temp.sqlly_check SELECT count(*) = {count} AND sum(replace(sql, char(13), '') IN ({texts})) = {count} FROM main.sqlite_master WHERE tbl_name = {name} COLLATE NOCASE AND sql IS NOT NULL;\nDROP TABLE temp.sqlly_check;\n",
        count = texts.len(),
        texts = texts.join(", "),
        name = literal(table),
    );
    if let Some(key) = new_row_id(snapshot, draft) {
        let no_null = db.quote_identifier(&format!(
            "{key} holds NULL, which an INTEGER PRIMARY KEY would replace with a number"
        ));
        sql.push_str(&format!(
            "-- Step 2b: stop if the new key holds NULL\nCREATE TEMP TABLE sqlly_check (ok INTEGER CONSTRAINT {no_null} CHECK (ok = 1));\nINSERT INTO temp.sqlly_check SELECT count(*) = 0 FROM {} WHERE {} IS NULL;\nDROP TABLE temp.sqlly_check;\n",
            qualified_table(db, draft.schema.as_deref(), table),
            db.quote_identifier(key),
        ));
    }
    sql
}

fn is_row_id(primary_key: &[String], name: &str, data_type: &str) -> bool {
    primary_key == [name] && data_type.trim().eq_ignore_ascii_case("INTEGER")
}

/// The live column that only this change makes the table's row id.
fn new_row_id<'a>(snapshot: &TableSnapshot, draft: &'a TableDraft) -> Option<&'a str> {
    let column = draft
        .columns
        .iter()
        .find(|c| is_row_id(&draft.primary_key, &c.def.name, &c.def.data_type))?;
    let origin = column.origin.as_deref()?;
    let live = snapshot.columns.iter().find(|c| c.name == origin)?;
    (!is_row_id(&snapshot.primary_key, &live.name, &live.data_type)).then_some(origin)
}

fn push_statement(sql: &mut String, ddl: &str) {
    sql.push_str(ddl);
    if !ddl.ends_with(';') {
        sql.push(';');
    }
    sql.push('\n');
}

struct Indexes {
    sql: String,
    warnings: Vec<String>,
}

/// The indexes the rebuilt table needs: untouched ones in their own words,
/// also those the editor doesn't list.
fn render_indexes(
    db: DatabaseType,
    snapshot: &TableSnapshot,
    draft: &TableDraft,
) -> Result<Indexes, AlterError> {
    let table_q = qualified_table(db, draft.schema.as_deref(), &draft.table);
    let mut sql = String::new();
    let mut warnings = Vec::new();
    for idx in &draft.indexes {
        if snapshot.indexes.contains(idx) {
            let ddl =
                stored_index(snapshot, &idx.name).ok_or_else(|| loses(&draft.table, &idx.name))?;
            push_statement(&mut sql, ddl);
        } else {
            sql.push_str(&render_create_index(db, &table_q, idx, &mut warnings));
        }
    }
    for ddl in &snapshot.stored_index_ddl {
        let name = sqlite_table::index_name(ddl).ok_or_else(|| loses(&draft.table, ddl))?;
        if !snapshot.indexes.iter().any(|idx| idx.name == name) {
            push_statement(&mut sql, ddl);
        }
    }
    Ok(Indexes { sql, warnings })
}

fn render_create_columns(
    db: DatabaseType,
    snapshot: &TableSnapshot,
    draft: &TableDraft,
    stored: &[StoredColumn],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let pk_cols = &draft.primary_key;
    let single_int_identity_pk = pk_cols.len() == 1
        && draft
            .columns
            .iter()
            .any(|c| c.def.name == pk_cols[0] && c.def.identity);

    for col in &draft.columns {
        // What wasn't edited keeps the words of the stored text.
        let before = col.origin.as_ref().and_then(|origin| {
            let live = snapshot.columns.iter().find(|c| c.name == *origin)?;
            let text = stored.iter().find(|c| c.name == *origin)?;
            Some((live, text))
        });
        let data_type = match before {
            Some((live, text)) if live.data_type == col.def.data_type => &text.data_type,
            _ => &col.def.data_type,
        };
        let not_null = match before {
            // INTEGER in a key reads as NOT NULL without the words, so they
            // are missing once its type or the key is another.
            Some((live, text)) if live.nullable == col.def.nullable => {
                let same_key = live.data_type == col.def.data_type
                    && snapshot.primary_key == draft.primary_key;
                text.not_null || (!live.nullable && !same_key)
            }
            _ => !col.def.nullable,
        };
        let default = match before {
            Some((live, text)) if live.default == col.def.default => text.default.clone(),
            _ => col.def.default.as_deref().map(default_sql),
        };
        let mut line = format!("    {}", db.quote_identifier(&col.def.name));
        if !data_type.is_empty() {
            line.push_str(&format!(" {data_type}"));
        }
        if not_null {
            line.push_str(" NOT NULL");
        }
        if let Some(default) = default {
            line.push_str(&format!(" DEFAULT {default}"));
        }
        if single_int_identity_pk && col.def.name == pk_cols[0] && col.def.identity {
            line.push_str(" PRIMARY KEY AUTOINCREMENT");
        }
        lines.push(line);
    }
    if !pk_cols.is_empty() && !single_int_identity_pk {
        let cols = pk_cols
            .iter()
            .map(|c| db.quote_identifier(c))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("    PRIMARY KEY ({cols})"));
    }
    for fk in &draft.foreign_keys {
        lines.push(format!("    {}", render_table_fk(db, fk)));
    }
    lines.join(",\n")
}

fn render_table_fk(db: DatabaseType, fk: &ForeignKeyDef) -> String {
    let cols = fk
        .columns
        .iter()
        .map(|c| db.quote_identifier(c))
        .collect::<Vec<_>>()
        .join(", ");
    // SQLite takes no schema here: the key stays in its own database.
    let mut sql = format!(
        "FOREIGN KEY ({cols}) REFERENCES {}",
        db.quote_identifier(&fk.ref_table)
    );
    let ref_cols = sqlite_table::named(&fk.ref_columns)
        .into_iter()
        .map(|c| db.quote_identifier(c))
        .collect::<Vec<_>>()
        .join(", ");
    if !ref_cols.is_empty() {
        sql.push_str(&format!(" ({ref_cols})"));
    }
    if let Some(action) = &fk.on_delete {
        sql.push_str(&format!(" ON DELETE {action}"));
    }
    if let Some(action) = &fk.on_update {
        sql.push_str(&format!(" ON UPDATE {action}"));
    }
    sql
}

fn insert_mapping(draft: &TableDraft, db: DatabaseType) -> (String, String) {
    let mut insert: Vec<String> = Vec::new();
    let mut select: Vec<String> = Vec::new();
    for col in &draft.columns {
        if let Some(origin) = &col.origin {
            insert.push(db.quote_identifier(&col.def.name));
            select.push(db.quote_identifier(origin));
        }
    }
    (insert.join(", "), select.join(", "))
}

fn render_create_index(
    db: DatabaseType,
    table_q: &str,
    idx: &IndexDef,
    warnings: &mut Vec<String>,
) -> String {
    let unique = if idx.unique { "UNIQUE " } else { "" };
    let cols = idx
        .columns
        .iter()
        .map(|c| db.quote_identifier(c))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!(
        "CREATE {unique}INDEX {} ON {table_q} ({cols})",
        db.quote_identifier(&idx.name),
        unique = unique,
        cols = cols
    );
    if let Some(filter) = &idx.filter {
        sql.push_str(&format!(" WHERE {filter}"));
    }
    if idx.method.is_some() {
        warnings.push(format!(
            "Index {}: method is not supported on SQLite; omitted",
            idx.name
        ));
    }
    if idx.fillfactor.is_some() {
        warnings.push(format!(
            "Index {}: fillfactor is not supported on SQLite; omitted",
            idx.name
        ));
    }
    if !idx.include.is_empty() {
        warnings.push(format!(
            "Index {}: INCLUDE is not supported on SQLite; omitted",
            idx.name
        ));
    }
    sql.push_str(";\n");
    sql
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alter::diff::diff;
    use crate::alter::snapshot::{ColumnDef, DraftColumn, TableDraft, TableSnapshot};

    fn snap() -> TableSnapshot {
        TableSnapshot {
            schema: None,
            table: "t".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                data_type: "INTEGER".into(),
                nullable: false,
                identity: false,
                default: None,
                default_constraint_name: None,
            }],
            primary_key: vec!["id".into()],
            pk_constraint_name: None,
            indexes: vec![],
            foreign_keys: vec![],
            stored_index_ddl: vec![],
            stored_trigger_ddl: vec![],
            sqlite_foreign_keys_on: true,
            referenced_by: vec![],
            dependent_views: vec![],
            table_comment: None,
            column_comments: Default::default(),
            stored_table_ddl: Some("CREATE TABLE t (id INTEGER NOT NULL PRIMARY KEY)".into()),
            ..Default::default()
        }
    }

    #[test]
    fn rebuild_step_markers_with_fks_on() {
        let snapshot = snap();
        let draft = TableDraft {
            schema: None,
            table: "t".into(),
            columns: vec![DraftColumn {
                origin: Some("id".into()),
                def: ColumnDef {
                    name: "id".into(),
                    data_type: "TEXT".into(),
                    nullable: false,
                    identity: false,
                    default: None,
                    default_constraint_name: None,
                },
            }],
            primary_key: vec!["id".into()],
            pk_constraint_name: None,
            indexes: vec![],
            foreign_keys: vec![],
            table_comment: None,
            column_comments: Default::default(),
            source_ddl: None,
        };
        let set = diff(&snapshot, &draft);
        let script = render(
            sqlly_lang::sqlmodel::DatabaseType::Sqlite,
            &snapshot,
            &draft,
            &set,
            &RenderOptions::default(),
        )
        .unwrap();
        let sql = script.sql;
        assert!(sql.contains("-- Step 1:"));
        assert!(sql.contains("-- Step 1b:"));
        assert!(sql.contains("-- Step 10:"));
        assert!(sql.contains("-- Step 12:"));
    }

    #[test]
    fn every_line_of_a_captured_trigger_is_a_comment() {
        for line_break in ["\r\n", "\r", "\n"] {
            let mut snapshot = snap();
            snapshot.stored_trigger_ddl = vec![
                [
                    "CREATE TRIGGER a AFTER INSERT ON t BEGIN",
                    "DELETE FROM b;",
                    "END",
                ]
                .join(line_break),
            ];
            snapshot.stored_index_ddl = vec![["CREATE INDEX i", "ON t (id)"].join(line_break)];
            let draft = TableDraft {
                schema: None,
                table: "t".into(),
                columns: vec![DraftColumn {
                    origin: Some("id".into()),
                    def: ColumnDef {
                        name: "id".into(),
                        data_type: "TEXT".into(),
                        nullable: false,
                        identity: false,
                        default: None,
                        default_constraint_name: None,
                    },
                }],
                primary_key: vec!["id".into()],
                pk_constraint_name: None,
                indexes: vec![],
                foreign_keys: vec![],
                table_comment: None,
                column_comments: Default::default(),
                source_ddl: None,
            };
            let set = diff(&snapshot, &draft);
            let script = render(
                sqlly_lang::sqlmodel::DatabaseType::Sqlite,
                &snapshot,
                &draft,
                &set,
                &RenderOptions::default(),
            )
            .unwrap();
            let sql = script.sql;
            let (_, rest) = sql.split_once("-- Step 3:").expect("step 3");
            let (captured, _) = rest.split_once("-- Step 4:").expect("step 4");
            assert!(captured.contains("DELETE FROM b;"), "{captured:?}");
            let mut lines = captured
                .split(['\r', '\n'])
                .skip(1)
                .filter(|line| !line.is_empty());
            assert!(lines.all(|line| line.starts_with("--")), "{captured:?}");
        }
    }

    #[test]
    fn dependent_view_with_spaced_column_names_is_left_alone() {
        // https://github.com/pawelsalawa/sqlitestudio/issues/5254
        let view_sql = "CREATE VIEW \"v\" AS SELECT id, [Product name], \"Unit price\" FROM t";
        let mut snapshot = snap();
        snapshot
            .dependent_views
            .push(crate::alter::snapshot::DependentView {
                schema: None,
                name: "v".into(),
                materialized: false,
                definition: Some(format!("{view_sql};")),
            });
        let draft = TableDraft {
            schema: None,
            table: "t".into(),
            columns: vec![DraftColumn {
                origin: Some("id".into()),
                def: ColumnDef {
                    name: "id".into(),
                    data_type: "TEXT".into(),
                    nullable: false,
                    identity: false,
                    default: None,
                    default_constraint_name: None,
                },
            }],
            primary_key: vec!["id".into()],
            pk_constraint_name: None,
            indexes: vec![],
            foreign_keys: vec![],
            table_comment: None,
            column_comments: Default::default(),
            source_ddl: None,
        };
        let set = diff(&snapshot, &draft);
        let script = render(
            sqlly_lang::sqlmodel::DatabaseType::Sqlite,
            &snapshot,
            &draft,
            &set,
            &RenderOptions::default(),
        )
        .unwrap();
        assert!(!script.sql.contains("VIEW"), "{}", script.sql);
    }

    #[test]
    fn rebuild_omits_fk_pragmas_when_off() {
        let mut snapshot = snap();
        snapshot.sqlite_foreign_keys_on = false;
        let draft = TableDraft {
            schema: None,
            table: "t".into(),
            columns: vec![DraftColumn {
                origin: Some("id".into()),
                def: ColumnDef {
                    name: "id".into(),
                    data_type: "TEXT".into(),
                    nullable: false,
                    identity: false,
                    default: None,
                    default_constraint_name: None,
                },
            }],
            primary_key: vec!["id".into()],
            pk_constraint_name: None,
            indexes: vec![],
            foreign_keys: vec![],
            table_comment: None,
            column_comments: Default::default(),
            source_ddl: None,
        };
        let set = diff(&snapshot, &draft);
        let script = render(
            sqlly_lang::sqlmodel::DatabaseType::Sqlite,
            &snapshot,
            &draft,
            &set,
            &RenderOptions::default(),
        )
        .unwrap();
        let sql = script.sql;
        // The connection that runs the script may have them on.
        assert!(sql.contains("PRAGMA foreign_keys=OFF"));
        assert!(!sql.contains("-- Step 1b:"));
        assert!(!sql.contains("-- Step 10:"));
        assert!(!sql.contains("PRAGMA foreign_keys=ON"));
    }
}
