use sqlly_diagram_model::{
    Cardinality, DiagramId, Dialect, EnforcementMeta, Index, IndexKey, LogicalPx, Point,
    Provenance, Relationship, RelationshipKind,
};

use super::resolve::{remove_column, remove_table};
use super::*;
use crate::dto::{
    ImportedColumn, ImportedConstraint, ImportedConstraintKind, ImportedReference, ImportedTable,
    MetadataCoverage, SourceProvenance,
};
use crate::result::ImportDiagnostics;
use crate::scope::CatalogRef;

fn column(spec: &str, ordinal: u32) -> ImportedColumn {
    let (name, raw_type) = spec.split_once(' ').expect("name and type");
    let (raw_type, nullable) = match raw_type.strip_suffix('?') {
        Some(raw_type) => (raw_type, true),
        None => (raw_type, false),
    };
    ImportedColumn {
        name: name.to_owned(),
        ordinal,
        normalized_type: raw_type.to_owned(),
        raw_type: raw_type.to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable,
        default: None,
        generation: None,
        collation: None,
        comment: None,
        source_line: None,
    }
}

/// A table keyed on its first column, with `(column, parent)` foreign keys
/// to the parent's `id`.
fn table(name: &str, columns: &[&str], parents: &[(&str, &str)]) -> ImportedTable {
    let constraint = |kind, name: String, column: String, references| ImportedConstraint {
        name: Some(name),
        kind,
        columns: vec![column],
        references,
        expression: None,
        on_delete: None,
        on_update: None,
        enforcement: EnforcementMeta::default(),
        source_line: None,
    };
    let columns: Vec<ImportedColumn> = (1..).zip(columns).map(|(n, c)| column(c, n)).collect();
    let mut constraints = vec![constraint(
        ImportedConstraintKind::PrimaryKey,
        format!("PK_{name}"),
        columns[0].name.clone(),
        None,
    )];
    for (child, parent) in parents {
        constraints.push(constraint(
            ImportedConstraintKind::ForeignKey,
            format!("FK_{name}_{parent}"),
            (*child).to_owned(),
            Some(ImportedReference {
                table: format!("public.{parent}"),
                columns: vec!["id".into()],
            }),
        ));
    }
    ImportedTable {
        schema: Some("public".into()),
        name: name.to_owned(),
        provenance: SourceProvenance {
            provider_id: None,
            qualified_name: format!("public.{name}"),
            fingerprint: [0; 32],
            source_line: None,
        },
        columns,
        constraints,
        indexes: Vec::new(),
        comment: None,
        coverage: MetadataCoverage::Complete,
    }
}

fn import(tables: Vec<ImportedTable>) -> ImportResult {
    ImportResult::new(
        CatalogRef::new(Dialect::Postgres, "shop"),
        tables,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn shop() -> Vec<ImportedTable> {
    vec![
        table("users", &["id integer", "email character varying?"], &[]),
        table(
            "orders",
            &["id integer", "user_id integer", "total numeric"],
            &[("user_id", "users")],
        ),
    ]
}

fn imported(tables: Vec<ImportedTable>) -> Diagram {
    let id = DiagramId::new(Uuid::from_u128(7));
    materialize_diagram(&import(tables), id, "shop").diagram
}

fn live(tables: Vec<ImportedTable>, design: &Diagram) -> Diagram {
    live_diagram(&import(tables), design).expect("same engine")
}

fn entity<'a>(diagram: &'a mut Diagram, name: &str) -> &'a mut Entity {
    diagram
        .entities
        .values_mut()
        .find(|e| e.name == name)
        .expect("table")
}

fn field<'a>(diagram: &'a mut Diagram, table: &str, name: &str) -> &'a mut Column {
    entity(diagram, table)
        .column_data
        .values_mut()
        .find(|c| c.name == name)
        .expect("column")
}

fn id_of(diagram: &mut Diagram, table: &str, name: &str) -> (EntityId, ColumnId) {
    (entity(diagram, table).id, field(diagram, table, name).id)
}

fn take_all(comparison: &Comparison) -> BTreeMap<usize, Decision> {
    (0..comparison.changes.len())
        .map(|index| (index, Decision::TakeDatabase))
        .collect()
}

#[test]
fn an_untouched_design_has_nothing_to_say() {
    let base = imported(shop());
    let found = compare(Some(&base), &base, &live(shop(), &base));
    assert_eq!(found.changes, Vec::new());
    assert_eq!(found.by_hand, Vec::new());
}

#[test]
fn renames_are_renames_and_never_drop_and_add() {
    let base = imported(shop());
    let mut design = base.clone();
    entity(&mut design, "users").name = "people".into();
    field(&mut design, "people", "email").name = "mail".into();
    let database = live(shop(), &design);
    // With the import remembered, and with only the derived ids to go by.
    for base in [Some(&base), None] {
        let found = compare(base, &design, &database);
        assert_eq!(found.changes.len(), 2, "{:?}", found.changes);
        assert!(found.changes.iter().all(|c| c.side == Side::Design));
        assert!(matches!(&found.changes[0].what,
            What::TableName { live, design } if live == "users" && design == "people"));
        assert!(matches!(&found.changes[1].what,
            What::ColumnName { live, design, .. } if live == "email" && design == "mail"));
        assert!(!found.changes.iter().any(SchemaChange::drops_data));
    }
}

#[test]
fn a_rename_that_was_already_run_is_settled() {
    let base = imported(shop());
    let mut design = base.clone();
    entity(&mut design, "users").name = "people".into();
    let mut tables = shop();
    tables[0].name = "people".into();
    tables[1].constraints[1].references = Some(ImportedReference {
        table: "public.people".into(),
        columns: vec!["id".into()],
    });
    let database = live(tables, &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes, Vec::new());
    let next = resolve(Some(&base), &design, &database, &found, &BTreeMap::new());
    assert_eq!(next.design, design);
    assert!(next.base.entities.values().any(|e| e.name == "people"));
    assert_eq!(
        compare(Some(&next.base), &design, &database).changes,
        Vec::new()
    );
}

#[test]
fn a_refresh_takes_the_database_and_keeps_the_design() {
    let base = imported(shop());
    let mut design = base.clone();
    let (users, email) = id_of(&mut design, "users", "email");
    let (orders, total) = id_of(&mut design, "orders", "total");
    field(&mut design, "users", "email").name = "mail".into();
    field(&mut design, "users", "mail").raw_type = "text".into();
    let at = Point {
        x: LogicalPx(4_000),
        y: LogicalPx(80),
    };
    design.layout.positions.insert(users, at);

    let mut tables = shop();
    tables[0].columns.push(column("born date?", 3));
    tables[1].columns[2] = column("total bigint", 3);
    tables.push(table("tags", &["id integer"], &[]));
    let database = live(tables, &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.count(Side::Database), 3, "{:?}", found.changes);
    assert_eq!(found.count(Side::Design), 2);

    let next = resolve(Some(&base), &design, &database, &found, &take_all(&found));
    assert_eq!(next.added.len(), 1);
    let kept = &next.design.entities[&users];
    assert_eq!(kept.column_data[&email].name, "mail");
    assert_eq!(kept.column_data[&email].raw_type, "text");
    assert_eq!(kept.columns.len(), 3);
    assert_eq!(next.design.layout.positions[&users], at);
    assert_eq!(
        next.design.entities[&orders].column_data[&total].raw_type,
        "bigint"
    );
    // Only the design's own changes are left.
    let after = compare(Some(&next.base), &next.design, &database);
    assert_eq!(after.changes.len(), 2, "{:?}", after.changes);
    assert!(after.changes.iter().all(|c| c.side == Side::Design));
    assert!(
        !sqlly_diagram_model::validate(&next.design)
            .iter()
            .any(|d| d.severity == sqlly_diagram_model::Severity::Error)
    );
}

#[test]
fn a_declined_database_change_never_becomes_a_drop() {
    let base = imported(shop());
    let mut tables = shop();
    tables[0].columns.push(column("born date?", 3));
    tables.push(table("tags", &["id integer"], &[]));
    let database = live(tables, &base);
    let found = compare(Some(&base), &base, &database);
    for decision in [None, Some(Decision::KeepDesign)] {
        let decisions: BTreeMap<usize, Decision> = decision
            .into_iter()
            .flat_map(|d| (0..found.changes.len()).map(move |i| (i, d)))
            .collect();
        let next = resolve(Some(&base), &base, &database, &found, &decisions);
        let after = compare(Some(&next.base), &next.design, &database);
        assert_eq!(after.changes, found.changes);
        assert!(after.changes.iter().all(|c| c.side == Side::Database));
    }
}

#[test]
fn a_drop_needs_proof_that_the_design_once_had_it() {
    let base = imported(shop());
    let mut design = base.clone();
    let (orders, total) = id_of(&mut design, "orders", "total");
    remove_column(&mut design, orders, total);
    let database = live(shop(), &design);

    let known = compare(Some(&base), &design, &database);
    assert_eq!(known.changes.len(), 1);
    assert_eq!(known.changes[0].side, Side::Design);
    assert!(known.changes[0].drops_data());

    let unknown = compare(None, &design, &database);
    assert_eq!(unknown.changes.len(), 1);
    assert_eq!(unknown.changes[0].side, Side::Database);
    // Not taking it leaves no trace of a drop in the first base.
    let next = resolve(None, &design, &database, &unknown, &BTreeMap::new());
    let after = compare(Some(&next.base), &design, &database);
    assert_eq!(after.changes[0].side, Side::Database);
}

#[test]
fn a_dropped_table_that_changed_in_the_database_is_a_question() {
    let base = imported(shop());
    let mut design = base.clone();
    let (orders, _) = id_of(&mut design, "orders", "id");
    remove_table(&mut design, orders);

    let same = compare(Some(&base), &design, &live(shop(), &design));
    assert_eq!(same.changes.len(), 1, "{:?}", same.changes);
    assert_eq!(same.changes[0].side, Side::Design);

    let mut tables = shop();
    tables[1].columns.push(column("note text?", 4));
    let moved = compare(Some(&base), &design, &live(tables, &design));
    assert_eq!(moved.changes[0].side, Side::Conflict);
}

#[test]
fn both_sides_changing_one_type_is_a_conflict_with_two_ways_out() {
    let base = imported(shop());
    let mut design = base.clone();
    field(&mut design, "orders", "total").raw_type = "bigint".into();
    let mut tables = shop();
    tables[1].columns[2] = column("total text", 3);
    let database = live(tables, &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].side, Side::Conflict);

    let keep = BTreeMap::from([(0, Decision::KeepDesign)]);
    let next = resolve(Some(&base), &design, &database, &found, &keep);
    assert_eq!(next.design, design);
    let after = compare(Some(&next.base), &next.design, &database);
    assert_eq!(after.changes[0].side, Side::Design);

    let next = resolve(Some(&base), &design, &database, &found, &take_all(&found));
    assert_eq!(
        compare(Some(&next.base), &next.design, &database).changes,
        Vec::new()
    );
}

#[test]
fn a_length_the_bulk_read_cannot_see_is_the_designs_change_until_proven() {
    let base = imported(shop());
    let mut design = base.clone();
    field(&mut design, "users", "email").raw_type = "varchar(80)".into();
    let database = live(shop(), &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes.len(), 1);
    assert_eq!(found.changes[0].side, Side::Design);
    // The next base does not pretend to know it was applied.
    let mut next = resolve(Some(&base), &design, &database, &found, &BTreeMap::new()).base;
    assert_eq!(
        compare(Some(&next), &design, &database).changes,
        found.changes
    );
    mark_applied(&mut next, &design, &found.changes[0]);
    assert_eq!(compare(Some(&next), &design, &database).changes, Vec::new());
}

#[test]
fn a_drawn_foreign_key_a_new_table_and_an_index_are_design_changes() {
    let base = imported(vec![
        table("users", &["id integer"], &[]),
        table("orders", &["id integer", "user_id integer"], &[]),
    ]);
    let mut design = base.clone();
    let (users, user_id) = id_of(&mut design, "users", "id");
    let (orders, child) = id_of(&mut design, "orders", "user_id");
    let drawn = RelationshipId::new(Uuid::from_u128(99));
    design.relationships.insert(
        drawn,
        Relationship {
            id: drawn,
            source_entity: orders,
            target_entity: users,
            column_pairs: vec![(child, user_id)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );
    let index = IndexId::new(Uuid::from_u128(98));
    entity(&mut design, "orders").indexes.insert(
        index,
        Index {
            id: index,
            name: "ix_user".into(),
            method: None,
            keys: vec![IndexKey {
                column: Some(child),
                direction: None,
                expression: None,
            }],
            includes: Vec::new(),
            predicate: None,
            unique: false,
            vendor_properties: Default::default(),
        },
    );
    let database = live(
        vec![
            table("users", &["id integer"], &[]),
            table("orders", &["id integer", "user_id integer"], &[]),
        ],
        &design,
    );
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes.len(), 2, "{:?}", found.changes);
    assert!(found.changes.iter().all(|c| c.side == Side::Design));
    assert!(matches!(
        found.changes[1].what,
        What::ForeignKey {
            in_design: true,
            ..
        }
    ));
}

#[test]
fn a_new_table_under_a_renamed_tables_old_name_does_not_steal_it() {
    let base = imported(shop());
    let mut design = base.clone();
    entity(&mut design, "users").name = "people".into();
    let mut fresh = entity(&mut design, "orders").clone();
    fresh.id = EntityId::new(Uuid::from_u128(5));
    fresh.name = "users".into();
    fresh.columns.clear();
    fresh.column_data.clear();
    fresh.constraints.clear();
    design.entities.insert(fresh.id, fresh);
    let found = compare(Some(&base), &design, &live(shop(), &design));
    assert_eq!(found.changes.len(), 2, "{:?}", found.changes);
    assert_eq!(found.changes[0].what, What::Table { in_design: true });
    assert!(matches!(&found.changes[1].what,
        What::TableName { live, design } if live == "users" && design == "people"));
}

#[test]
fn another_engine_is_refused() {
    let mut design = imported(shop());
    design.dialect = Dialect::MySql;
    assert_eq!(
        live_diagram(&import(shop()), &design),
        Err(CompareError::DialectMismatch)
    );
}

#[test]
fn only_proven_type_changes_count_as_safe() {
    for (from, to) in [
        ("int", "bigint"),
        ("varchar(10)", "character varying(20)"),
        ("numeric(10,2)", "decimal(12, 2)"),
        ("varchar(10)", "text"),
    ] {
        assert!(is_widening(from, to), "{from} to {to}");
    }
    for (from, to) in [
        ("bigint", "int"),
        ("varchar(20)", "varchar(10)"),
        ("varchar", "varchar(10)"),
        ("numeric(10,2)", "numeric(10,4)"),
        ("text", "integer"),
        ("enum('a','b')", "enum('a')"),
    ] {
        assert!(!is_widening(from, to), "{from} to {to}");
    }
}

#[test]
fn long_names_stay_short_and_distinct() {
    let a = short_name(&format!("{}a", "é".repeat(80)));
    let b = short_name(&format!("{}b", "é".repeat(80)));
    assert!(a.len() <= 60 && b.len() <= 60);
    assert_ne!(a, b);
}

#[test]
fn a_type_the_bulk_read_spells_another_way_is_not_a_difference() {
    for (known, live) in [
        ("text[]", "ARRAY"),
        ("varchar(50)[]", "ARRAY"),
        ("mood", "USER-DEFINED"),
        ("app.mood", "USER-DEFINED"),
        ("int unsigned", "int"),
        ("int(10) unsigned zerofill", "int"),
        ("boolean", "tinyint"),
        ("bigserial", "bigint"),
        ("double precision", "double"),
        ("rowversion", "timestamp"),
    ] {
        assert!(same_live_type(known, live), "{known} is read as {live}");
    }
    for (known, live) in [
        ("text", "ARRAY"),
        ("integer", "USER-DEFINED"),
        ("text[]", "USER-DEFINED"),
        ("float", "double"),
        ("tinyint", "boolean"),
        ("int unsigned", "bigint"),
    ] {
        assert!(!same_live_type(known, live), "{known} is not {live}");
    }
}

#[test]
fn a_drawn_key_column_cannot_be_null_whatever_its_box_says() {
    let base = imported(shop());
    let mut design = base.clone();
    let (_, id) = id_of(&mut design, "users", "id");
    field(&mut design, "users", "id").nullable = true;
    let now = live(shop(), &design);
    assert!(compare(Some(&base), &design, &now).changes.is_empty());

    let users = entity(&mut design, "users");
    users.constraints.clear();
    let found = compare(Some(&base), &design, &now);
    assert!(
        found.changes.iter().any(|c| c.side == Side::Design
            && c.what
                == What::ColumnNull {
                    column: id,
                    design_nullable: true
                }),
        "{:?}",
        found.changes
    );
}

#[test]
fn a_changed_delete_rule_is_a_change_until_the_database_has_it() {
    use sqlly_diagram_model::ReferentialAction;
    let mut base = imported(shop());
    let mut design = base.clone();
    let now = live(shop(), &design);
    let key = design
        .relationships
        .values_mut()
        .next()
        .expect("a foreign key");
    key.on_delete = Some(ReferentialAction::Cascade);
    let found = compare(Some(&base), &design, &now);
    assert_eq!(found.changes.len(), 1, "{:?}", found.changes);
    assert_eq!(found.changes[0].side, Side::Design);
    assert!(matches!(
        found.changes[0].what,
        What::ForeignKeyRules { .. }
    ));
    mark_applied(&mut base, &design, &found.changes[0]);
    assert!(compare(Some(&base), &design, &now).changes.is_empty());
}

#[test]
fn no_action_is_a_change_where_the_last_rule_is_not_known() {
    use sqlly_diagram_model::ReferentialAction;
    let mut base = imported(shop());
    let mut design = base.clone();
    let now = live(shop(), &design);
    assert!(compare(Some(&base), &design, &now).changes.is_empty());
    for on_update in [false, true] {
        for key in design.relationships.values_mut() {
            let rule = if on_update {
                &mut key.on_update
            } else {
                &mut key.on_delete
            };
            *rule = Some(ReferentialAction::NoAction);
        }
        let found = compare(Some(&base), &design, &now);
        assert_eq!(found.changes.len(), 1, "{:?}", found.changes);
        assert_eq!(found.changes[0].side, Side::Design);
        assert!(matches!(
            found.changes[0].what,
            What::ForeignKeyRules { .. }
        ));
        mark_applied(&mut base, &design, &found.changes[0]);
        assert!(compare(Some(&base), &design, &now).changes.is_empty());
    }
}

#[test]
fn a_default_and_a_type_are_proven_one_at_a_time() {
    let base = imported(shop());
    let mut design = base.clone();
    let email = field(&mut design, "users", "email");
    email.default = Some(DefaultExpr::Literal("'none'".into()));
    email.raw_type = "varchar(80)".into();
    let database = live(shop(), &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes.len(), 2, "{:?}", found.changes);
    for applied in &found.changes {
        let mut next = base.clone();
        mark_applied(&mut next, &design, applied);
        let left = compare(Some(&next), &design, &database).changes;
        assert_eq!(left.len(), 1, "{applied:?} leaves {left:?}");
        assert_ne!(left[0].what, applied.what);
        assert_eq!(left[0].side, Side::Design);
    }
}

#[test]
fn a_column_dropped_on_both_sides_is_forgotten_while_other_changes_wait() {
    let base = imported(shop());
    let mut design = base.clone();
    let (orders, total) = id_of(&mut design, "orders", "total");
    remove_column(&mut design, orders, total);
    // The script ran, and the database has something new the user leaves open.
    let mut tables = shop();
    tables[1].columns.pop();
    tables[0].columns.push(column("born date?", 3));
    let database = live(tables.clone(), &design);
    let found = compare(Some(&base), &design, &database);
    assert_eq!(found.changes.len(), 1, "{:?}", found.changes);
    let next = resolve(Some(&base), &design, &database, &found, &BTreeMap::new());
    assert_eq!(next.design, design);
    assert_eq!(
        compare(Some(&next.base), &design, &database).changes,
        found.changes
    );

    // Somebody adds the column again.
    tables[1].columns.push(column("total numeric", 3));
    let database = live(tables, &design);
    let after = compare(Some(&next.base), &design, &database);
    assert_eq!(after.changes.len(), 2, "{:?}", after.changes);
    assert!(after.changes.iter().all(|c| c.side == Side::Database));
}

#[test]
fn an_open_conflict_stays_one_when_the_base_moves_on() {
    let base = imported(shop());
    // The same column and the same table made on both sides, with other types.
    let mut ours = shop();
    ours[0].columns.push(column("born date?", 3));
    ours.push(table("tags", &["id integer", "label text"], &[]));
    let design = imported(ours);
    let mut theirs = shop();
    theirs[0].columns.push(column("born bigint", 3));
    theirs.push(table("tags", &["id integer", "label bigint"], &[]));
    let database = live(theirs, &design);
    let found = compare(Some(&base), &design, &database);
    assert!(found.count(Side::Conflict) >= 3, "{:?}", found.changes);
    let next = resolve(Some(&base), &design, &database, &found, &BTreeMap::new());
    assert_eq!(
        compare(Some(&next.base), &design, &database).changes,
        found.changes
    );
}

/// `shop` with `users` called `people` and an unrelated new `users` beside it.
fn shop_with_a_reused_name() -> Vec<ImportedTable> {
    let mut tables = shop();
    tables[0].name = "people".into();
    tables[0].provenance.qualified_name = "public.people".into();
    tables[1].constraints[1].references = Some(ImportedReference {
        table: "public.people".into(),
        columns: vec!["id".into()],
    });
    tables.push(table("users", &["id integer", "login text"], &[]));
    tables
}

#[test]
fn a_reused_table_name_finds_the_right_tables_once_the_script_ran() {
    let base = imported(shop());
    let mut design = base.clone();
    let (people, email) = id_of(&mut design, "users", "email");
    entity(&mut design, "users").name = "people".into();
    // Drawn, so with ids of its own.
    let other = DiagramId::new(Uuid::from_u128(8));
    let mut other = materialize_diagram(&import(shop_with_a_reused_name()), other, "other").diagram;
    let mut fresh = entity(&mut other, "users").clone();
    fresh.schema = entity(&mut design, "people").schema;
    design.entities.insert(fresh.id, fresh.clone());

    let database = live(shop_with_a_reused_name(), &design);
    let live_id = |name: &str| {
        let mut found = database.entities.values().filter(|e| e.name == name);
        found.next().expect("table").id
    };
    // With the import remembered, and without it.
    for base in [Some(&base), None] {
        let found = compare(base, &design, &database);
        assert_eq!(found.pairing.tables[&people], live_id("people"));
        assert_eq!(found.pairing.tables[&fresh.id], live_id("users"));
        assert!(found.pairing.columns.contains_key(&email));
        assert_eq!(found.changes, Vec::new());
    }
}

#[test]
fn a_reused_column_name_finds_the_right_columns_once_the_script_ran() {
    let base = imported(shop());
    let mut design = base.clone();
    let (users, email) = id_of(&mut design, "users", "email");
    field(&mut design, "users", "email").name = "old_email".into();
    let mut fresh = field(&mut design, "orders", "total").clone();
    fresh.id = ColumnId::new(Uuid::from_u128(6));
    fresh.name = "email".into();
    let table = entity(&mut design, "users");
    table.columns.push(fresh.id);
    table.column_data.insert(fresh.id, fresh.clone());

    let mut tables = shop();
    tables[0].columns[1].name = "old_email".into();
    tables[0].columns.push(column("email numeric", 3));
    let database = live(tables, &design);
    for base in [Some(&base), None] {
        let found = compare(base, &design, &database);
        let named = |id: &ColumnId| {
            let live_table = &database.entities[&found.pairing.tables[&users]];
            live_table.column_data[&found.pairing.columns[id]]
                .name
                .clone()
        };
        assert_eq!(named(&email), "old_email");
        assert_eq!(named(&fresh.id), "email");
        assert_eq!(found.changes, Vec::new());
    }
}

#[test]
fn a_chain_of_renames_is_followed_before_and_after_the_script() {
    let named = |names: &[(u8, &'static str)]| -> BTreeMap<u8, &'static str> {
        names.iter().copied().collect()
    };
    let before = named(&[(1, "a"), (2, "b")]);
    let now = named(&[(1, "b"), (2, "c"), (3, "a")]);
    let found = |live: &[&str]| already_renamed(&before, &now, |name| live.contains(name));
    assert_eq!(found(&["a", "b"]), BTreeSet::new());
    assert_eq!(found(&["a", "b", "c"]), BTreeSet::from([1, 2]));
    // Two names that changed places look the same before and after.
    let swapped = named(&[(1, "b"), (2, "a")]);
    assert_eq!(
        already_renamed(&before, &swapped, |_| true),
        BTreeSet::new()
    );
}
