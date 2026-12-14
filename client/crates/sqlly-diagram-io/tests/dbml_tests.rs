//! DBML codec tests: grammar (quoting, multiword types, defaults, composite
//! keys and refs), import, emission, round trips, diagnostics.

mod support;

use support::{TEST_NAMESPACE, diagram, golden, seeded_ids};

use proptest::prelude::*;
use sqlly_diagram_io::dbml;
use sqlly_diagram_io::sql::{self, DiagnosticSeverity};
use sqlly_diagram_model::{
    Cardinality, ConstraintKind, CustomTypeKind, DefaultExpr, Dialect, GenerationKind,
};

fn import(input: &str, fallback: Dialect) -> dbml::DbmlImport {
    dbml::import_dbml(
        input,
        fallback,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "Imported",
        &mut seeded_ids(),
        None,
    )
}

fn round_trip(
    input: &str,
    fallback: Dialect,
) -> (dbml::DbmlImport, dbml::DbmlEmission, dbml::DbmlImport) {
    let first = import(input, fallback);
    let emitted = dbml::emit_dbml(&first.diagram);
    let second = dbml::import_dbml(
        &emitted.dbml,
        fallback,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "Reimported",
        &mut seeded_ids(),
        None,
    );
    (first, emitted, second)
}

const BASIC: &str = r#"Project "Shop" {
  database_type: 'postgres'
  note: 'the shop schema'
}

Enum "order_status" {
  "draft"
  "paid" [note: 'after checkout']
}

Table "public"."users" as "U" {
  "id" integer [pk, increment, note: 'row id']
  "email" varchar(255) [not null, unique]
  "role" order_status [default: 'draft']
  Note: 'user accounts'
}

Table "public"."posts" {
  "id" integer [pk]
  "author_id" integer [not null, ref: > "public"."users"."id" [delete: cascade]]
  "title" varchar(200) [not null]
}

Table "shop"."items" {
  "id" integer [pk]
  "user_id" integer [not null]
}

Ref "fk_items_users": "public"."users".("id") < "shop"."items".("user_id") [update: no action]

TableGroup "core" [color: #FF8800] {
  "public"."users"
  "public"."posts"
}

Note 'top-level note'
"#;

// ---- grammar tests ---------------------------------------------------------

#[test]
fn basic_dbml_import() {
    let out = import(BASIC, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    assert_eq!(out.diagram.name, "Shop");
    assert_eq!(out.diagram.dialect, Dialect::Postgres);
    assert_eq!(out.diagram.entities.len(), 3, "users, posts, items");

    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    assert_eq!(users.comment.as_deref(), Some("user accounts"));
    let columns = out.diagram.columns_in_order(users);
    assert_eq!(columns.len(), 3);
    let (id, email, role) = (columns[0], columns[1], columns[2]);
    assert_eq!(id.normalized_type, "integer");
    assert_eq!(id.comment.as_deref(), Some("row id"));
    assert_eq!(id.generation, Some(GenerationKind::Identity));
    assert_eq!(email.normalized_type, "character varying");
    assert_eq!(email.length, Some(255));
    assert!(!email.nullable);
    assert_eq!(
        role.normalized_type, "order_status",
        "enum type keeps its name"
    );
    assert_eq!(
        role.default,
        Some(DefaultExpr::Literal("'draft'".to_string()))
    );

    // PK + unique constraints on users.
    let kinds: Vec<&'static str> = users
        .constraints
        .values()
        .map(|c| match c.kind {
            ConstraintKind::PrimaryKey => "pk",
            ConstraintKind::Unique => "unique",
            _ => "other",
        })
        .collect();
    let mut kinds = kinds;
    kinds.sort();
    assert_eq!(kinds, ["pk", "unique"]);

    // Enum type with values (the note on "paid" is a reported degradation).
    let ty = out.diagram.custom_types.values().next().expect("enum type");
    assert_eq!(ty.kind, CustomTypeKind::Enum);
    assert_eq!(ty.definition.as_deref(), Some("AS ENUM ('draft', 'paid')"));
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "dbml_unsupported_setting"
                && d.severity == DiagnosticSeverity::Warning),
        "enum value notes are reported as degraded"
    );

    // Two refs: inline + standalone (items has no Table; the standalone Ref
    // is unresolved and reported).
    assert_eq!(out.diagram.relationships.len(), 2);
    // Inline ref (posts > users) and the standalone one-to-many ref
    // (users.id < items.user_id — FK on the right/child side, items).
    let inline = out
        .diagram
        .relationships
        .values()
        .find(|r| r.constraint_name.is_none())
        .expect("inline ref");
    assert_eq!(
        out.diagram
            .entity(inline.source_entity)
            .expect("child")
            .name,
        "posts"
    );
    assert_eq!(inline.cardinality, Cardinality::ManyToOne);
    assert_eq!(
        inline.on_delete,
        Some(sqlly_diagram_model::ReferentialAction::Cascade)
    );
    let named = out
        .diagram
        .relationships
        .values()
        .find(|r| r.constraint_name.as_deref() == Some("fk_items_users"))
        .expect("named ref");
    assert_eq!(
        out.diagram.entity(named.source_entity).expect("child").name,
        "items"
    );
    assert_eq!(named.cardinality, Cardinality::ManyToOne);
    assert_eq!(
        named.on_update,
        Some(sqlly_diagram_model::ReferentialAction::NoAction)
    );
}

#[test]
fn quoting_multiword_types_and_defaults() {
    let out = import(
        r#"Table "order details" {
  "id" integer [pk]
  "name" "character varying"(50)
  "price" decimal(10, 2) [default: 9.99]
  "expires" timestamp with time zone
  "negative" integer [default: -1]
  "expr" integer [default: now()]
  "flag" boolean [default: true, note: 'why not']
}"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    let table = out.diagram.entities.values().next().expect("table");
    assert_eq!(table.name, "order details");
    let columns = out.diagram.columns_in_order(table);
    assert_eq!(columns[1].normalized_type, "character varying");
    assert_eq!(columns[1].length, Some(50));
    assert_eq!(columns[2].normalized_type, "numeric");
    assert_eq!(
        (columns[2].precision, columns[2].scale),
        (Some(10), Some(2))
    );
    assert_eq!(
        columns[2].default,
        Some(DefaultExpr::Literal("9.99".to_string()))
    );
    assert_eq!(columns[3].normalized_type, "timestamp with time zone");
    assert_eq!(
        columns[4].default,
        Some(DefaultExpr::Literal("-1".to_string()))
    );
    assert_eq!(
        columns[5].default,
        Some(DefaultExpr::Expression("now()".to_string()))
    );
    assert_eq!(
        columns[6].default,
        Some(DefaultExpr::Literal("true".to_string()))
    );
    assert_eq!(columns[6].comment.as_deref(), Some("why not"));
}

#[test]
fn composite_keys_and_refs() {
    let out = import(
        r#"Table a {
  id integer [pk]
  region varchar(20) [pk]
}
Table b {
  id integer [pk]
  a_id integer
  a_region varchar(20)
}
Ref "fk_b_a": "b".("a_id", "a_region") > "a".("id", "region") [delete: restrict]
"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    // Composite PK: two pk-marked fields → one PK constraint with both cols.
    let a = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "a")
        .expect("a");
    let pks: Vec<_> = a
        .constraints
        .values()
        .filter(|c| c.kind == ConstraintKind::PrimaryKey)
        .collect();
    assert_eq!(pks.len(), 1);
    assert_eq!(pks[0].columns.len(), 2);

    let rel = out.diagram.relationships.values().next().expect("rel");
    assert_eq!(rel.column_pairs.len(), 2);
    assert_eq!(rel.constraint_name.as_deref(), Some("fk_b_a"));
    assert_eq!(
        rel.on_delete,
        Some(sqlly_diagram_model::ReferentialAction::Restrict)
    );
    // `>` puts the FK on the left side (b).
    assert_eq!(
        out.diagram.entity(rel.source_entity).expect("child").name,
        "b"
    );
}

#[test]
fn table_groups_notes_and_aliases() {
    let out = import(
        r#"Table users as U {
  id integer [pk]
}
Table posts {
  id integer [pk]
}
TableGroup "content" {
  users
  posts
}
Note 'remember to index'"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    assert_eq!(out.diagram.areas.len(), 1);
    let area = out.diagram.areas.values().next().expect("area");
    assert_eq!(area.name, "content");
    assert_eq!(area.members.len(), 2);
    assert_eq!(out.diagram.notes.len(), 1);
    assert_eq!(
        out.diagram.notes.values().next().expect("note").text,
        "remember to index"
    );

    // Alias round trips through the extension bag.
    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    let alias = out
        .diagram
        .extensions
        .get(
            sqlly_diagram_io::dbml::DBML_EXTENSION_NAMESPACE,
            &format!("alias.{}", users.id),
        )
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(alias.as_deref(), Some("U"));
}

#[test]
fn project_settings_preserved() {
    let out = import(
        r#"Project "P" {
  database_type: 'mssql'
  note: 'project note'
  owner: 'data team'
}"#,
        Dialect::Postgres,
    );
    assert_eq!(out.diagram.dialect, Dialect::SqlServer);
    assert_eq!(out.diagram.name, "P");
    let note = out
        .diagram
        .extensions
        .get(
            sqlly_diagram_io::dbml::DBML_EXTENSION_NAMESPACE,
            "project.note",
        )
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(note.as_deref(), Some("project note"));
    let owner = out
        .diagram
        .extensions
        .get(
            sqlly_diagram_io::dbml::DBML_EXTENSION_NAMESPACE,
            "project.owner",
        )
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(owner.as_deref(), Some("data team"));
}

#[test]
fn unknown_constructs_are_reported() {
    // A legacy Ref block and an unknown top-level item both report.
    let out = import(
        r#"Ref {
  a.id > b.id
}
Widget foo {
  x
}"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.len() >= 2,
        "both unknown constructs report: {errors:?}"
    );
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "dbml_unsupported_construct")
    );
}

#[test]
fn parse_errors_carry_line_col() {
    let out = import("Table ok {\n  id integer\n}\nTable\n", Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(!errors.is_empty());
    assert!(
        errors.iter().any(|d| d.line >= 4),
        "the broken Table is on line 4: {errors:?}"
    );
    assert_eq!(out.diagram.entities.len(), 1, "healthy tables survive");
}

#[test]
fn malformed_dbml_never_panics_by_hand() {
    let nasty = [
        "",
        "Table",
        "Table {",
        "Table t { id }",
        "Ref",
        "Ref : a > b",
        "Enum {",
        "TableGroup g {",
        "Note",
        "Project {",
        "Table t { id varchar( [default: ",
        "Table t { id integer [pk",
        "'''",
        "\"unclosed",
        "}}}",
        "$$$",
        "Table t { Note }",
        "Ref: t.( ) > u.(x)",
        "\u{0}\u{1}binary junk",
        "Table t { id integer [ref: > ] [default: ] }",
    ];
    for input in nasty {
        let out = import(input, Dialect::Postgres);
        let _ = dbml::emit_dbml(&out.diagram);
    }
}

// ---- emission --------------------------------------------------------------

#[test]
fn dbml_emission_is_deterministic_and_round_trips() {
    let (first, emitted, second) = round_trip(BASIC, Dialect::Postgres);
    assert_eq!(emitted.dbml, dbml::emit_dbml(&first.diagram).dbml);

    let shape_first = sql::shape(&first.diagram);
    let shape_second = sql::shape(&second.diagram);
    assert_eq!(
        shape_first, shape_second,
        "shape drifted:\n{}",
        emitted.dbml
    );

    let re_emitted = dbml::emit_dbml(&second.diagram).dbml;
    assert_eq!(emitted.dbml, re_emitted, "emission not idempotent");
}

#[test]
fn dbml_emission_order_and_quoting() {
    let out = import(BASIC, Dialect::Postgres);
    let emitted = dbml::emit_dbml(&out.diagram);
    // Project first, then enums, then tables.
    let project = emitted.dbml.find("Project").expect("project");
    let enum_pos = emitted.dbml.find("Enum").expect("enum");
    let table = emitted.dbml.find("Table").expect("table");
    assert!(project < enum_pos && enum_pos < table);
    assert!(emitted.dbml.contains(r#"database_type: 'postgres'"#));
    assert!(emitted.dbml.contains(r#""public"."users""#));
    assert!(emitted.dbml.contains(r#"as "U""#), "alias re-emitted");
    assert!(emitted.dbml.contains(r#"Note: 'user accounts'"#));
    assert!(
        emitted.dbml.contains(r#"Ref "fk""#) || emitted.dbml.contains("Ref"),
        "{}",
        emitted.dbml
    );
}

#[test]
fn dbml_emission_reports_non_representable_data() {
    // Views have no DBML form.
    let mut d = diagram(Dialect::Postgres, "");
    add_view(&mut d, "v1", "SELECT 1");
    let emitted = dbml::emit_dbml(&d);
    assert!(
        emitted
            .diagnostics
            .iter()
            .any(|dg| dg.code == "dbml_unsupported_construct"),
        "views report: {:?}",
        emitted.diagnostics
    );
    assert!(
        emitted.dbml.contains("Project"),
        "project header is emitted"
    );
    assert!(
        !emitted.dbml.contains("Table "),
        "no Table block for a view"
    );
}

#[test]
fn golden_dbml_emissions() {
    for (name, fallback, sample) in [
        ("dbml-basic.golden.dbml", Dialect::Postgres, BASIC),
        (
            "dbml-mysql-flat.golden.dbml",
            Dialect::MySql,
            r#"Table users {
  id int [pk, increment]
  email varchar(190) [not null, unique]
  role varchar(20) [default: 'member']
}

Table posts {
  id int [pk]
  user_id int [not null]
  title varchar(200) [not null]
}

Ref: posts.user_id > users.id
"#,
        ),
    ] {
        let out = import(sample, fallback);
        let emitted = dbml::emit_dbml(&out.diagram);
        match sqlly_testkit::golden::GoldenTest::compare(&emitted.dbml, golden(name)) {
            Ok(true) => {}
            Ok(false) => {
                panic!("golden mismatch in {name} (run with SQLLY_UPDATE_GOLDEN=1 to refresh)")
            }
            Err(err) => panic!("golden {name} unreadable: {err} (run with SQLLY_UPDATE_GOLDEN=1)"),
        }
    }
}

// ---- property tests ----------------------------------------------------------

proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    #[test]
    fn malformed_dbml_never_panics(input in any::<String>()) {
        let out = import(&input, Dialect::MySql);
        let _ = dbml::emit_dbml(&out.diagram);
    }

    #[test]
    fn dbml_model_round_trips(spec in support::arb_model_spec(Dialect::Postgres)) {
        // CHECK constraints have no DBML form; the subset excludes them.
        let mut spec = spec;
        spec.check = None;
        let diagram = support::build_diagram(spec, Dialect::Postgres);
        let emitted = dbml::emit_dbml(&diagram);
        let reimported = dbml::import_dbml(
            &emitted.dbml,
            Dialect::Postgres,
            sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
            "rt",
            &mut seeded_ids(),
            None,
        );
        prop_assert_eq!(sql::shape(&diagram), sql::shape(&reimported.diagram));
        let re_emitted = dbml::emit_dbml(&reimported.diagram).dbml;
        prop_assert_eq!(emitted.dbml, re_emitted);
    }
}

/// Adds a view entity (model API only).
fn add_view(d: &mut sqlly_diagram_model::Diagram, name: &str, definition: &str) {
    use sqlly_diagram_model::{Entity, EntityId, EntityKind, SchemaId};
    let schema = *d.schemas.keys().next().expect("schema");
    let id = EntityId::from(uuid::Uuid::from_u128(0x71E4));
    d.entities.insert(
        id,
        Entity {
            id,
            schema: SchemaId::from(schema.as_uuid()),
            kind: EntityKind::View,
            name: name.to_string(),
            columns: Vec::new(),
            column_data: Default::default(),
            constraints: Default::default(),
            indexes: Default::default(),
            comment: None,
            definition: Some(definition.to_string()),
            source_identity: None,
        },
    );
}

#[test]
fn many_to_many_refs_resolve_and_round_trip() {
    let input = r#"Table posts {
  id integer [pk]
}
Table tags {
  id integer [pk]
}
Ref "posts_tags": posts.id <> tags.id
"#;
    let out = import(input, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    assert_eq!(out.diagram.relationships.len(), 1);
    let rel = out.diagram.relationships.values().next().unwrap();
    assert_eq!(rel.kind, sqlly_diagram_model::RelationshipKind::Logical);
    assert_eq!(rel.cardinality, Cardinality::ManyToMany);
    assert_eq!(rel.constraint_name.as_deref(), Some("posts_tags"));
    // No FK constraint should be attached to either table for M:N.
    for entity in out.diagram.entities.values() {
        assert!(
            !entity
                .constraints
                .values()
                .any(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }))
        );
    }
    // Round-trips cleanly with `<>`.
    let emitted = dbml::emit_dbml(&out.diagram);
    assert!(emitted.dbml.contains("<>"), "{}", emitted.dbml);
    let reimported = import(&emitted.dbml, Dialect::Postgres);
    assert_eq!(sql::shape(&out.diagram), sql::shape(&reimported.diagram));
}

#[test]
fn inline_one_to_many_places_fk_on_child_not_parent() {
    let input = r#"Table users {
  id int [pk, ref: < orders.user_id]
}
Table orders {
  id int [pk]
  user_id int [not null]
}
"#;
    let out = import(input, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");

    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .unwrap();
    let orders = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "orders")
        .unwrap();

    // FK must live on `orders`, referencing `users.id` (never inverted!).
    assert!(
        !users
            .constraints
            .values()
            .any(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. })),
        "users must NOT hold the FK"
    );
    let fk = orders
        .constraints
        .values()
        .find(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }))
        .expect("orders must hold the FK");
    let user_id_col = orders
        .column_data
        .values()
        .find(|c| c.name == "user_id")
        .unwrap()
        .id;
    let users_id_col = users
        .column_data
        .values()
        .find(|c| c.name == "id")
        .unwrap()
        .id;
    assert_eq!(fk.columns, vec![user_id_col]);
    match &fk.kind {
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            ..
        } => {
            assert_eq!(*ref_entity, users.id);
            assert_eq!(*ref_columns, vec![users_id_col]);
        }
        _ => unreachable!(),
    }
    let rel = out.diagram.relationships.values().next().unwrap();
    assert_eq!(rel.source_entity, orders.id);
    assert_eq!(rel.target_entity, users.id);
}

#[test]
fn composite_pk_unique_and_single_col_indexes_round_trip() {
    let input = r#"Table memberships {
  tenant_id integer [not null]
  user_id integer [not null]
  email varchar(255) [not null]
  indexes {
    (tenant_id, user_id) [pk]
    email [unique]
  }
}
"#;
    let out = import(input, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    let table = out.diagram.entities.values().next().unwrap();
    let pk = table
        .constraints
        .values()
        .find(|c| c.kind == ConstraintKind::PrimaryKey)
        .expect("composite pk");
    assert_eq!(pk.columns.len(), 2);
    assert_eq!(table.indexes.len(), 1);
    assert!(table.indexes.values().next().unwrap().unique);

    // Also test emitting a model with a composite Unique constraint.
    let mut d = diagram(Dialect::Postgres, "public");
    let t = support::add_table(
        &mut d,
        "pairs",
        &[
            ("a", "integer", false),
            ("b", "integer", false),
            ("c", "text", false),
        ],
    );
    let cols = support::column_ids(&d, t);
    support::add_pk(&mut d, t, &[cols[0], cols[1]]);
    support::add_unique(&mut d, t, &[cols[1], cols[2]]);
    let emitted = dbml::emit_dbml(&d);
    assert!(
        emitted.dbml.contains(r#"("a", "b") [pk"#),
        "composite PK emitted:\n{}",
        emitted.dbml
    );
    assert!(
        emitted
            .dbml
            .contains(r#"("b", "c") [name: 'uq_pairs', unique]"#),
        "composite Unique emitted:\n{}",
        emitted.dbml
    );
}

#[test]
fn emits_one_to_one_logical_and_dependency_relationships() {
    use sqlly_diagram_model::{Provenance, Relationship, RelationshipId, RelationshipKind};
    let mut d = diagram(Dialect::Postgres, "public");
    let users = support::add_table(&mut d, "users", &[("id", "integer", false)]);
    let profiles = support::add_table(
        &mut d,
        "profiles",
        &[("id", "integer", false), ("user_id", "integer", false)],
    );
    let u_cols = support::column_ids(&d, users);
    let p_cols = support::column_ids(&d, profiles);
    support::add_fk(
        &mut d,
        profiles,
        &[p_cols[1]],
        users,
        &[u_cols[0]],
        None,
        None,
    );
    // Change FK relationship cardinality to OneToOne.
    d.relationships.values_mut().next().unwrap().cardinality = Cardinality::OneToOne;
    // Add a Dependency relationship.
    let dep_id = RelationshipId::from(uuid::Uuid::from_u128(0xDEDE));
    d.relationships.insert(
        dep_id,
        Relationship {
            id: dep_id,
            source_entity: profiles,
            target_entity: users,
            column_pairs: Vec::new(),
            kind: RelationshipKind::Dependency,
            cardinality: Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );

    let emitted = dbml::emit_dbml(&d);
    assert!(
        emitted.dbml.contains(" - "),
        "OneToOne uses `-` operator:\n{}",
        emitted.dbml
    );
    assert!(
        emitted.dbml.contains("// dependency:"),
        "Dependency emitted as comment:\n{}",
        emitted.dbml
    );
}

#[test]
fn default_expressions_with_operators_and_multiline_strings_round_trip() {
    let mut d = diagram(Dialect::Postgres, "public");
    let t = support::add_table(&mut d, "calc", &[("val", "integer", false)]);
    let cols = support::column_ids(&d, t);
    support::set_column(&mut d, t, cols[0], |c| {
        c.default = Some(DefaultExpr::Expression(
            "price * qty + 1 / 2::int = 0".to_string(),
        ));
    });
    let emitted = dbml::emit_dbml(&d);
    assert!(
        emitted
            .dbml
            .contains("default: `price * qty + 1 / 2::int = 0`"),
        "expression default wrapped in backticks:\n{}",
        emitted.dbml
    );
    let reimported = import(&emitted.dbml, Dialect::Postgres);
    let col = reimported
        .diagram
        .entities
        .values()
        .next()
        .unwrap()
        .column_data
        .values()
        .next()
        .unwrap();
    assert_eq!(
        col.default,
        Some(DefaultExpr::Expression(
            "price * qty + 1 / 2::int = 0".to_string()
        ))
    );

    // Multiline triple-quoted strings '''...'''.
    let multi = r#"Table docs {
  id integer [pk, note: '''first line
second line''']
  Note: '''table
multiline
note'''
}
Note '''top
level
note'''
"#;
    let out = import(multi, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    let docs = out.diagram.entities.values().next().unwrap();
    assert_eq!(docs.comment.as_deref(), Some("table\nmultiline\nnote"));
    let id_col = docs.column_data.values().next().unwrap();
    assert_eq!(id_col.comment.as_deref(), Some("first line\nsecond line"));
    assert_eq!(
        out.diagram.notes.values().next().unwrap().text,
        "top\nlevel\nnote"
    );
}

#[test]
fn schema_qualified_enum_preserves_schema() {
    let input = r#"Enum "billing"."invoice_state" {
  "open"
  "paid"
}
Table "billing"."invoices" {
  "id" integer [pk]
  "state" "billing"."invoice_state" [not null]
}
"#;
    let out = import(input, Dialect::Postgres);
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "errors: {errors:?}");
    let ty = out.diagram.custom_types.values().next().unwrap();
    let schema_name = ty
        .schema
        .and_then(|sid| out.diagram.schemas.get(&sid))
        .map(|s| s.name.as_str());
    assert_eq!(schema_name, Some("billing"));
    let emitted = dbml::emit_dbml(&out.diagram);
    assert!(
        emitted.dbml.contains(r#"Enum "billing"."invoice_state""#),
        "{}",
        emitted.dbml
    );
    let reimported = import(&emitted.dbml, Dialect::Postgres);
    assert_eq!(sql::shape(&out.diagram), sql::shape(&reimported.diagram));
}

#[test]
fn diagnostics_report_exact_token_line_duplicate_policy_and_limits() {
    // Error on line 4 inside a Table starting on line 1 must report line 4, not line 1.
    let src = "Table items {\n  id integer [pk]\n  name text\n  broken\n}\n";
    let out = import(src, Dialect::Postgres);
    let err = out
        .diagnostics
        .iter()
        .find(|d| d.severity == DiagnosticSeverity::Error)
        .expect("parse error");
    assert_eq!(err.line, 4, "must point at offending line 4, got {err:?}");

    // Duplicate column detection uses dialect policy: Postgres is case-sensitive,
    // MySQL is case-insensitive.
    let case_src = "Table t {\n  \"Id\" int\n  \"id\" int\n}\n";
    let pg = import(case_src, Dialect::Postgres);
    assert_eq!(
        pg.diagram.entities.values().next().unwrap().columns.len(),
        2
    );
    let mysql = import(case_src, Dialect::MySql);
    assert_eq!(
        mysql
            .diagram
            .entities
            .values()
            .next()
            .unwrap()
            .columns
            .len(),
        1
    );
    assert!(
        mysql
            .diagnostics
            .iter()
            .any(|d| d.code == "dbml_duplicate_field" && d.line == 3)
    );

    // Duplicate table detection.
    let dup_tbl = "Table Users {\n  id int\n}\nTable users {\n  id int\n}\n";
    let mysql_dup = import(dup_tbl, Dialect::MySql);
    assert_eq!(mysql_dup.diagram.entities.len(), 1);
    assert!(
        mysql_dup
            .diagnostics
            .iter()
            .any(|d| d.code == "dbml_duplicate_table" && d.line == 4)
    );

    // Size limit enforcement.
    let limited = dbml::import_dbml_with_limit(
        BASIC,
        Dialect::Postgres,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "too_big",
        &mut seeded_ids(),
        None,
        32,
    );
    assert!(
        limited
            .diagnostics
            .iter()
            .any(|d| d.code == "dbml_input_too_large")
    );
    assert!(limited.diagram.entities.is_empty());

    // Deeply nested settings brackets fail cleanly instead of overflowing stack.
    let deep = format!(
        "Table t {{ id int {} {} }}",
        "[ref: > t.id ".repeat(100),
        "]".repeat(100)
    );
    let deep_out = import(&deep, Dialect::Postgres);
    assert!(
        deep_out
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
    );
}

#[test]
fn sync_dbml_preserves_stable_ids_and_layout() {
    use sqlly_diagram_model::{LogicalPx, Point, Rgba8, Size};

    let mut existing = import(BASIC, Dialect::Postgres).diagram;
    // Attach layout geometry, colors, waypoints, and a view (non-DBML construct).
    let users_id = existing
        .entities
        .values()
        .find(|e| e.name == "users")
        .unwrap()
        .id;
    let posts_id = existing
        .entities
        .values()
        .find(|e| e.name == "posts")
        .unwrap()
        .id;
    let users_pos = Point::new(LogicalPx(1600), LogicalPx(800));
    let users_size = Size::new(LogicalPx(3200), LogicalPx(1600));
    let users_color = Rgba8::new(10, 20, 30, 255);
    existing.layout.positions.insert(users_id, users_pos);
    existing.layout.sizes.insert(users_id, users_size);
    existing.layout.entity_colors.insert(users_id, users_color);
    existing.layout.z_order = vec![posts_id, users_id];

    let rel_id = *existing.relationships.keys().next().unwrap();
    let wp = vec![Point::new(LogicalPx(400), LogicalPx(200))];
    existing.layout.edge_waypoints.insert(rel_id, wp.clone());

    let schema_ids_before: Vec<_> = existing.schemas.keys().copied().collect();
    let users_col_id = existing.entities[&users_id]
        .column_data
        .values()
        .find(|c| c.name == "email")
        .unwrap()
        .id;
    let users_pk_id = existing.entities[&users_id]
        .constraints
        .values()
        .find(|c| c.kind == ConstraintKind::PrimaryKey)
        .unwrap()
        .id;
    let enum_id = *existing.custom_types.keys().next().unwrap();
    let area_id = *existing.areas.keys().next().unwrap();
    let note_id = *existing.notes.keys().next().unwrap();

    // Add a non-DBML view to verify it is preserved with a diagnostic.
    add_view(&mut existing, "active_users", "SELECT id FROM users");

    // Edit emitted DBML: add a column to `users` and add a new table `comments`.
    let mut edited = dbml::emit_dbml(&existing).dbml;
    edited = edited.replace(
        "  \"email\" varchar(255) [not null, unique]\n",
        "  \"email\" varchar(255) [not null, unique]\n  \"bio\" text\n",
    );
    edited.push_str("\nTable \"public\".\"comments\" {\n  \"id\" integer [pk]\n}\n");

    let synced = dbml::sync_dbml_with_ids(&existing, &edited, &mut seeded_ids());
    let errors: Vec<_> = synced
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "sync errors: {errors:?}");

    // Every surviving ID is preserved verbatim.
    assert_eq!(synced.diagram.id, existing.id);
    for sid in &schema_ids_before {
        assert!(synced.diagram.schemas.contains_key(sid));
    }
    assert!(synced.diagram.entities.contains_key(&users_id));
    assert!(synced.diagram.entities.contains_key(&posts_id));
    assert!(
        synced.diagram.entities[&users_id]
            .column_data
            .contains_key(&users_col_id)
    );
    assert!(
        synced.diagram.entities[&users_id]
            .constraints
            .contains_key(&users_pk_id)
    );
    assert!(synced.diagram.relationships.contains_key(&rel_id));
    assert!(synced.diagram.custom_types.contains_key(&enum_id));
    assert!(synced.diagram.areas.contains_key(&area_id));
    assert!(synced.diagram.notes.contains_key(&note_id));

    // Layout positions, sizes, colors, waypoints, z_order preserved.
    assert_eq!(
        synced.diagram.layout.positions.get(&users_id),
        Some(&users_pos)
    );
    assert_eq!(
        synced.diagram.layout.sizes.get(&users_id),
        Some(&users_size)
    );
    assert_eq!(
        synced.diagram.layout.entity_colors.get(&users_id),
        Some(&users_color)
    );
    assert_eq!(synced.diagram.layout.edge_waypoints.get(&rel_id), Some(&wp));
    assert_eq!(synced.diagram.layout.z_order, vec![posts_id, users_id]);

    // Diff counts reflect the edits accurately.
    assert_eq!(synced.diff.entities_added, 1);
    assert_eq!(synced.diff.entities_updated, 3);
    assert_eq!(synced.diff.entities_removed, 0);
    assert_eq!(synced.diff.columns_added, 2); // bio + comments.id

    // Preserved view survived with a warning diagnostic, and synced diagram is model-valid.
    assert!(
        synced
            .diagram
            .entities
            .values()
            .any(|e| e.name == "active_users" && e.kind == sqlly_diagram_model::EntityKind::View)
    );
    assert!(
        synced
            .diagnostics
            .iter()
            .any(|d| d.code == "dbml_unsupported_construct")
    );
    let val_errors: Vec<_> = sqlly_diagram_model::validate(&synced.diagram)
        .into_iter()
        .filter(|d| d.severity == sqlly_diagram_model::Severity::Error)
        .collect();
    assert!(val_errors.is_empty(), "validation errors: {val_errors:?}");
}
