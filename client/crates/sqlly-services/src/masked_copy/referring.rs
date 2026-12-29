//! Tables outside the plan with rows that refer to rows a copy replaces.
//!
//! Deleting a row can delete or change the rows that refer to it, also in
//! tables this login does not see. On MySQL and MariaDB a copy pauses the
//! foreign key checks, and such rows would stay and refer to nothing. A copy
//! only deletes and inserts: `ON UPDATE` never comes into it.

use std::collections::BTreeSet;

use sqlly_core::{CellValue, StudioError, StudioResult};

use super::engine::CopyEngine;
use super::messages::failure;
use super::rights::Rights;
use super::run::has_rows;
use super::schema::{DatabaseSchema, TableId, number, text};
use super::session::Session;

/// One table that refers to another; `None` for a name that cannot be read for
/// sure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Link {
    child: Option<TableId>,
    parent: Option<TableId>,
}

/// Stops when replacing the rows of `filled` could touch a table outside the
/// plan, or when nobody can tell.
pub(super) async fn check(
    target: &DatabaseSchema,
    planned: &[TableId],
    filled: &[TableId],
    session: &mut Session,
) -> StudioResult<()> {
    let mut links: BTreeSet<Link> = target
        .relationships
        .iter()
        .map(|relationship| Link {
            child: Some(relationship.child.clone()),
            parent: Some(relationship.parent.clone()),
        })
        .collect();
    let mut unsure = BTreeSet::new();
    match target.engine {
        CopyEngine::SqlServer if target.unknowns.hiding => {
            for id in filled {
                if refers_to(session, id).await? != Some(0) {
                    unsure.insert(id.to_string());
                }
            }
        }
        CopyEngine::MySql => match mysql_links(target, session).await? {
            (more, true) => links.extend(more),
            (more, false) => {
                links.extend(more);
                unsure.extend(filled.iter().map(ToString::to_string));
            }
        },
        CopyEngine::Postgres => links.extend(postgres_links(session).await?),
        // SQLite has no rights, and its foreign keys end at the file.
        CopyEngine::SqlServer | CopyEngine::Sqlite => {}
    }
    for (child, parents) in outside(&links, planned, filled) {
        let Some(child) = child else {
            unsure.extend(parents);
            continue;
        };
        if let Some(error) = unseen_rows(target, &child) {
            return Err(error);
        }
        match has_rows(session, &child).await {
            Ok(false) => {}
            Ok(true) => {
                return Err(failure(
                    "errors.target_referenced",
                    &[("table_name", &child.to_string())],
                ));
            }
            Err(StudioError::QueryCancelled) => return Err(StudioError::QueryCancelled),
            // No right to read it.
            Err(_) => unsure.extend(parents),
        }
    }
    if unsure.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = unsure.into_iter().collect();
    Err(failure(
        "errors.target_references_unseen",
        &[("table_names", &names.join(", "))],
    ))
}

/// The tables outside the plan that refer to a filled table, and which.
fn outside(
    links: &BTreeSet<Link>,
    planned: &[TableId],
    filled: &[TableId],
) -> Vec<(Option<TableId>, Vec<String>)> {
    links
        .iter()
        .filter(|link| !link.child.as_ref().is_some_and(|id| planned.contains(id)))
        .filter_map(|link| {
            let parents: Vec<String> = filled
                .iter()
                .filter(|id| link.parent.as_ref().is_none_or(|parent| parent == *id))
                .map(ToString::to_string)
                .collect();
            (!parents.is_empty()).then(|| (link.child.clone(), parents))
        })
        .collect()
}

/// Why this login may not see the rows of a table it knows.
fn unseen_rows(target: &DatabaseSchema, child: &TableId) -> Option<StudioError> {
    let table = target.tables.get(child)?;
    let name = child.to_string();
    if table.rows_hidden {
        return Some(failure(
            "errors.target_rows_hidden",
            &[("table_names", &name)],
        ));
    }
    table
        .row_policy
        .is_some()
        .then(|| failure("errors.target_policy_referenced", &[("table_name", &name)]))
}

/// SQL Server: 1 when a foreign key refers to the table, also one that this
/// login does not see and one in the table itself; 0 when none does.
async fn refers_to(session: &mut Session, id: &TableId) -> StudioResult<Option<i64>> {
    let engine = session.engine();
    let name = engine.literal(&CellValue::String(engine.table(id)));
    let rows = session
        .query(&format!(
            "SELECT OBJECTPROPERTY(OBJECT_ID({name}), 'TableHasForeignRef')"
        ))
        .await?;
    Ok(rows.first().and_then(|row| number(row.first())))
}

/// PostgreSQL shows every login all foreign keys. The schema leaves out those of
/// a single partition, and those to one: here a partition counts as its table.
async fn postgres_links(session: &mut Session) -> StudioResult<Vec<Link>> {
    const LINKS: &str = "WITH RECURSIVE up(part, whole) AS (SELECT oid, oid FROM pg_class WHERE relkind IN ('r', 'p') AND NOT relispartition \
UNION ALL SELECT i.inhrelid, up.whole FROM up JOIN pg_inherits i ON i.inhparent = up.part JOIN pg_class c ON c.oid = i.inhrelid AND c.relispartition) \
SELECT DISTINCT cn.nspname::text, c.relname::text, pn.nspname::text, p.relname::text FROM pg_constraint k \
JOIN up cu ON cu.part = k.conrelid JOIN up pu ON pu.part = k.confrelid \
JOIN pg_class c ON c.oid = cu.whole JOIN pg_namespace cn ON cn.oid = c.relnamespace \
JOIN pg_class p ON p.oid = pu.whole JOIN pg_namespace pn ON pn.oid = p.relnamespace WHERE k.contype = 'f'";
    let rows = session.query(LINKS).await?;
    Ok(rows
        .iter()
        .map(|row| Link {
            child: Some(TableId::new(text(row.first()), text(row.get(1)))),
            parent: Some(TableId::new(text(row.get(2)), text(row.get(3)))),
        })
        .collect())
}

/// MySQL and MariaDB: what refers to a table of the target, also from another
/// database, and whether that is everything in the target itself. A login sees
/// only the tables it has a right to. InnoDB's own list has all of them, for a
/// login with the `PROCESS` right.
async fn mysql_links(
    target: &DatabaseSchema,
    session: &mut Session,
) -> StudioResult<(Vec<Link>, bool)> {
    // MySQL 8 gives the names as they are. MariaDB and older versions give the
    // names of the files, which only the server can turn back.
    const PLAIN: &str = "SELECT FOR_NAME, REF_NAME FROM information_schema.INNODB_FOREIGN";
    const FILES: &str = "SELECT CONVERT(CONVERT(CAST(SUBSTRING_INDEX(FOR_NAME, '/', 1) AS BINARY) USING filename) USING utf8mb4), \
CONVERT(CONVERT(CAST(SUBSTRING_INDEX(FOR_NAME, '/', -1) AS BINARY) USING filename) USING utf8mb4), \
CONVERT(CONVERT(CAST(SUBSTRING_INDEX(REF_NAME, '/', 1) AS BINARY) USING filename) USING utf8mb4), \
CONVERT(CONVERT(CAST(SUBSTRING_INDEX(REF_NAME, '/', -1) AS BINARY) USING filename) USING utf8mb4), FOR_NAME, REF_NAME \
FROM information_schema.INNODB_SYS_FOREIGN";
    const SEEN: &str = "SELECT TABLE_SCHEMA, TABLE_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME \
FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA = DATABASE()";
    let rights = Rights::load(session).await?;
    let names = Names {
        target,
        rights: &rights,
    };
    let texts =
        |row: &[CellValue]| -> Vec<String> { row.iter().map(|value| text(Some(value))).collect() };
    if let Ok(rows) = session.query(PLAIN).await {
        let links = rows.iter().filter_map(|row| names.joined(&texts(row)));
        return Ok((links.collect(), true));
    }
    if let Ok(rows) = session.query(FILES).await {
        const WIDTH: &str = "SELECT CHARACTER_MAXIMUM_LENGTH FROM information_schema.COLUMNS \
WHERE TABLE_SCHEMA = 'information_schema' AND TABLE_NAME = 'INNODB_SYS_FOREIGN' AND COLUMN_NAME = 'REF_NAME'";
        let width = session.query(WIDTH).await.ok();
        let width = width.and_then(|rows| number(rows.first()?.first()));
        // As wide as MySQL 5.7 makes it.
        let width = width
            .and_then(|width| usize::try_from(width).ok())
            .unwrap_or(193);
        let links = rows
            .iter()
            .filter_map(|row| names.read_files(&texts(row), width));
        return Ok((links.collect(), true));
    }
    let rows = session.query(SEEN).await?;
    let links = rows.iter().map(|row| names.apart(&texts(row))).collect();
    Ok((links, rights.all_tables()))
}

/// Reads the names in MySQL's lists as tables. Those of the target have no
/// schema, as everywhere in a copy.
struct Names<'a> {
    target: &'a DatabaseSchema,
    rights: &'a Rights,
}

impl Names<'_> {
    fn same(&self, one: &str, other: &str) -> bool {
        self.rights.same(one, other)
    }

    fn table(&self, database: &str, name: &str) -> TableId {
        if !self.same(database, &self.rights.database) {
            return TableId::new(database, name);
        }
        let mut known = self.target.tables.keys();
        known
            .find(|id| self.same(&id.name, name))
            .cloned()
            .unwrap_or_else(|| TableId::new("", name))
    }

    fn apart(&self, row: &[String]) -> Link {
        Link {
            child: Some(self.table(&row[0], &row[1])),
            parent: Some(self.table(&row[2], &row[3])),
        }
    }

    /// `database/table`, twice, if the second is a table of the target. A slash
    /// can also be part of either name.
    fn joined(&self, row: &[String]) -> Option<Link> {
        let own = |name: &str| {
            let table = name.get(self.rights.database.len()..)?.strip_prefix('/')?;
            let database = &name[..self.rights.database.len()];
            self.same(database, &self.rights.database)
                .then(|| self.table(database, table))
        };
        let parent = own(&row[1])?;
        let child = match row[0].split_once('/') {
            Some((database, table)) if !table.contains('/') => Some(self.table(database, table)),
            // Certain when the target itself has that foreign key.
            _ => own(&row[0]).filter(|child| {
                let known = &mut self.target.relationships.iter();
                known.any(|link| link.child == *child && link.parent == parent)
            }),
        };
        Some(Link {
            child,
            parent: Some(parent),
        })
    }

    /// The four names the server turned back, then the two as it keeps them, in
    /// columns of `width` characters. `None` when it refers to another database.
    fn read_files(&self, row: &[String], width: usize) -> Option<Link> {
        // What it cannot turn back comes out empty or with a question mark,
        // which is `@003f` in the name of a file.
        let sure = |part: &str, file: &str| {
            !part.is_empty()
                && part.matches(['?', '\u{fffd}']).count()
                    <= file.to_lowercase().matches("@003f").count()
        };
        let table = |parts: &[String], file: &str| {
            let (database, name) = file.split_once('/')?;
            // One that fills the column may have been cut off.
            let whole = file.chars().count() < width && !name.contains('/');
            (whole && sure(&parts[0], database) && sure(&parts[1], name))
                .then(|| self.table(&parts[0], &parts[1]))
        };
        let parent = table(&row[2..4], &row[5]);
        if parent.is_none()
            && let Some((database, _)) = row[5].split_once('/')
            && sure(&row[2], database)
            && !self.same(&row[2], &self.rights.database)
        {
            return None;
        }
        Some(Link {
            child: table(&row[..2], &row[4]),
            parent,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::schema::{Relationship, Table, Unknowns};
    use super::*;

    fn id(name: &str) -> TableId {
        TableId::new("", name)
    }

    fn target(tables: &[&str], links: &[(&str, &str)]) -> DatabaseSchema {
        DatabaseSchema {
            engine: CopyEngine::MySql,
            tables: tables
                .iter()
                .map(|name| {
                    let table = Table {
                        id: id(name),
                        ..Table::default()
                    };
                    (id(name), table)
                })
                .collect(),
            relationships: links
                .iter()
                .map(|(child, parent)| Relationship {
                    name: "fk".into(),
                    child: id(child),
                    child_columns: vec!["parent".into()],
                    parent: id(parent),
                    parent_columns: vec!["id".into()],
                    enforced: true,
                    condition: None,
                    deferrable: false,
                    deferred: false,
                    enabled: true,
                    trusted: true,
                    restrict: false,
                })
                .collect(),
            functions: Default::default(),
            unknowns: Unknowns::default(),
            login: String::new(),
        }
    }

    fn rights(folds: bool) -> Rights {
        Rights::none("dev", folds)
    }

    fn names<'a>(target: &'a DatabaseSchema, rights: &'a Rights) -> Names<'a> {
        Names { target, rights }
    }

    fn row(texts: &[&str]) -> Vec<String> {
        texts.iter().map(ToString::to_string).collect()
    }

    fn link(child: Option<TableId>, parent: Option<TableId>) -> Link {
        Link { child, parent }
    }

    #[test]
    fn only_tables_outside_the_plan_that_refer_to_a_filled_one_count() {
        let [a, b, far] = [id("a"), id("b"), TableId::new("other", "a")];
        let links = [
            link(Some(b.clone()), Some(a.clone())),
            link(Some(far.clone()), Some(a.clone())),
            link(Some(far.clone()), Some(far.clone())),
        ]
        .into();
        let planned = [a.clone(), b.clone()];
        let found = outside(&links, &planned, &planned);
        assert_eq!(found, [(Some(far.clone()), vec!["a".to_string()])]);
        // Nothing is deleted from an empty table.
        assert!(outside(&links, &planned, std::slice::from_ref(&b)).is_empty());
        // Without its name, a table can be any.
        let links = [link(None, Some(a.clone())), link(Some(far.clone()), None)].into();
        let found = outside(&links, &planned, &planned);
        let both = vec!["a".to_string(), "b".to_string()];
        assert_eq!(found, [(None, vec!["a".to_string()]), (Some(far), both)]);
    }

    #[test]
    fn rows_a_policy_can_hide_stop_a_replacement() {
        let mut target = target(&["child"], &[]);
        let why = |target: &DatabaseSchema| match unseen_rows(target, &id("child"))? {
            StudioError::QueryExecutionMessage(message) => {
                assert!(message.fallback().contains("child"));
                message.key().map(ToString::to_string)
            }
            error => panic!("{error}"),
        };
        assert_eq!(why(&target), None);
        let table = target.tables.get_mut(&id("child")).expect("child");
        table.row_policy = Some("own".into());
        assert!(why(&target).is_some_and(|key| key.ends_with(".target_policy_referenced")));
        let table = target.tables.get_mut(&id("child")).expect("child");
        table.rows_hidden = true;
        assert!(why(&target).is_some_and(|key| key.ends_with(".target_rows_hidden")));
    }

    #[test]
    fn names_with_a_slash_are_read_only_when_they_are_certain() {
        let target = target(&["people", "a/b"], &[("a/b", "people")]);
        let rights = rights(false);
        let names = names(&target, &rights);
        let people = Some(id("people"));
        for (child, wanted) in [
            ("dev/extra", Some(id("extra"))),
            ("Dev/extra", Some(TableId::new("Dev", "extra"))),
            ("other/kid", Some(TableId::new("other", "kid"))),
            ("dev/a/b", Some(id("a/b"))),
            ("dev/c/d", None),
            ("other/c/d", None),
        ] {
            assert_eq!(
                names.joined(&row(&[child, "dev/people"])),
                Some(link(wanted, people.clone())),
                "{child}"
            );
        }
        for parent in ["other/people", "Dev/people", "developer/people", "de"] {
            assert_eq!(names.joined(&row(&["dev/extra", parent])), None);
        }
        let parent = names.joined(&row(&["dev/extra", "dev/a/b"]));
        assert_eq!(parent, Some(link(Some(id("extra")), Some(id("a/b")))));
    }

    #[test]
    fn a_server_that_folds_names_finds_them_in_any_case() {
        let target = target(&["People", "Extra"], &[]);
        let found = names(&target, &rights(true)).joined(&row(&["DEV/extra", "Dev/people"]));
        assert_eq!(found, Some(link(Some(id("Extra")), Some(id("People")))));
        let found = names(&target, &rights(false)).joined(&row(&["dev/extra", "dev/people"]));
        assert_eq!(found, Some(link(Some(id("extra")), Some(id("people")))));
    }

    #[test]
    fn a_name_the_server_could_not_turn_back_is_unknown() {
        let target = target(&["people"], &[]);
        let rights = rights(false);
        let names = names(&target, &rights);
        let read = |parts: [&str; 6]| names.read_files(&row(&parts), 30);
        let people = Some(id("people"));
        assert_eq!(
            read([
                "other",
                "k d",
                "dev",
                "people",
                "other/k@0020d",
                "dev/people"
            ]),
            Some(link(Some(TableId::new("other", "k d")), people.clone()))
        );
        assert_eq!(
            read(["dev", "why?", "dev", "people", "dev/why@003f", "dev/people"]),
            Some(link(Some(id("why?")), people.clone()))
        );
        assert_eq!(
            read(["dev", "k?", "dev", "people", "dev/k@zz", "dev/people"]),
            Some(link(None, people.clone()))
        );
        assert_eq!(
            read(["dev", "kid", "dev", "", "dev/kid", "dev/@zz"]),
            Some(link(Some(id("kid")), None))
        );
        // The width of the column, so it may have been cut off.
        let long = "k".repeat(26);
        let file = format!("dev/{long}");
        assert_eq!(
            read(["dev", &long, "dev", "people", &file, "dev/people"]),
            Some(link(None, people.clone()))
        );
        assert_eq!(
            read(["dev", "kid", "dev", &long, "dev/kid", &file]),
            Some(link(Some(id("kid")), None))
        );
        // Of another database, whatever the rest of its name is.
        let file = format!("far/{long}");
        assert_eq!(read(["dev", "kid", "far", &long, "dev/kid", &file]), None);
    }
}
