use sqlly_core::object_model::ObjectKind;
use sqlly_diagram_introspection::design_diff::{compare, live_diagram};
use sqlly_diagram_introspection::{ImportResult, materialize_diagram};
use sqlly_diagram_model::{
    Cardinality, DefaultExpr, DiagramId, Dialect, IndexId, IndexKey, Provenance, ReferentialAction,
    RelationshipId,
};
use sqlly_services::alter::CheckConstraintDef;
use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow, MetadataNode, PrimaryKeyRow};
use uuid::Uuid;

use super::*;
use crate::app::diagram_host::build_import_result_from_metadata;

/// `(table, columns)`; the first column is the primary key, `?` means NULL.
type Spec = (&'static str, &'static [&'static str]);

const SHOP: &[Spec] = &[
    ("users", &["id int", "email varchar(50)?"]),
    ("orders", &["id int", "user_id int", "total int"]),
];

fn split(column: &str) -> (String, String, bool) {
    let (name, kind) = column.split_once(' ').expect("name and type");
    (
        name.to_owned(),
        kind.trim_end_matches('?').to_owned(),
        kind.ends_with('?'),
    )
}

fn import(dialect: Dialect, tables: &[Spec]) -> ImportResult {
    let nodes: Vec<MetadataNode> = tables
        .iter()
        .map(|(name, _)| MetadataNode {
            schema: Some("app".into()),
            name: (*name).into(),
            kind: ObjectKind::Table,
            detail: None,
            partition_of: None,
        })
        .collect();
    let mut columns = Vec::new();
    let mut keys = Vec::new();
    let mut foreign = Vec::new();
    for (table, specs) in tables {
        for (n, spec) in specs.iter().enumerate() {
            let (column, kind, nullable) = split(spec);
            if n == 0 {
                keys.push(PrimaryKeyRow {
                    schema: "app".into(),
                    table: (*table).into(),
                    column: column.clone(),
                    key_ordinal: 1,
                });
            }
            if column == "user_id" {
                foreign.push(ForeignKeyRow {
                    constraint_name: "fk_user".into(),
                    from_schema: "app".into(),
                    from_table: (*table).into(),
                    from_column: column.clone(),
                    to_schema: "app".into(),
                    to_table: tables[0].0.into(),
                    to_column: "id".into(),
                });
            }
            columns.push(BulkColumnRow {
                schema: "app".into(),
                object: (*table).into(),
                column,
                type_name: Some(kind),
                nullable: Some(nullable),
                is_identity: false,
            });
        }
    }
    build_import_result_from_metadata(
        "shop", dialect, None, None, None, &nodes, &columns, &keys, &foreign,
    )
}

fn snapshot(schema: Option<&str>, spec: &Spec) -> TableSnapshot {
    let (table, columns) = spec;
    let mut out = TableSnapshot {
        schema: schema.map(Into::into),
        table: (*table).into(),
        columns: columns
            .iter()
            .map(|c| {
                let (name, data_type, nullable) = split(c);
                ColumnDef {
                    name,
                    data_type,
                    nullable,
                    identity: false,
                    default: None,
                    default_constraint_name: None,
                }
            })
            .collect(),
        primary_key: vec![split(columns[0]).0],
        pk_constraint_name: Some(format!("pk_{table}")),
        ..TableSnapshot::default()
    };
    if *table == "orders" {
        out.foreign_keys.push(ForeignKeyDef {
            name: "fk_user".into(),
            columns: vec!["user_id".into()],
            ref_schema: schema.map(Into::into),
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_delete: None,
            on_update: None,
        });
    }
    out
}

/// What MySQL prints for the table; without it nothing is known of a column's
/// character set and the like.
fn show_create(spec: &Spec) -> String {
    let columns: String = spec
        .1
        .iter()
        .map(|c| {
            let (name, kind, nullable) = split(c);
            let null = if nullable { "DEFAULT NULL" } else { "NOT NULL" };
            format!("  `{name}` {kind} {null},\n")
        })
        .collect();
    format!(
        "CREATE TABLE `{}` (\n{columns}  PRIMARY KEY (`id`)\n) ENGINE=InnoDB",
        spec.0
    )
}

struct Case {
    /// The tables the database has now.
    now: &'static [Spec],
    db: DatabaseType,
    base: Diagram,
    design: Diagram,
    tweak: fn(&mut TableSnapshot),
    destructive: bool,
}

impl Case {
    fn new(db: DatabaseType, dialect: Dialect) -> Self {
        let id = DiagramId::new(Uuid::from_u128(1));
        let base = materialize_diagram(&import(dialect, SHOP), id, "shop").diagram;
        Self {
            now: SHOP,
            db,
            design: base.clone(),
            base,
            tweak: |_| {},
            destructive: false,
        }
    }

    fn table(&mut self, name: &str) -> &mut Entity {
        self.design
            .entities
            .values_mut()
            .find(|e| e.name == name)
            .expect("table")
    }

    fn column(&mut self, table: &str, name: &str) -> &mut Column {
        self.table(table)
            .column_data
            .values_mut()
            .find(|c| c.name == name)
            .expect("column")
    }

    fn drop_column(&mut self, table: &str, name: &str) {
        let id = self.column(table, name).id;
        let table = self.table(table);
        table.columns.retain(|c| *c != id);
        table.column_data.remove(&id);
    }

    fn script(&self) -> MigrationScript {
        let live =
            live_diagram(&import(self.design.dialect, self.now), &self.design).expect("live");
        let comparison = compare(Some(&self.base), &self.design, &live);
        let keep_design = BTreeSet::new();
        let snapshots = tables_to_read(self.db, &live, &comparison, &keep_design)
            .into_iter()
            .map(|(id, schema, table)| {
                let spec = self.now.iter().find(|s| s.0 == table).expect("known table");
                let mut read = snapshot(schema.as_deref(), spec);
                if self.db == DatabaseType::MySql {
                    read.stored_table_ddl = Some(show_create(spec));
                }
                (self.tweak)(&mut read);
                (id, read)
            })
            .collect();
        build(&ScriptInput {
            db: self.db,
            database: "shop",
            design: &self.design,
            live: &live,
            comparison: &comparison,
            keep_design: &keep_design,
            snapshots: &snapshots,
            include_destructive: self.destructive,
        })
    }
}

/// The lines a server would run.
fn statements(script: &MigrationScript) -> String {
    script
        .sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn engines() -> [(DatabaseType, Dialect); 4] {
    [
        (DatabaseType::SqlServer, Dialect::SqlServer),
        (DatabaseType::Postgres, Dialect::Postgres),
        (DatabaseType::MySql, Dialect::MySql),
        (DatabaseType::Sqlite, Dialect::Sqlite),
    ]
}

#[test]
fn an_unchanged_design_has_no_steps() {
    for (db, dialect) in engines() {
        let script = Case::new(db, dialect).script();
        assert!(!script.has_steps, "{db:?}: {}", script.sql);
        assert_eq!(statements(&script).trim(), "");
    }
}

#[test]
fn a_rename_is_a_rename_on_every_engine() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.destructive = true;
        case.table("users").name = "people".into();
        case.column("people", "email").name = "mail's".into();
        let script = case.script();
        let run = statements(&script).to_uppercase();
        assert!(!run.contains("DROP"), "{db:?}: {}", script.sql);
        assert!(!run.contains(" ADD "), "{db:?}: {}", script.sql);
        assert!(run.contains("PEOPLE"), "{db:?}: {}", script.sql);
        assert_eq!(script.destructive, 0);
        // The column goes first, under the table's old name.
        assert!(run.find("MAIL") < run.find("PEOPLE"), "{}", script.sql);
        if db == DatabaseType::SqlServer {
            assert!(
                script
                    .sql
                    .contains("EXEC sp_rename N'[app].[users]', N'people', N'OBJECT';"),
                "{}",
                script.sql
            );
            assert!(script.sql.contains("N'mail''s'"), "{}", script.sql);
        }
    }
}

#[test]
fn a_dropped_column_is_commented_out_until_asked_for() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.drop_column("orders", "total");
        let off = case.script();
        assert!(!statements(&off).contains("DROP"), "{db:?}: {}", off.sql);
        assert!(off.sql.contains("DROP COLUMN"), "{db:?}: {}", off.sql);
        assert!(off.sql.contains("every value in it"), "{}", off.sql);
        assert_eq!(off.destructive, 1);
        case.destructive = true;
        let on = case.script();
        assert!(
            statements(&on).contains("DROP COLUMN"),
            "{db:?}: {}",
            on.sql
        );
    }
}

#[test]
fn a_dropped_table_is_a_step_that_loses_data() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    let orders = case.table("orders").id;
    case.design.entities.remove(&orders);
    case.design
        .relationships
        .retain(|_, r| r.source_entity != orders);
    let script = case.script();
    assert!(!statements(&script).contains("DROP"), "{}", script.sql);
    assert!(
        script.sql.contains("-- DROP TABLE \"app\".\"orders\";"),
        "{}",
        script.sql
    );
}

#[test]
fn a_type_that_may_not_fit_is_kept_apart_from_one_that_does() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    case.column("orders", "total").raw_type = "bigint".into();
    case.column("users", "email").raw_type = "varchar(10)".into();
    let script = case.script();
    let run = statements(&script);
    assert!(run.contains("TYPE bigint"), "{}", script.sql);
    assert!(!run.contains("varchar(10)"), "{}", script.sql);
    assert!(script.sql.contains("varchar(10)"), "{}", script.sql);
    assert_eq!(script.destructive, 1);
}

#[test]
fn what_a_diagram_does_not_hold_is_named_and_not_touched() {
    let mut case = Case::new(DatabaseType::SqlServer, Dialect::SqlServer);
    case.column("orders", "total").nullable = true;
    case.tweak = |read| {
        read.check_constraints.push(CheckConstraintDef {
            name: Some("ck_total".into()),
            expression: "(total > 0)".into(),
        });
        // Two rows, as from a view that reads two columns.
        let view = sqlly_services::alter::DependentView {
            schema: Some("app".into()),
            name: "v_orders".into(),
            materialized: false,
            definition: Some("CREATE VIEW app.v_orders AS SELECT 1 AS x".into()),
        };
        read.dependent_views.extend([view.clone(), view]);
    };
    let script = case.script();
    let run = statements(&script);
    assert!(run.contains("ALTER COLUMN [total] int NULL"), "{run}");
    assert!(!run.contains("VIEW") && !run.contains("ck_total"), "{run}");
    assert!(script.sql.contains("1 check constraint"), "{}", script.sql);
    assert_eq!(script.sql.matches("v_orders").count(), 1, "{}", script.sql);
}

#[test]
fn a_new_table_comes_before_the_keys_that_point_at_it() {
    let mut case = Case::new(DatabaseType::SqlServer, Dialect::SqlServer);
    let mut tag = case.table("users").clone();
    tag.id = EntityId::new(Uuid::from_u128(20));
    tag.name = "tags".into();
    tag.columns.clear();
    tag.constraints.clear();
    let mut id = tag.column_data.values().next().expect("column").clone();
    id.id = ColumnId::new(Uuid::from_u128(21));
    id.name = "tag".into();
    id.raw_type = "int".into();
    tag.column_data.clear();
    tag.columns.push(id.id);
    let parent = (tag.id, id.id);
    tag.column_data.insert(id.id, id);
    case.design.entities.insert(tag.id, tag);
    let child = (case.table("orders").id, case.column("orders", "total").id);
    let drawn = RelationshipId::new(Uuid::from_u128(22));
    case.design.relationships.insert(
        drawn,
        Relationship {
            id: drawn,
            source_entity: child.0,
            target_entity: parent.0,
            column_pairs: vec![(child.1, parent.1)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::ManyToOne,
            on_delete: Some(ReferentialAction::Cascade),
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );
    let script = case.script();
    let run = statements(&script);
    let create = run.find("CREATE TABLE [app].[tags]").expect("created");
    let key = run
        .find("REFERENCES [app].[tags] ([tag]) ON DELETE CASCADE")
        .expect("key");
    assert!(create < key, "{run}");
    assert!(run.lines().all(|line| line != "GO"), "{run}");
    assert!(run.trim_start().starts_with("SET XACT_ABORT ON;"), "{run}");
}

#[test]
fn an_index_the_database_has_already_is_not_scripted_again() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    let column = case.column("orders", "total").id;
    let id = IndexId::new(Uuid::from_u128(30));
    case.table("orders").indexes.insert(
        id,
        Index {
            id,
            name: "ix_total".into(),
            method: None,
            keys: vec![IndexKey {
                column: Some(column),
                direction: None,
                expression: None,
            }],
            includes: Vec::new(),
            predicate: None,
            unique: false,
            vendor_properties: BTreeMap::new(),
        },
    );
    let missing = case.script();
    assert!(statements(&missing).contains("ix_total"), "{}", missing.sql);
    assert!(missing.applied.is_empty());
    case.tweak = |read| {
        read.indexes.push(IndexDef {
            name: "ix_total".into(),
            columns: vec!["total".into()],
            unique: false,
            include: Vec::new(),
            filter: None,
            method: Some("btree".into()),
            fillfactor: None,
        });
    };
    let there = case.script();
    assert!(!there.has_steps, "{}", there.sql);
    assert_eq!(there.applied, vec![0]);
}

#[test]
fn a_change_sqlite_needs_a_new_table_for_is_left_to_edit_structure() {
    let mut case = Case::new(DatabaseType::Sqlite, Dialect::Sqlite);
    case.column("orders", "total").nullable = true;
    let script = case.script();
    assert_eq!(statements(&script).trim(), "", "{}", script.sql);
    assert!(script.sql.contains("Edit Structure"), "{}", script.sql);
    assert_eq!(script.by_hand, 1);
}

#[test]
fn a_computed_column_of_a_new_sqlite_table_keeps_its_expression() {
    let mut case = Case::new(DatabaseType::Sqlite, Dialect::Sqlite);
    case.now = &SHOP[..1];
    case.base = {
        let id = DiagramId::new(Uuid::from_u128(1));
        materialize_diagram(&import(Dialect::Sqlite, case.now), id, "shop").diagram
    };
    let total = case.column("orders", "total");
    total.generation = Some(GenerationKind::Computed { stored: true });
    total.default = Some(DefaultExpr::Expression("id + user_id".into()));
    let script = case.script();
    assert!(
        statements(&script).contains("AS (id + user_id)"),
        "{}",
        script.sql
    );
}

#[test]
fn a_name_in_use_stops_the_rename_and_keeps_the_old_name() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    case.column("orders", "total").name = "user_id".into();
    let script = case.script();
    assert!(!statements(&script).contains("RENAME"), "{}", script.sql);
    assert_eq!(script.by_hand, 1);
}

#[test]
fn a_hostile_name_cannot_leave_its_comment_or_its_quotes() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    let evil = "x\"; DROP TABLE users;\nDELETE FROM users; --";
    case.design.name = evil.into();
    case.column("users", "email").name = evil.into();
    let script = case.script();
    assert!(
        !script
            .sql
            .lines()
            .any(|line| line.starts_with("DROP TABLE")),
        "{}",
        script.sql
    );
    let header = script.sql.lines().next().expect("header");
    assert!(header.starts_with("-- Migration script"), "{header}");
    assert!(header.contains("DELETE FROM users"), "{header}");
    assert!(
        script.sql.contains("\"x\"\"; DROP TABLE users;"),
        "{}",
        script.sql
    );
}

#[test]
fn a_server_default_in_its_own_spelling_is_the_same_default() {
    assert!(same_default(Some("((0))"), Some("0")));
    assert!(same_default(
        Some("'new'::character varying"),
        Some("'new'")
    ));
    assert!(!same_default(Some("(1) + (2)"), Some("1) + (2")));
    assert!(!same_default(None, Some("0")));
}

#[test]
fn a_changed_delete_rule_drops_the_key_and_adds_it_again() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        for key in case.design.relationships.values_mut() {
            key.on_delete = Some(ReferentialAction::Cascade);
        }
        let script = case.script();
        if db == DatabaseType::Sqlite {
            assert_eq!(statements(&script).trim(), "", "{}", script.sql);
            assert_eq!(script.by_hand, 1);
        } else {
            let run = statements(&script);
            let gone = run.find("DROP").expect("dropped");
            let back = run.find("ON DELETE CASCADE").expect("added");
            assert!(gone < back, "{db:?}: {run}");
        }

        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_delete = Some("CASCADE".into());
            }
        };
        let there = case.script();
        assert!(!there.has_steps, "{db:?}: {}", there.sql);
        assert_eq!(there.applied, vec![0]);
    }
}

#[test]
fn a_new_identity_column_is_left_to_a_person_with_the_key_on_it() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    let mut serial = case.column("orders", "total").clone();
    serial.id = ColumnId::new(Uuid::from_u128(40));
    serial.name = "number".into();
    serial.generation = Some(GenerationKind::Identity);
    let id = serial.id;
    let orders = case.table("orders");
    orders.columns.push(id);
    orders.column_data.insert(id, serial);
    for constraint in orders.constraints.values_mut() {
        if constraint.kind == ConstraintKind::PrimaryKey {
            constraint.columns = vec![id];
        }
    }
    let script = case.script();
    assert_eq!(statements(&script).trim(), "", "{}", script.sql);
    assert!(script.sql.contains("identity column number"));
    assert!(script.sql.contains("primary key by hand"));
}

#[test]
fn a_type_without_its_length_is_pointed_out() {
    let mut case = Case::new(DatabaseType::SqlServer, Dialect::SqlServer);
    let mut code = case.column("orders", "total").clone();
    code.id = ColumnId::new(Uuid::from_u128(41));
    code.name = "code".into();
    code.raw_type = "nvarchar".into();
    code.nullable = true;
    let orders = case.table("orders");
    orders.columns.push(code.id);
    orders.column_data.insert(code.id, code);
    let script = case.script();
    assert!(
        script.sql.contains("WARNING: app.orders.code"),
        "{}",
        script.sql
    );
    assert!(!lacks_size(DatabaseType::Postgres, "varchar"));
    assert!(!lacks_size(DatabaseType::SqlServer, "nvarchar(max)"));
}

#[test]
fn a_refused_rename_stops_a_sql_server_script() {
    let sql = rename_table_sql(DatabaseType::SqlServer, Some("app"), "users", "it's")
        .expect("a statement");
    let guard = sql
        .find("IF OBJECT_ID(N'[app].[it''s]') <> OBJECT_ID(N'[app].[users]')")
        .expect("guard");
    assert!(guard < sql.find("THROW").expect("throw"), "{sql}");
    assert!(sql.find("THROW") < sql.find("EXEC sp_rename"), "{sql}");
}

/// Whether a table read as `now` still is the one compared as `compared`.
fn moved(dialect: Dialect, compared: Spec, now: &TableSnapshot) -> Option<String> {
    let id = DiagramId::new(Uuid::from_u128(1));
    let live = materialize_diagram(&import(dialect, &[compared]), id, "shop").diagram;
    let table = live.entities.values().next().expect("table").id;
    moved_since(&live, &BTreeMap::from([(table, now.clone())]))
}

#[test]
fn a_table_that_changed_after_the_comparison_gets_no_script() {
    const COMPARED: Spec = ("users", &["id int", "email varchar(50)?"]);
    for (_, dialect) in engines() {
        let now = |columns| snapshot(Some("app"), &("users", columns));
        assert_eq!(moved(dialect, COMPARED, &now(COMPARED.1)), None);
        let changed: [&'static [&'static str]; 5] = [
            &["id int", "email varchar(50)?", "amount int?"],
            &["id int"],
            &["id int", "mail varchar(50)?"],
            &["id int", "email bigint?"],
            &["id int", "email varchar(50)"],
        ];
        for columns in changed {
            assert_eq!(
                moved(dialect, COMPARED, &now(columns)).as_deref(),
                Some("app.users"),
                "{dialect:?}: {columns:?}"
            );
        }
        let mut key = now(COMPARED.1);
        key.primary_key.push("email".into());
        assert!(moved(dialect, COMPARED, &key).is_some());
        // Dropped, or out of the login's sight.
        let gone = TableSnapshot {
            table: "users".into(),
            ..TableSnapshot::default()
        };
        assert!(moved(dialect, COMPARED, &gone).is_some());
    }
}

#[test]
fn another_spelling_of_a_type_is_not_a_changed_table() {
    for (dialect, compared, now) in [
        (
            Dialect::Postgres,
            "character varying",
            "character varying(50)",
        ),
        (Dialect::Postgres, "ARRAY", "text[]"),
        (Dialect::Postgres, "USER-DEFINED", "order_status"),
        // A domain: the bulk read names the type below it.
        (Dialect::Postgres, "text", "email_address"),
        (
            Dialect::Postgres,
            "timestamp without time zone",
            "timestamp(3) without time zone",
        ),
        (Dialect::MySql, "int", "int unsigned"),
        (Dialect::MySql, "tinyint", "tinyint(1)"),
        (Dialect::SqlServer, "decimal", "decimal(10, 2)"),
        (Dialect::SqlServer, "Phone", "[dbo].[Phone]"),
    ] {
        let mut read = snapshot(Some("app"), &("users", &["id int", "v int?"]));
        read.columns[1].data_type = now.into();
        let id = DiagramId::new(Uuid::from_u128(1));
        let users: Spec = ("users", &["id int", "v int?"]);
        let mut live = materialize_diagram(&import(dialect, &[users]), id, "shop").diagram;
        let table = live.entities.values_mut().next().expect("table");
        let column = table.column_data.values_mut().find(|c| c.name == "v");
        column.expect("column").raw_type = compared.into();
        let read = BTreeMap::from([(table.id, read)]);
        assert_eq!(moved_since(&live, &read), None, "{compared} and {now}");
    }
    // SQL Server names no type the login cannot see; the import fills one in.
    let mut hidden = snapshot(Some("app"), &("users", &["id int", "v int?"]));
    hidden.column_extras.insert(
        "v".into(),
        sqlly_services::alter::ColumnExtras {
            type_hidden: true,
            ..Default::default()
        },
    );
    let compared: Spec = ("users", &["id int", "v varchar?"]);
    assert_eq!(moved(Dialect::SqlServer, compared, &hidden), None);
}

#[test]
fn an_exact_name_wins_over_one_in_another_case() {
    let read = snapshot(None, &("users", &["id int", "Name text", "name text"]));
    let mut draft = draft_of(&read);
    assert_eq!(find(&mut draft, "name").expect("exact").def.name, "name");
    assert_eq!(find(&mut draft, "NAME").expect("folded").def.name, "Name");
}

#[test]
fn a_key_to_a_table_the_database_lacks_is_left_to_a_person() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.now = &[("users", &["id int", "email varchar(50)?"])];
        let child = (case.table("users").id, case.column("users", "email").id);
        let parent = (case.table("orders").id, case.column("orders", "id").id);
        let mut drawn = case
            .design
            .relationships
            .values()
            .next()
            .expect("key")
            .clone();
        drawn.id = RelationshipId::new(Uuid::from_u128(50));
        drawn.constraint_name = None;
        (drawn.source_entity, drawn.target_entity) = (child.0, parent.0);
        drawn.column_pairs = vec![(child.1, parent.1)];
        case.design.relationships.insert(drawn.id, drawn);
        let script = case.script();
        assert_eq!(statements(&script).trim(), "", "{db:?}: {}", script.sql);
        assert!(
            script
                .sql
                .contains("foreign key from users to orders by hand"),
            "{db:?}: {}",
            script.sql
        );
    }
}

#[test]
fn a_drawn_key_does_not_replace_another_of_the_same_name() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    let mut drawn = case
        .design
        .relationships
        .values()
        .next()
        .expect("key")
        .clone();
    drawn.id = RelationshipId::new(Uuid::from_u128(51));
    drawn.constraint_name = Some("fk_user".into());
    drawn.column_pairs[0].0 = case.column("orders", "total").id;
    case.design.relationships.insert(drawn.id, drawn);
    let script = case.script();
    assert_eq!(statements(&script).trim(), "", "{}", script.sql);
    assert_eq!(script.by_hand, 1, "{}", script.sql);
}

#[test]
fn what_the_difference_leaves_to_a_person_is_said_without_a_statement() {
    let mut case = Case::new(DatabaseType::SqlServer, Dialect::SqlServer);
    case.column("orders", "total").nullable = true;
    case.tweak = |read| {
        read.column_extras.insert(
            "total".into(),
            sqlly_services::alter::ColumnExtras {
                type_hidden: true,
                ..Default::default()
            },
        );
    };
    let script = case.script();
    assert_eq!(statements(&script).trim(), "", "{}", script.sql);
    assert_eq!(script.by_hand, 1, "{}", script.sql);
}

#[test]
fn a_rename_that_cannot_be_written_takes_the_table_out() {
    let mut case = Case::new(DatabaseType::MySql, Dialect::MySql);
    case.table("users").name = "people".into();
    case.column("people", "email").name = "mail".into();
    case.column("people", "id").raw_type = "bigint".into();
    let mut fresh = case.table("orders").clone();
    fresh.id = EntityId::new(Uuid::from_u128(52));
    fresh.name = "users".into();
    fresh.columns.clear();
    fresh.column_data.clear();
    fresh.constraints.clear();
    case.design.entities.insert(fresh.id, fresh);
    assert!(statements(&case.script()).contains("RENAME TABLE"));

    for ddl in [
        None,
        Some(
            "CREATE TABLE `users` (\n  `id` int NOT NULL,\n  `email` varchar(50) GENERATED ALWAYS AS (upper(`x`)) VIRTUAL\n)",
        ),
        Some(
            "CREATE TABLE `users` (\n  `id` int NOT NULL,\n  `email` varchar(50) CHARACTER SET latin1 DEFAULT NULL\n)",
        ),
        Some(
            "CREATE TABLE `users` (\n  `id` int NOT NULL,\n  `email` varchar(50) DEFAULT NULL /*!80023 INVISIBLE */\n)",
        ),
    ] {
        TWEAKED_DDL.set(ddl);
        case.tweak = |read| {
            if read.table == "users" {
                read.stored_table_ddl = TWEAKED_DDL.get().map(Into::into);
            }
        };
        let script = case.script();
        // The new table waits for the name as well.
        assert_eq!(statements(&script).trim(), "", "{ddl:?}: {}", script.sql);
        assert_eq!(script.by_hand, 2, "{ddl:?}: {}", script.sql);
    }
}

thread_local! {
    static TWEAKED_DDL: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[test]
fn a_plain_word_as_a_default_is_text_and_settles() {
    let mut case = Case::new(DatabaseType::Postgres, Dialect::Postgres);
    case.column("users", "email").default = Some(DefaultExpr::Literal("new".into()));
    let missing = case.script();
    assert!(
        statements(&missing).contains("SET DEFAULT 'new'"),
        "{}",
        missing.sql
    );
    case.tweak = |read| {
        read.columns[1].default = Some("'new'::character varying".into());
    };
    let there = case.script();
    assert!(!there.has_steps, "{}", there.sql);
    assert_eq!(there.applied, vec![0]);

    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        let mut fresh = case.table("users").clone();
        fresh.id = EntityId::new(Uuid::from_u128(53));
        fresh.name = "notes".into();
        fresh.constraints.clear();
        for column in fresh.column_data.values_mut() {
            if column.name == "email" {
                column.default = Some(DefaultExpr::Literal("new".into()));
            }
        }
        case.design.entities.insert(fresh.id, fresh);
        let script = case.script();
        assert!(
            statements(&script).contains("DEFAULT 'new'"),
            "{db:?}: {}",
            script.sql
        );
    }
}

#[test]
fn a_rule_nobody_changed_stays_on_the_key() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_delete = Some("CASCADE".into());
            }
        };
        for key in case.design.relationships.values_mut() {
            key.on_update = Some(ReferentialAction::SetNull);
        }
        let script = case.script();
        let run = statements(&script);
        if db == DatabaseType::Sqlite {
            assert_eq!(run.trim(), "", "{}", script.sql);
            assert_eq!(script.by_hand, 1);
        } else {
            assert!(run.contains("ON DELETE CASCADE"), "{db:?}: {run}");
            assert!(run.contains("ON UPDATE SET NULL"), "{db:?}: {run}");
        }

        // The database has the new rule by now, next to its own other one.
        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_delete = Some("CASCADE".into());
                key.on_update = Some("SET NULL".into());
            }
        };
        let there = case.script();
        assert!(!there.has_steps, "{db:?}: {}", there.sql);
        assert_eq!(there.applied, vec![0], "{db:?}: {}", there.sql);

        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_update = Some("SET NULL".into());
            }
        };
        for key in case.design.relationships.values_mut() {
            key.on_delete = Some(ReferentialAction::Cascade);
            key.on_update = None;
        }
        let other = case.script();
        let run = statements(&other);
        if db != DatabaseType::Sqlite {
            assert!(run.contains("ON DELETE CASCADE"), "{db:?}: {run}");
            assert!(run.contains("ON UPDATE SET NULL"), "{db:?}: {run}");
        }
    }
}

#[test]
fn a_cascade_in_the_database_can_be_set_to_no_action() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        for key in case.design.relationships.values_mut() {
            key.on_delete = Some(ReferentialAction::NoAction);
        }
        let there = case.script();
        assert!(!there.has_steps, "{db:?}: {}", there.sql);
        assert_eq!(there.applied, vec![0], "{db:?}: {}", there.sql);

        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_delete = Some("CASCADE".into());
            }
        };
        let script = case.script();
        let run = statements(&script);
        if db == DatabaseType::Sqlite {
            assert_eq!(run.trim(), "", "{}", script.sql);
            assert_eq!(script.by_hand, 1, "{}", script.sql);
        } else {
            let gone = run.find("DROP").expect("dropped");
            let back = run.find("REFERENCES").expect("added");
            assert!(gone < back, "{db:?}: {run}");
            assert!(!run[back..].contains("CASCADE"), "{db:?}: {run}");
        }
    }
}

#[test]
fn rules_an_old_diagram_does_not_hold_are_not_scripted() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.tweak = |read| {
            for key in &mut read.foreign_keys {
                key.on_delete = Some("CASCADE".into());
                key.on_update = Some("CASCADE".into());
            }
        };
        let same = case.script();
        assert!(!same.has_steps, "{db:?}: {}", same.sql);

        // Another change of the table leaves the key alone.
        case.column("orders", "total").name = "amount".into();
        let script = case.script();
        let run = statements(&script);
        assert!(run.contains("amount"), "{db:?}: {run}");
        assert!(!run.contains("fk_user"), "{db:?}: {run}");
        assert!(!run.contains("FOREIGN KEY"), "{db:?}: {run}");
    }
}

/// `a.orders` with a key from `user_id` to `users` of each schema named;
/// `a.users` and `b.users` are both there.
fn two_schemas(dialect: Dialect, parents: &[&str]) -> ImportResult {
    let mut nodes = Vec::new();
    let mut columns = Vec::new();
    let mut keys = Vec::new();
    for (schema, (table, specs)) in [("a", SHOP[0]), ("b", SHOP[0]), ("a", SHOP[1])] {
        nodes.push(MetadataNode {
            schema: Some(schema.into()),
            name: table.into(),
            kind: ObjectKind::Table,
            detail: None,
            partition_of: None,
        });
        keys.push(PrimaryKeyRow {
            schema: schema.into(),
            table: table.into(),
            column: "id".into(),
            key_ordinal: 1,
        });
        for spec in specs {
            let (column, kind, nullable) = split(spec);
            columns.push(BulkColumnRow {
                schema: schema.into(),
                object: table.into(),
                column,
                type_name: Some(kind),
                nullable: Some(nullable),
                is_identity: false,
            });
        }
    }
    let foreign: Vec<ForeignKeyRow> = parents
        .iter()
        .map(|parent| ForeignKeyRow {
            constraint_name: format!("fk_{parent}"),
            from_schema: "a".into(),
            from_table: "orders".into(),
            from_column: "user_id".into(),
            to_schema: (*parent).into(),
            to_table: "users".into(),
            to_column: "id".into(),
        })
        .collect();
    build_import_result_from_metadata(
        "shop", dialect, None, None, None, &nodes, &columns, &keys, &foreign,
    )
}

/// The script for a database whose keys go to `parents` and a diagram imported
/// from it that `edit` changed.
fn two_schema_script(
    db: DatabaseType,
    dialect: Dialect,
    parents: &[&str],
    edit: impl Fn(&mut Diagram),
) -> MigrationScript {
    let id = DiagramId::new(Uuid::from_u128(1));
    let base = materialize_diagram(&two_schemas(dialect, parents), id, "shop").diagram;
    assert_eq!(base.relationships.len(), parents.len());
    let mut design = base.clone();
    edit(&mut design);
    let live = live_diagram(&two_schemas(dialect, parents), &design).expect("live");
    let comparison = compare(Some(&base), &design, &live);
    let keep_design = BTreeSet::new();
    let snapshots = tables_to_read(db, &live, &comparison, &keep_design)
        .into_iter()
        .map(|(id, schema, table)| {
            let spec = SHOP.iter().find(|s| s.0 == table).expect("known table");
            let mut read = snapshot(schema.as_deref(), spec);
            read.foreign_keys.clear();
            if table == "orders" {
                read.foreign_keys
                    .extend(parents.iter().map(|parent| ForeignKeyDef {
                        name: format!("fk_{parent}"),
                        columns: vec!["user_id".into()],
                        ref_schema: Some((*parent).into()),
                        ref_table: "users".into(),
                        ref_columns: vec!["id".into()],
                        on_delete: None,
                        on_update: None,
                    }));
            }
            (id, read)
        })
        .collect();
    build(&ScriptInput {
        db,
        database: "shop",
        design: &design,
        live: &live,
        comparison: &comparison,
        keep_design: &keep_design,
        snapshots: &snapshots,
        include_destructive: false,
    })
}

const WITH_SCHEMAS: [(DatabaseType, Dialect); 2] = [
    (DatabaseType::SqlServer, Dialect::SqlServer),
    (DatabaseType::Postgres, Dialect::Postgres),
];

#[test]
fn a_removed_key_leaves_the_one_to_the_same_name_in_another_schema() {
    for (db, dialect) in WITH_SCHEMAS {
        for (gone, stays) in [("fk_a", "fk_b"), ("fk_b", "fk_a")] {
            let script = two_schema_script(db, dialect, &["a", "b"], |design| {
                design
                    .relationships
                    .retain(|_, key| key.constraint_name.as_deref() != Some(gone));
            });
            let run = statements(&script);
            assert!(run.contains(gone), "{db:?}: {run}");
            assert!(!run.contains(stays), "{db:?}: {run}");
        }
    }
}

#[test]
fn a_key_to_the_same_name_in_another_schema_is_added() {
    for (db, dialect) in WITH_SCHEMAS {
        let script = two_schema_script(db, dialect, &["a"], |design| {
            let parent = design
                .entities
                .values()
                .find(|table| {
                    table.name == "users"
                        && design
                            .schemas
                            .get(&table.schema)
                            .is_some_and(|schema| schema.name == "b")
                })
                .expect("b.users");
            let id = parent
                .column_data
                .values()
                .find(|column| column.name == "id")
                .expect("column")
                .id;
            let mut drawn = design.relationships.values().next().expect("key").clone();
            drawn.id = RelationshipId::new(Uuid::from_u128(60));
            drawn.target_entity = parent.id;
            drawn.column_pairs[0].1 = id;
            drawn.constraint_name = Some("fk_b".into());
            drawn.provenance = Provenance::UserCreated;
            design.relationships.insert(drawn.id, drawn);
        });
        let run = statements(&script);
        assert!(run.contains("fk_b"), "{db:?}: {}", script.sql);
        assert!(!run.contains("fk_a"), "{db:?}: {run}");
    }
}

#[test]
fn a_changed_rule_is_for_the_key_to_its_own_schema() {
    for (db, dialect) in WITH_SCHEMAS {
        for (changed, other) in [("fk_a", "fk_b"), ("fk_b", "fk_a")] {
            let script = two_schema_script(db, dialect, &["a", "b"], |design| {
                for key in design.relationships.values_mut() {
                    if key.constraint_name.as_deref() == Some(changed) {
                        key.on_delete = Some(ReferentialAction::Cascade);
                    }
                }
            });
            let run = statements(&script);
            assert!(run.contains(changed), "{db:?}: {}", script.sql);
            assert!(run.contains("ON DELETE CASCADE"), "{db:?}: {run}");
            assert!(!run.contains(other), "{db:?}: {run}");
        }
    }
}

/// Draws the table `notes` with a key to the `id` of the first table.
fn draw_notes(case: &mut Case) {
    let parent = (case.table("users").id, case.column("users", "id").id);
    let mut notes = case.table("users").clone();
    notes.id = EntityId::new(Uuid::from_u128(70));
    notes.name = "notes".into();
    notes.constraints.clear();
    notes.columns.clear();
    notes.column_data.clear();
    let mut author = case.column("orders", "user_id").clone();
    author.id = ColumnId::new(Uuid::from_u128(71));
    author.name = "author".into();
    notes.columns.push(author.id);
    let id = RelationshipId::new(Uuid::from_u128(72));
    case.design.relationships.insert(
        id,
        Relationship {
            id,
            source_entity: notes.id,
            target_entity: parent.0,
            column_pairs: vec![(author.id, parent.1)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );
    notes.column_data.insert(author.id, author);
    case.design.entities.insert(notes.id, notes);
}

#[test]
fn a_new_sqlite_table_does_not_point_at_another_table_of_the_new_name() {
    let mut case = Case::new(DatabaseType::Sqlite, Dialect::Sqlite);
    draw_notes(&mut case);
    let before = case.script();
    assert!(statements(&before).contains("notes"), "{}", before.sql);
    assert!(statements(&before).contains("users"), "{}", before.sql);

    // Somebody else has made a table called people since.
    case.now = &[
        ("users", &["id int", "email varchar(50)?"]),
        ("orders", &["id int", "user_id int", "total int"]),
        ("people", &["id int", "email varchar(50)?"]),
    ];
    case.table("users").name = "people".into();
    let script = case.script();
    assert!(script.by_hand > 0, "{}", script.sql);
    assert!(!statements(&script).contains("people"), "{}", script.sql);
}

#[test]
fn a_new_sqlite_table_does_not_point_at_another_column_of_the_new_name() {
    let mut case = Case::new(DatabaseType::Sqlite, Dialect::Sqlite);
    draw_notes(&mut case);
    case.now = &[
        ("users", &["id int", "email varchar(50)?", "code int"]),
        ("orders", &["id int", "user_id int", "total int"]),
    ];
    case.column("users", "id").name = "code".into();
    let script = case.script();
    assert!(script.by_hand > 0, "{}", script.sql);
    assert!(!statements(&script).contains("code"), "{}", script.sql);
}

#[test]
fn a_key_whose_rules_could_not_be_read_is_left_to_a_person() {
    for (db, dialect) in engines() {
        let mut case = Case::new(db, dialect);
        case.tweak = |read| read.foreign_key_rules_unread = true;
        for rule in [ReferentialAction::NoAction, ReferentialAction::Cascade] {
            for key in case.design.relationships.values_mut() {
                key.on_delete = Some(rule);
            }
            let script = case.script();
            assert_eq!(statements(&script).trim(), "", "{db:?}: {}", script.sql);
            assert!(script.applied.is_empty(), "{db:?}: {}", script.sql);
            assert_eq!(script.by_hand, 1, "{db:?}: {}", script.sql);
            assert!(
                script.sql.contains("could not be read from the database"),
                "{db:?}: {}",
                script.sql
            );
        }
    }
}
