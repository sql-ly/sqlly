//! What tables are made of: columns, keys, checks, indexes and triggers. The
//! source's list is compared with the copy, so that a part which the copy
//! lacks is reported instead of missed.

use std::sync::LazyLock;

use regex::Regex;
use sqlly_core::{CellValue, StudioResult};

use super::engine::CopyEngine;
use super::schema::{TableId, text};
use super::session::Session;
use super::write::{Written, kept_mode, without_comments};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    pub table: TableId,
    /// SQL's own word for it, such as `CHECK`.
    pub kind: String,
    pub name: String,
    pub definition: String,
    /// The server made the name up, so it can differ in the copy.
    pub generated: bool,
}

impl Part {
    /// Never the definition, which can hold values.
    pub fn label(&self) -> String {
        format!("{}: {} {}", self.table, self.kind, self.name)
    }

    fn is(&self, other: &Self) -> bool {
        self.table == other.table
            && self.kind == other.kind
            && (self.generated || other.generated || self.name == other.name)
            && self.definition == other.definition
    }

    /// A script says nothing under this name when it leaves the part out.
    /// Nullability and defaults have no name of their own.
    fn in_script(&self) -> bool {
        !matches!(self.kind.as_str(), "NOT NULL" | "DEFAULT" | "PARTITION BY")
    }
}

/// The source's parts that the copy lacks or has in another form.
pub(super) fn missing<'a>(source: &'a [Part], copy: &[Part]) -> Vec<&'a Part> {
    // Each part of the copy answers for one of the source only.
    let mut left: Vec<&Part> = copy.iter().collect();
    let mut out = Vec::new();
    for named in [true, false] {
        for part in source.iter().filter(|part| part.generated != named) {
            match left.iter().position(|other| part.is(other)) {
                Some(at) => {
                    left.swap_remove(at);
                }
                None => out.push(part),
            }
        }
    }
    out
}

/// Labels of the parts of `tables` that the copy lacks or has in another form.
pub async fn differences(
    source: &mut Session,
    copy: &mut Session,
    tables: &[TableId],
) -> StudioResult<Vec<String>> {
    let wanted = read_parts(source, tables).await?;
    let found = read_parts(copy, tables).await?;
    Ok(missing(&wanted, &found)
        .into_iter()
        .map(Part::label)
        .collect())
}

/// The source's parts that no statement about their table makes.
pub(super) fn unwritten<'a>(
    engine: CopyEngine,
    source: &'a [Part],
    statements: &[&String],
) -> Vec<&'a Part> {
    let written: Vec<Written> = statements
        .iter()
        .filter_map(|sql| Written::by(engine, sql))
        .collect();
    source
        .iter()
        .filter(|part| part.in_script())
        .filter(|part| {
            let name = part.name.to_lowercase();
            !written
                .iter()
                .any(|sql| sql.has(&part.kind, &part.table, &name))
        })
        .collect()
}

/// Everything the given tables are made of.
pub(super) async fn read_parts(
    session: &mut Session,
    tables: &[TableId],
) -> StudioResult<Vec<Part>> {
    let engine = session.engine();
    let mut parts = Vec::new();
    match engine {
        CopyEngine::SqlServer => parts.extend(rows(&session.query(&tds_parts()).await?)),
        CopyEngine::Postgres => parts.extend(rows(&session.query(PG_PARTS).await?)),
        CopyEngine::Sqlite => parts.extend(rows(&session.query(SQLITE_PARTS).await?)),
        CopyEngine::MySql => {
            for table in tables {
                let sql = format!("SHOW CREATE TABLE {}", engine.table(table));
                let found = session.query(&sql).await?;
                let created = text(found.first().and_then(|row| row.get(1)));
                parts.extend(mysql_parts(table, &created));
            }
            parts.extend(mysql_triggers(&session.query(MYSQL_TRIGGERS).await?));
        }
    }
    parts.retain(|part| tables.contains(&part.table));
    Ok(parts)
}

fn rows(rows: &[Vec<CellValue>]) -> Vec<Part> {
    rows.iter()
        .map(|row| Part {
            table: TableId::new(text(row.first()), text(row.get(1))),
            kind: text(row.get(2)),
            name: text(row.get(3)),
            generated: text(row.get(4)) == "1",
            definition: text(row.get(5)),
        })
        .collect()
}

/// With each trigger's mode as a copy keeps it, in an order of its own: two
/// versions can list the same mode differently.
fn mysql_triggers(found: &[Vec<CellValue>]) -> Vec<Part> {
    let mut parts = rows(found);
    for (part, row) in parts.iter_mut().zip(found) {
        let mode = kept_mode(&text(row.get(6)));
        let mut mode: Vec<&str> = mode.split(',').collect();
        mode.sort_unstable();
        part.definition = format!("{} {}", part.definition, mode.join(","));
    }
    parts
}

/// `SHOW CREATE TABLE` has one part on each line, on every version.
fn mysql_parts(table: &TableId, created: &str) -> Vec<Part> {
    static LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^\s+(?P<kind>PRIMARY\ KEY|(?:UNIQUE\ |FULLTEXT\ |SPATIAL\ )?KEY|CONSTRAINT)?\s*
            (?P<name>`(?:[^`]|``)*`)?",
        )
        .expect("built-in pattern")
    });
    static COUNTER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" AUTO_INCREMENT=\d+").expect("built-in pattern"));
    let created = without_comments(created);
    let mut out = Vec::new();
    for line in created.lines().skip(1) {
        let definition = line.trim().trim_end_matches(',');
        let part = |kind: &str, name: String, definition: String| Part {
            table: table.clone(),
            kind: kind.to_string(),
            name,
            definition,
            generated: false,
        };
        let Some(found) = LINE.captures(line).filter(|_| line.starts_with(' ')) else {
            out.push(part(
                "TABLE",
                table.name.clone(),
                COUNTER.replace(definition, "").into_owned(),
            ));
            continue;
        };
        let name = found
            .name("name")
            .map_or_else(|| "PRIMARY".to_string(), |name| unquoted(name.as_str()));
        let kind = match found.name("kind").map(|kind| kind.as_str()) {
            None => "COLUMN",
            Some("PRIMARY KEY") => "PRIMARY KEY",
            Some("UNIQUE KEY") => "UNIQUE",
            Some("CONSTRAINT") if definition.contains(" FOREIGN KEY (") => "FOREIGN KEY",
            Some("CONSTRAINT") => "CHECK",
            Some(_) => "INDEX",
        };
        out.push(part(kind, name, definition.to_string()));
    }
    out
}

fn unquoted(name: &str) -> String {
    name.trim_matches('`').replace("``", "`")
}

const MYSQL_TRIGGERS: &str = "SELECT '', EVENT_OBJECT_TABLE, 'TRIGGER', TRIGGER_NAME, 0, CONCAT(ACTION_TIMING, ' ', EVENT_MANIPULATION), SQL_MODE \
FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = DATABASE() ORDER BY 2, 4";

/// SQLite keeps the text of each statement, which holds everything, and a
/// table's name as each statement spelled it.
const SQLITE_PARTS: &str = "SELECT '', COALESCE((SELECT t.name FROM sqlite_master t WHERE t.type = 'table' AND t.name = m.tbl_name COLLATE NOCASE), m.tbl_name), \
upper(m.type), m.name, 0, m.sql FROM sqlite_master m \
WHERE m.sql IS NOT NULL AND m.type IN ('table', 'index', 'trigger') ORDER BY 2, 3, 4";

/// What a partition has from the partitioned table is not listed: it comes and
/// goes with that table's, under a name of the server's choice.
const PG_PARTS: &str = r"WITH t AS (SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c
 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
 WHERE c.relkind IN ('r', 'p') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'),
col AS (SELECT t.nspname, t.relname, a.*, pg_get_expr(d.adbin, d.adrelid) AS expr,
 (SELECT co.collname FROM pg_catalog.pg_collation co WHERE co.oid = a.attcollation) AS coll
 FROM t JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum)
SELECT nspname::text, relname::text, 'COLUMN', attname::text, 0,
 concat_ws(' ', format_type(atttypid, atttypmod), coll, attidentity) FROM col
UNION ALL SELECT nspname::text, relname::text, 'NOT NULL', attname::text, 0, '' FROM col WHERE attnotnull
UNION ALL SELECT nspname::text, relname::text, CASE WHEN attgenerated <> '' THEN 'COMPUTED' ELSE 'DEFAULT' END, attname::text, 0, expr
 FROM col WHERE expr IS NOT NULL
UNION ALL SELECT t.nspname::text, t.relname::text,
 CASE k.contype WHEN 'p' THEN 'PRIMARY KEY' WHEN 'u' THEN 'UNIQUE' WHEN 'c' THEN 'CHECK' WHEN 'x' THEN 'EXCLUDE' ELSE 'FOREIGN KEY' END,
 k.conname::text, (k.contype = 'p')::int, pg_get_constraintdef(k.oid)
 FROM t JOIN pg_catalog.pg_constraint k ON k.conrelid = t.oid WHERE k.contype IN ('p', 'u', 'c', 'x', 'f')
 AND (k.conparentid = 0 OR k.contype = 'p')
UNION ALL SELECT t.nspname::text, t.relname::text, 'INDEX', i.relname::text, 0, pg_get_indexdef(i.oid)
 FROM t JOIN pg_catalog.pg_index x ON x.indrelid = t.oid JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid
 WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits h WHERE h.inhrelid = i.oid)
 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = i.oid AND k.contype IN ('p', 'u', 'x'))
UNION ALL SELECT t.nspname::text, t.relname::text, 'TRIGGER', g.tgname::text, 0, concat(pg_get_triggerdef(g.oid), ' ', g.tgenabled)
 FROM t JOIN pg_catalog.pg_trigger g ON g.tgrelid = t.oid WHERE NOT g.tgisinternal AND g.tgparentid = 0
UNION ALL SELECT t.nspname::text, t.relname::text, 'PARTITION', p.relname::text, 0, pg_get_expr(c.relpartbound, c.oid)
 FROM t JOIN pg_catalog.pg_class c ON c.oid = t.oid AND c.relispartition JOIN pg_catalog.pg_inherits h ON h.inhrelid = c.oid
 JOIN pg_catalog.pg_class p ON p.oid = h.inhparent
UNION ALL SELECT t.nspname::text, t.relname::text, 'PARTITION BY', '', 0, pg_get_partkeydef(t.oid)
 FROM t JOIN pg_catalog.pg_class c ON c.oid = t.oid WHERE c.relkind = 'p'
ORDER BY 1, 2, 3, 4";

/// The columns of index `i`, in order.
pub(super) fn tds_index_columns(included: bool) -> String {
    format!(
        "STUFF((SELECT ', ' + QUOTENAME(ixc.name) + CASE WHEN ic.is_descending_key = 1 THEN ' DESC' ELSE '' END \
         FROM sys.index_columns ic JOIN sys.columns ixc ON ixc.object_id = ic.object_id AND ixc.column_id = ic.column_id \
         WHERE ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = {} \
         ORDER BY ic.key_ordinal, ic.index_column_id FOR XML PATH(''), TYPE).value('.', 'nvarchar(max)'), 1, 2, '')",
        u8::from(included)
    )
}

fn tds_parts() -> String {
    let select = |kind: &str, name: &str, generated: &str, definition: &str, from: &str| {
        format!(
            "SELECT s.name COLLATE DATABASE_DEFAULT AS s, t.name COLLATE DATABASE_DEFAULT AS t, \
             {kind} COLLATE DATABASE_DEFAULT AS kind, {name} COLLATE DATABASE_DEFAULT AS name, {generated} AS generated, \
             CAST({definition} AS nvarchar(max)) COLLATE DATABASE_DEFAULT AS definition \
             FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id {from}"
        )
    };
    let columns = "JOIN sys.columns c ON c.object_id = t.object_id";
    let on_off =
        |column: &str, word: &str| format!("CASE WHEN {column} = 1 THEN ' {word}' ELSE '' END");
    let links = |table: &str, column: &str| {
        format!(
            "STUFF((SELECT ', ' + QUOTENAME(kc.name) FROM sys.foreign_key_columns k JOIN sys.columns kc ON kc.object_id = k.{table} AND kc.column_id = k.{column} \
             WHERE k.constraint_object_id = f.object_id ORDER BY k.constraint_column_id FOR XML PATH(''), TYPE).value('.', 'nvarchar(max)'), 1, 2, '')"
        )
    };
    [
        select(
            "'COLUMN'",
            "c.name",
            "0",
            "CONCAT(COALESCE(TYPE_NAME(c.user_type_id), TYPE_NAME(c.system_type_id)), ' ', c.max_length, ' ', c.precision, ' ', c.scale, ' ', c.collation_name, ' ', c.is_identity)",
            &format!("{columns} WHERE c.is_computed = 0"),
        ),
        select(
            "'NOT NULL'",
            "c.name",
            "0",
            "''",
            &format!("{columns} WHERE c.is_computed = 0 AND c.is_nullable = 0"),
        ),
        select(
            "'COMPUTED'",
            "c.name",
            "0",
            &format!("CONCAT(c.definition, {})", on_off("c.is_persisted", "PERSISTED")),
            "JOIN sys.computed_columns c ON c.object_id = t.object_id",
        ),
        select(
            "'DEFAULT'",
            "c.name",
            "0",
            "d.definition",
            &format!("{columns} JOIN sys.default_constraints d ON d.object_id = c.default_object_id"),
        ),
        select(
            "CASE k.type WHEN 'PK' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END",
            "k.name",
            "CAST(k.is_system_named AS int)",
            &format!("CONCAT(i.type_desc, ' (', {}, ')')", tds_index_columns(false)),
            "JOIN sys.key_constraints k ON k.parent_object_id = t.object_id \
             JOIN sys.indexes i ON i.object_id = t.object_id AND i.index_id = k.unique_index_id",
        ),
        select(
            "'CHECK'",
            "k.name",
            "CAST(k.is_system_named AS int)",
            &format!(
                "CONCAT(k.definition, {}, {})",
                on_off("k.is_disabled", "DISABLED"),
                on_off("k.is_not_for_replication", "NOT FOR REPLICATION")
            ),
            "JOIN sys.check_constraints k ON k.parent_object_id = t.object_id",
        ),
        select(
            "'FOREIGN KEY'",
            "f.name",
            "CAST(f.is_system_named AS int)",
            &format!(
                "CONCAT('(', {}, ') ', OBJECT_SCHEMA_NAME(f.referenced_object_id), '.', OBJECT_NAME(f.referenced_object_id), ' (', {}, ') ', \
                 f.delete_referential_action_desc, ' ', f.update_referential_action_desc, {})",
                links("parent_object_id", "parent_column_id"),
                links("referenced_object_id", "referenced_column_id"),
                on_off("f.is_disabled", "DISABLED")
            ),
            "JOIN sys.foreign_keys f ON f.parent_object_id = t.object_id",
        ),
        select(
            "'INDEX'",
            "i.name",
            "0",
            &format!(
                "CONCAT(i.type_desc, {}, ' (', {}, ') (', {}, ') ', i.filter_definition, {})",
                on_off("i.is_unique", "UNIQUE"),
                tds_index_columns(false),
                tds_index_columns(true),
                on_off("i.is_disabled", "DISABLED")
            ),
            "JOIN sys.indexes i ON i.object_id = t.object_id \
             WHERE i.name IS NOT NULL AND i.is_primary_key = 0 AND i.is_unique_constraint = 0",
        ),
        select(
            "'TRIGGER'",
            "g.name",
            "0",
            on_off("g.is_disabled", "DISABLED").as_str(),
            "JOIN sys.triggers g ON g.parent_id = t.object_id",
        ),
    ]
    .join(" UNION ALL ")
        + " ORDER BY 1, 2, 3, 4"
}

/// `(schema, table, name, statement, statement that switches it off, order,
/// whether it waits for the rows, definition)` for the constraints the shared
/// scripter does not write, or not in full. Without a statement it is a
/// partition's share of a constraint.
///
/// On SQL Server a check waits when it calls a function, which can read a
/// table that is loaded later, or when the server does not trust it: then old
/// rows can break it.
pub(super) fn missing_constraints(engine: CopyEngine) -> Option<String> {
    match engine {
        CopyEngine::SqlServer => Some(format!(
            "SELECT s.name COLLATE DATABASE_DEFAULT, t.name COLLATE DATABASE_DEFAULT, k.name COLLATE DATABASE_DEFAULT, \
             'ALTER TABLE ' + QUOTENAME(s.name) + '.' + QUOTENAME(t.name) + ' ADD CONSTRAINT ' + QUOTENAME(k.name) + ' UNIQUE ' \
             + i.type_desc COLLATE DATABASE_DEFAULT + ' (' + {} + ')', NULL, 0, 0, NULL \
             FROM sys.key_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.indexes i ON i.object_id = t.object_id AND i.index_id = k.unique_index_id WHERE k.type = 'UQ' \
             UNION ALL \
             SELECT s.name COLLATE DATABASE_DEFAULT, t.name COLLATE DATABASE_DEFAULT, k.name COLLATE DATABASE_DEFAULT, \
             'ALTER TABLE ' + QUOTENAME(s.name) + '.' + QUOTENAME(t.name) + CASE WHEN k.is_disabled = 1 THEN ' WITH NOCHECK' ELSE '' END \
             + ' ADD CONSTRAINT ' + QUOTENAME(k.name) + ' CHECK ' + CASE WHEN k.is_not_for_replication = 1 THEN 'NOT FOR REPLICATION ' ELSE '' END \
             + k.definition COLLATE DATABASE_DEFAULT, \
             CASE WHEN k.is_disabled = 1 THEN 'ALTER TABLE ' + QUOTENAME(s.name) + '.' + QUOTENAME(t.name) + ' NOCHECK CONSTRAINT ' + QUOTENAME(k.name) END, 1, \
             CASE WHEN k.is_disabled = 0 AND (k.is_not_trusted = 1 OR EXISTS (SELECT 1 FROM sys.sql_expression_dependencies d \
             JOIN sys.objects o ON o.object_id = d.referenced_id AND o.type IN ('FN', 'FS', 'IF', 'TF', 'FT') WHERE d.referencing_id = k.object_id)) THEN 1 ELSE 0 END, \
             k.definition COLLATE DATABASE_DEFAULT \
             FROM sys.check_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
             ORDER BY 6, 1, 2, 3",
            tds_index_columns(false)
        )),
        CopyEngine::Postgres => Some(
            "SELECT n.nspname::text, c.relname::text, k.conname::text, \
             CASE WHEN k.conparentid = 0 THEN format('ALTER TABLE %I.%I ADD CONSTRAINT %I %s', n.nspname, c.relname, k.conname, pg_get_constraintdef(k.oid)) END, NULL::text, 0 \
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE k.contype IN ('u', 'x', 'f') AND (k.conparentid = 0 OR k.contype <> 'f') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' ORDER BY 1, 2, 3"
                .to_string(),
        ),
        CopyEngine::MySql | CopyEngine::Sqlite => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(kind: &str, name: &str, definition: &str, generated: bool) -> Part {
        Part {
            table: TableId::new("s", "t"),
            kind: kind.into(),
            name: name.into(),
            definition: definition.into(),
            generated,
        }
    }

    #[test]
    fn a_part_is_the_same_by_name_and_definition() {
        let source = [
            part("CHECK", "ck", "(a > 0)", false),
            part("UNIQUE", "UQ__1", "(a)", true),
            part("INDEX", "ix", "(b) WHERE b > 1", false),
        ];
        assert!(missing(&source, &source).is_empty());
        let copy = [
            part("CHECK", "ck", "(a > 1)", false),
            part("UNIQUE", "UQ__2", "(a)", false),
        ];
        let labels: Vec<String> = missing(&source, &copy).iter().map(|p| p.label()).collect();
        assert_eq!(labels, ["s.t: CHECK ck", "s.t: INDEX ix"]);
        // One part of the copy does not stand in for two.
        let twice = [source[1].clone(), source[1].clone()];
        assert_eq!(missing(&twice, &copy).len(), 1);
    }

    #[test]
    fn a_script_without_a_part_is_noticed_on_every_engine() {
        for (engine, quote) in [
            (CopyEngine::SqlServer, ["[", "]"]),
            (CopyEngine::Postgres, ["\"", "\""]),
            (CopyEngine::MySql, ["`", "`"]),
            (CopyEngine::Sqlite, ["\"", "\""]),
        ] {
            let q = |name: &str| format!("{}{name}{}", quote[0], quote[1]);
            let written = [
                format!("CREATE TABLE {} ({} int)", q("t"), q("a")),
                format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} UNIQUE ({})",
                    q("t"),
                    q("uq_ab"),
                    q("a")
                ),
                format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} UNIQUE ({})",
                    q("t"),
                    q("uq_a"),
                    q("a")
                ),
                format!("CREATE INDEX {} ON {} ({})", q("ix"), q("t"), q("a")),
                format!(
                    "CREATE TRIGGER {} ON {} AFTER INSERT AS SELECT 1",
                    q("tr"),
                    q("t")
                ),
            ];
            let source = [
                part("COLUMN", "a", "int", false),
                part("NOT NULL", "a", "", false),
                part("UNIQUE", "uq_ab", "", false),
                part("UNIQUE", "uq_a", "", false),
                part("INDEX", "ix", "", false),
                part("TRIGGER", "tr", "", false),
            ];
            let all: Vec<&String> = written.iter().collect();
            assert!(unwritten(engine, &source, &all).is_empty(), "{engine:?}");
            for (left_out, label) in [
                (2, "s.t: UNIQUE uq_a"),
                (3, "s.t: INDEX ix"),
                (4, "s.t: TRIGGER tr"),
            ] {
                let mut some = all.clone();
                some.remove(left_out);
                let labels: Vec<String> = unwritten(engine, &source, &some)
                    .iter()
                    .map(|p| p.label())
                    .collect();
                assert_eq!(labels, [label], "{engine:?}");
            }
        }
    }

    #[test]
    fn a_trigger_is_the_same_without_the_parts_a_copy_drops() {
        let trigger = |mode: &str| {
            let row = ["", "t", "TRIGGER", "tr", "0", "BEFORE INSERT", mode];
            mysql_triggers(&[row.map(|text| CellValue::String(text.into())).to_vec()])
        };
        let old = trigger("STRICT_TRANS_TABLES,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION");
        let new = trigger("NO_ENGINE_SUBSTITUTION,STRICT_TRANS_TABLES");
        assert!(missing(&old, &new).is_empty() && missing(&new, &old).is_empty());
        assert_eq!(missing(&old, &trigger("STRICT_TRANS_TABLES")).len(), 1);
        assert_eq!(missing(&trigger("ORACLE"), &trigger("")).len(), 1);
    }

    #[test]
    fn mysql_lines_become_parts() {
        let created = "CREATE TABLE `t` (\n  `a` int NOT NULL COMMENT 'x, KEY',\n  PRIMARY KEY (`a`),\n  UNIQUE KEY `u` (`a`),\n  KEY `k` (`a`),\n  CONSTRAINT `f` FOREIGN KEY (`a`) REFERENCES `p` (`a`),\n  CONSTRAINT `c` CHECK ((`a` > 0))\n) ENGINE=InnoDB AUTO_INCREMENT=9 DEFAULT CHARSET=utf8mb4";
        let labels: Vec<String> = mysql_parts(&TableId::new("", "t"), created)
            .iter()
            .map(|part| format!("{} {} {}", part.kind, part.name, part.definition))
            .collect();
        assert_eq!(labels[0], "COLUMN a `a` int NOT NULL");
        assert_eq!(labels[1], "PRIMARY KEY PRIMARY PRIMARY KEY (`a`)");
        assert!(labels[2].starts_with("UNIQUE u "));
        assert!(labels[3].starts_with("INDEX k "));
        assert!(labels[4].starts_with("FOREIGN KEY f "));
        assert!(labels[5].starts_with("CHECK c "));
        assert_eq!(labels[6], "TABLE t ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4");
    }
}
