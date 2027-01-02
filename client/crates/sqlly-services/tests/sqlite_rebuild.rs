//! The SQLite table rebuild, run on real files: the script has to leave
//! behind what it found, or there must be no script.

use rusqlite::Connection;
use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::alter::{
    DraftColumn, IndexDef, RenderOptions, TableDraft, TableSnapshot, diff, render,
};
use sqlly_services::{DefaultQueryExecutor, load_table_snapshot};

struct Shop {
    _dir: tempfile::TempDir,
    db: Connection,
    snapshot: TableSnapshot,
    draft: TableDraft,
}

async fn shop(setup: &str) -> Shop {
    let dir = tempfile::tempdir().expect("folder");
    let file = dir.path().join("shop.db");
    let db = Connection::open(&file).expect("open");
    db.execute_batch(setup).expect("setup");
    let mut profile = ConnectionProfile::sql_login(
        "shop",
        file.display().to_string(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    let snapshot = load_table_snapshot(&DefaultQueryExecutor::new(), &profile, "main", None, "t")
        .await
        .expect("snapshot");
    let draft = TableDraft {
        schema: snapshot.schema.clone(),
        table: snapshot.table.clone(),
        columns: snapshot
            .columns
            .iter()
            .map(|def| DraftColumn {
                origin: Some(def.name.clone()),
                def: def.clone(),
            })
            .collect(),
        primary_key: snapshot.primary_key.clone(),
        pk_constraint_name: None,
        indexes: snapshot.indexes.clone(),
        foreign_keys: snapshot.foreign_keys.clone(),
        table_comment: None,
        column_comments: Default::default(),
        source_ddl: snapshot.stored_table_ddl.clone(),
    };
    Shop {
        _dir: dir,
        db,
        snapshot,
        draft,
    }
}

impl Shop {
    fn retype(&mut self, column: &str, data_type: &str) {
        let column = self.draft.columns.iter_mut().find(|c| c.def.name == column);
        column.expect("column").def.data_type = data_type.into();
    }

    fn script(&self) -> Result<String, String> {
        self.script_for(DatabaseType::Sqlite)
    }

    fn script_for(&self, db: DatabaseType) -> Result<String, String> {
        let set = diff(&self.snapshot, &self.draft);
        assert!(!set.changes.is_empty(), "nothing to change");
        render(
            db,
            &self.snapshot,
            &self.draft,
            &set,
            &RenderOptions::default(),
        )
        .map(|script| script.sql)
        .map_err(|error| error.to_string())
    }

    fn run(&self) {
        let script = self.script().expect("script");
        self.db
            .execute_batch(&script)
            .unwrap_or_else(|error| panic!("{error}\n{script}"));
    }

    /// Every value of every row, as text.
    fn rows(&self, sql: &str) -> Vec<String> {
        let mut statement = self.db.prepare(sql).expect(sql);
        let width = statement.column_count();
        statement
            .query_map([], |row| {
                (0..width)
                    .map(|n| {
                        row.get_ref(n).map(|value| match value {
                            rusqlite::types::ValueRef::Text(text) => {
                                String::from_utf8_lossy(text).into_owned()
                            }
                            other => format!("{other:?}"),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(|cells| cells.join("|"))
            })
            .expect(sql)
            .collect::<Result<_, _>>()
            .expect(sql)
    }

    fn everything_but_the_table(&self) -> Vec<String> {
        self.rows(
            "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name <> 't' ORDER BY name",
        )
    }

    fn columns(&self) -> Vec<String> {
        self.rows("SELECT * FROM pragma_table_xinfo('t')")
    }
}

const CUSTOMERS: &str = "PRAGMA foreign_keys=ON;
CREATE TABLE region (id INTEGER PRIMARY KEY);
CREATE TABLE t (
  id INTEGER PRIMARY KEY,
  name varchar(60) NOT NULL,
  email varchar(80) DEFAULT 'none',
  score decimal(10, 2) NOT NULL DEFAULT -1,
  made text DEFAULT (lower('A') || 'b'),
  region_id int REFERENCES region (id) ON DELETE SET NULL ON UPDATE CASCADE,
  boss int REFERENCES t
);
CREATE TABLE child (id int, t_id int NOT NULL REFERENCES t (id) ON DELETE CASCADE);
CREATE TABLE audit (what text);
CREATE INDEX by_name ON t (name);
CREATE UNIQUE INDEX by_name_and_score ON t (name COLLATE NOCASE, score DESC) WHERE score > 0;
CREATE INDEX by_length ON t (length(name));
CREATE TRIGGER t_log AFTER UPDATE ON t BEGIN INSERT INTO audit VALUES ('t; ' || new.id); END;
CREATE TRIGGER audit_log AFTER INSERT ON audit WHEN new.what = 'x' BEGIN DELETE FROM t WHERE id = 99; END;
CREATE VIEW names AS SELECT id, name FROM t;
INSERT INTO region VALUES (1);
INSERT INTO t (id, name, region_id, boss) VALUES (1, 'a', 1, NULL), (7, 'b', NULL, 1);
INSERT INTO child VALUES (10, 1), (11, 7);";

#[tokio::test(flavor = "multi_thread")]
async fn a_rebuild_changes_the_one_column_and_nothing_else() {
    let mut shop = shop(CUSTOMERS).await;
    let rows = "SELECT * FROM t ORDER BY id";
    let (table, children, names, others, mut columns) = (
        shop.rows(rows),
        shop.rows("SELECT * FROM child"),
        shop.rows("SELECT * FROM names"),
        shop.everything_but_the_table(),
        shop.columns(),
    );
    let keys = "SELECT \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list('t') ORDER BY 2";
    let foreign_keys = shop.rows(keys);

    shop.retype("email", "text");
    shop.run();

    assert_eq!(shop.rows(rows), table);
    assert_eq!(shop.rows("SELECT * FROM child"), children);
    assert_eq!(shop.rows("SELECT * FROM names"), names);
    assert_eq!(shop.everything_but_the_table(), others);
    assert_eq!(shop.rows(keys), foreign_keys);
    let after = shop.columns();
    assert_ne!(after[2], columns[2]);
    assert!(after[2].to_lowercase().contains("text"), "{}", after[2]);
    columns[2] = after[2].clone();
    assert_eq!(after, columns);

    assert_eq!(shop.rows("PRAGMA foreign_key_check"), Vec::<String>::new());
    assert_eq!(shop.rows("PRAGMA foreign_keys"), ["Integer(1)"]);
    assert_eq!(shop.rows("PRAGMA legacy_alter_table"), ["Integer(0)"]);
    // The table still behaves: keys, NOT NULL, the row id and both triggers.
    for refused in [
        "INSERT INTO t (id, name) VALUES (20, NULL)",
        "INSERT INTO t (name, region_id) VALUES ('c', 5)",
        "INSERT INTO child VALUES (12, 999)",
    ] {
        assert!(shop.db.execute_batch(refused).is_err(), "{refused}");
    }
    shop.db
        .execute_batch("INSERT INTO t (name) VALUES ('c'); UPDATE t SET name = 'd' WHERE id = 8; INSERT INTO audit VALUES ('x'); DELETE FROM t WHERE id = 7;")
        .expect("still works");
    assert_eq!(shop.rows("SELECT id FROM child"), ["Integer(10)"]);
    assert_eq!(shop.rows("SELECT count(*) FROM audit"), ["Integer(2)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_keeps_its_not_null_and_its_key() {
    for table in [
        "a int NOT NULL, b text NOT NULL, PRIMARY KEY (b, a)",
        "a INTEGER, b INTEGER, c text NOT NULL, PRIMARY KEY (a, b)",
        "a text PRIMARY KEY, b text NOT NULL DEFAULT 'it''s, (b)'",
        "a, b NOT NULL DEFAULT CURRENT_TIMESTAMP",
        "\"a b\" int NOT NULL, [b] text, `c` int NOT NULL DEFAULT +1",
        "a double precision NOT NULL, b unsigned big int NULL DEFAULT NULL",
    ] {
        let mut shop = shop(&format!("CREATE TABLE t ({table})")).await;
        let mut before = shop.columns();
        let last = shop.draft.columns.len() - 1;
        shop.draft.columns[last].def.data_type = "blob".into();
        shop.run();
        let after = shop.columns();
        assert_ne!(after, before, "{table}");
        before[last] = after[last].clone();
        assert_eq!(after, before, "{table}");
        assert_eq!(
            shop.snapshot.columns[last].nullable,
            !after[last].contains("|Integer(1)|"),
            "{table}: {}",
            after[last]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_with_anything_more_gets_no_script() {
    for (table, lost) in [
        ("a int CHECK (a > 0), b text", "CHECK"),
        ("a int, b text, CHECK (a > 0)", "CHECK"),
        ("a int UNIQUE, b text", "UNIQUE"),
        ("a int, b text, UNIQUE (a, b)", "UNIQUE"),
        ("a text COLLATE NOCASE, b text", "COLLATE"),
        (
            "a int, b text, c int GENERATED ALWAYS AS (a + 1)",
            "GENERATED",
        ),
        ("a int, b text, c int AS (a + 1) STORED", "AS"),
        (
            "a INTEGER PRIMARY KEY AUTOINCREMENT, b text",
            "AUTOINCREMENT",
        ),
        ("a INTEGER PRIMARY KEY DESC, b text", "DESC"),
        ("a int NOT NULL ON CONFLICT IGNORE, b text", "ON"),
        ("a int PRIMARY KEY ON CONFLICT REPLACE, b text", "ON"),
        ("a int, b text, PRIMARY KEY (a DESC)", "PRIMARY KEY"),
        ("a int, b text, PRIMARY KEY (a) ON CONFLICT ABORT", "ON"),
        ("a int CONSTRAINT needed NOT NULL, b text", "CONSTRAINT"),
        (
            "a int, b text, CONSTRAINT key PRIMARY KEY (a)",
            "CONSTRAINT",
        ),
        (
            "a int REFERENCES r (id) DEFERRABLE INITIALLY DEFERRED, b text",
            "DEFERRABLE",
        ),
        ("a int REFERENCES r (id) MATCH FULL, b text", "MATCH"),
        ("a int, b text -- in euros\n", "comments"),
        ("a int /* cents */, b text", "comments"),
        ("a int PRIMARY KEY, b text) WITHOUT ROWID; --", "WITHOUT"),
        ("a int, b text) STRICT; --", "STRICT"),
    ] {
        let mut shop = shop(&format!(
            "CREATE TABLE r (id int PRIMARY KEY); CREATE TABLE t ({table})"
        ))
        .await;
        shop.retype("b", "blob");
        let refused = shop.script().expect_err(table);
        assert!(refused.contains(lost), "{table}: {refused}");
        assert!(!refused.contains('('), "{table}: {refused}");
        assert!(refused.contains("No script was written"), "{refused}");

        // Adding a column writes nothing anew and stays possible.
        shop.retype("b", &shop.snapshot.columns[1].data_type.clone());
        let mut added = shop.draft.columns[1].clone();
        added.origin = None;
        added.def.name = "extra".into();
        shop.draft.columns.push(added);
        shop.run();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_in_between_gets_only_the_plain_edits() {
    let mut shop = shop(CUSTOMERS).await;
    shop.retype("email", "text");
    let refused = shop.script_for(DatabaseType::LibSql).expect_err("rebuild");
    assert!(refused.contains("libSQL"), "{refused}");

    shop.draft.columns[2].def = shop.snapshot.columns[2].clone();
    shop.draft.columns[2].def.name = "mail".into();
    let script = shop.script_for(DatabaseType::LibSql).expect("rename");
    assert!(script.contains("RENAME COLUMN"), "{script}");
    assert!(!script.contains("DROP TABLE"), "{script}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_rebuild_leaves_the_table_as_it_was() {
    let mut shop = shop("CREATE TABLE t (a int, b text); INSERT INTO t VALUES (NULL, 'x')").await;
    let before = (shop.columns(), shop.rows("SELECT * FROM t"));
    shop.draft.columns[0].def.nullable = false;
    let script = shop.script().expect("script");
    assert!(shop.db.execute_batch(&script).is_err());
    shop.db.execute_batch("ROLLBACK").expect("rollback");
    assert_eq!((shop.columns(), shop.rows("SELECT * FROM t")), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_column_goes_alone_and_views_follow() {
    let mut shop = shop(CUSTOMERS).await;
    shop.draft.columns[1].def.name = "full name".into();
    shop.retype("email", "text");
    let refused = shop.script().expect_err("mixed");
    assert!(refused.contains("a script of their own"), "{refused}");

    shop.draft.columns[2].def = shop.snapshot.columns[2].clone();
    // The first column is the primary key.
    shop.draft.columns[0].def.name = "number".into();
    shop.draft.primary_key = vec!["number".into()];
    shop.run();
    assert_eq!(shop.rows("SELECT \"full name\" FROM t").len(), 2);
    assert_eq!(shop.rows("SELECT * FROM names").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_index_is_written_only_from_a_plain_one() {
    let mut shop = shop(CUSTOMERS).await;
    let change = |shop: &mut Shop, name: &str| {
        shop.draft.indexes.clone_from(&shop.snapshot.indexes);
        let index: &mut IndexDef = shop
            .draft
            .indexes
            .iter_mut()
            .find(|index| index.name == name)
            .expect("index");
        index.columns = vec!["email".into()];
    };
    change(&mut shop, "by_name_and_score");
    let refused = shop.script().expect_err("partial index");
    assert!(refused.contains("by_name_and_score"), "{refused}");

    change(&mut shop, "by_name");
    shop.retype("email", "text");
    shop.run();
    let all = shop.everything_but_the_table().join("\n");
    assert!(all.contains("(\"email\")"), "{all}");
    assert!(all.contains("WHERE score > 0"), "{all}");
    assert!(all.contains("length(name)"), "{all}");
}

const ITEMS: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a int, b text);
CREATE TABLE log (what text);
INSERT INTO t VALUES (1, 5, 'x');";

/// SQLite keeps the name as the trigger spells it and compares without case.
#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_and_an_index_that_spell_the_table_otherwise_stay() {
    let mut shop = shop(&format!(
        "{ITEMS} CREATE TRIGGER logged AFTER INSERT ON T BEGIN INSERT INTO log VALUES (new.b); END;
         CREATE INDEX by_a ON T (a);"
    ))
    .await;
    let before = shop.everything_but_the_table();
    shop.retype("a", "text");
    shop.run();
    let after = shop.everything_but_the_table();
    for name in ["logged", "by_a"] {
        assert!(after.iter().any(|row| row.contains(name)), "{after:?}");
    }
    assert_eq!(after.len(), before.len());
    shop.db
        .execute_batch("INSERT INTO t VALUES (2, 6, 'y')")
        .expect("insert");
    assert_eq!(shop.rows("SELECT what FROM log"), ["y"]);
}

/// The editor shows NOT NULL for a row id, which SQLite never spells out.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_id_that_becomes_an_ordinary_column_stays_not_null() {
    for change in ["type", "key", "second key column"] {
        let mut shop = shop(ITEMS).await;
        assert!(!shop.snapshot.columns[0].nullable);
        match change {
            "type" => shop.retype("id", "text"),
            "key" => shop.draft.primary_key.clear(),
            _ => shop.draft.primary_key = vec!["id".into(), "a".into()],
        }
        shop.run();
        let refused = shop.db.execute_batch("INSERT INTO t VALUES (NULL, 7, 'z')");
        assert!(refused.is_err(), "{change}: {:?}", shop.columns());
    }
}

/// A row id can't be NULL: SQLite would make up a number.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_with_null_does_not_become_a_row_id() {
    let setup =
        "CREATE TABLE t (id INT PRIMARY KEY, b text); INSERT INTO t VALUES (NULL, 'x'), (4, 'y');";
    let mut shop = shop(setup).await;
    let before = (shop.columns(), shop.rows("SELECT * FROM t"));
    shop.retype("id", "INTEGER");
    let script = shop.script().expect("script");
    let error = shop.db.execute_batch(&script).expect_err("NULL key");
    shop.db.execute_batch("ROLLBACK").expect("rollback");
    assert!(error.to_string().contains("NULL"), "{error}");
    assert_eq!((shop.columns(), shop.rows("SELECT * FROM t")), before);

    shop.db
        .execute_batch("UPDATE t SET id = 3 WHERE id IS NULL")
        .expect("number");
    shop.run();
    assert_eq!(shop.rows("SELECT id FROM t ORDER BY id").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_changed_since_it_was_read_is_left_alone() {
    for change in [
        "ALTER TABLE t ADD COLUMN later text DEFAULT 'kept'",
        "ALTER TABLE t RENAME COLUMN b TO c",
        "CREATE INDEX later ON t (b)",
        "CREATE TRIGGER later AFTER DELETE ON T BEGIN DELETE FROM log; END",
        "DROP INDEX by_a",
        "DROP INDEX by_a; CREATE INDEX by_a ON t (b)",
    ] {
        let mut shop = shop(&format!("{ITEMS} CREATE INDEX by_a ON t (a);")).await;
        shop.retype("a", "text");
        let script = shop.script().expect("script");
        shop.db.execute_batch(change).expect(change);
        let before = (
            shop.columns(),
            shop.rows("SELECT * FROM t"),
            shop.everything_but_the_table(),
        );
        let error = shop.db.execute_batch(&script).expect_err(change);
        assert!(
            error.to_string().contains("Edit Structure"),
            "{change}: {error}"
        );
        shop.db.execute_batch("ROLLBACK").expect("rollback");
        let after = (
            shop.columns(),
            shop.rows("SELECT * FROM t"),
            shop.everything_but_the_table(),
        );
        assert_eq!(after, before, "{change}");
    }
}

/// Quotes and line breaks in the stored text don't count as a change.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_with_any_spelling_is_known_again() {
    let mut shop = shop(
        "CREATE TABLE \"t\" (\r\n  \"it's\" int DEFAULT 'a''b',\r\n  b text\r\n);
         CREATE INDEX \"o'clock\"\r\n ON t (b);",
    )
    .await;
    shop.retype("b", "blob");
    let script = shop.script().expect("script").replace("\r\n", "\n");
    shop.db
        .execute_batch(&script)
        .unwrap_or_else(|error| panic!("{error}\n{script}"));
}
