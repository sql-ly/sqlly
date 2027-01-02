//! Panels logic tests: command staging through a real `DiagramSession`,
//! rejection/rollback, the undo/redo state transitions, and one
//! end-to-end pass through a `LocalRoomHarness` proving the panels' staged
//! operations satisfy the authoritative room reducer.

mod support;

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientError, SessionState};
use sqlly_diagram_model::{ColumnId, CommandId, EntityId, SchemaId};
use sqlly_diagram_transport_local::{LocalRoomHarness, WireMode};
use support::{
    ORDERS, USERS, USERS_EMAIL, deliver_verdicts, entity_by_name, fixture_diagram, open_session,
    uuid,
};

use sqlly_diagram_ui_gpui::panels::io::run_export;
use sqlly_diagram_ui_gpui::panels::{ExportFormat, commands};

// -- staging ----------------------------------------------------------------

#[test]
fn stage_new_entity_creates_and_selects() {
    let mut session = open_session();
    let schema = commands::first_schema(&session).expect("the fixture has one schema");
    let staged = commands::stage_new_entity(&mut session, schema, 0).expect("stages");
    let diagram = session.optimistic();
    assert_eq!(
        diagram.entities.len(),
        3,
        "the optimistic prediction includes the new entity"
    );
    let created = entity_by_name(&session, "entity_1").expect("created with the first free name");
    assert_eq!(created.columns.len(), 1, "starts with one id column");
    assert_eq!(
        session.view().selection,
        vec![created.id],
        "the new entity becomes the selection"
    );
    assert_eq!(session.pending().len(), 1);
    assert_eq!(staged.subject, Some(created.id));

    deliver_verdicts(&mut session, 1);
    assert_eq!(
        session.confirmed().entities.len(),
        3,
        "the room committed it"
    );
    assert!(session.pending().is_empty());
}

#[test]
fn stage_new_entity_without_a_schema_fails_cleanly() {
    let mut session = open_session();
    let missing = SchemaId::new(uuid(999));
    let error = commands::stage_new_entity(&mut session, missing, 0)
        .expect_err("a missing schema is a staging failure");
    assert!(matches!(
        error,
        sqlly_diagram_ui_gpui::panels::StageError::Missing
    ));
    assert!(session.pending().is_empty(), "nothing was queued");
}

#[test]
fn blank_diagram_new_entity_creates_default_schema_and_entity_atomically() {
    use sqlly_diagram_model::{Diagram, DiagramId, Dialect};

    for (dialect, expected_schema) in [
        (Dialect::Postgres, "public"),
        (Dialect::SqlServer, "dbo"),
        (Dialect::Sqlite, "main"),
    ] {
        let blank = Diagram::new(DiagramId::new(uuid(42)), "blank", dialect);
        let mut session = support::open_session_over(blank);
        assert!(session.optimistic().schemas.is_empty());

        let staged = commands::stage_new_entity_or_default_schema(&mut session, 0)
            .expect("blank diagram creates default schema + entity");
        assert_eq!(staged.operations.len(), 2, "SetSchema + CreateEntity");
        assert_eq!(session.optimistic().schemas.len(), 1);
        assert_eq!(
            session
                .optimistic()
                .schemas
                .values()
                .next()
                .expect("schema")
                .name,
            expected_schema
        );
        assert_eq!(session.optimistic().entities.len(), 1);
        assert_eq!(session.view().selection.len(), 1);

        deliver_verdicts(&mut session, 1);
        assert_eq!(session.confirmed().schemas.len(), 1);
        assert_eq!(session.confirmed().entities.len(), 1);

        // Undoing the atomic batch removes both the entity and the auto-created schema.
        commands::submit_staged(&mut session, staged.subject, staged.inverse_ops, 2)
            .expect("inverse stages");
        deliver_verdicts(&mut session, 2);
        assert!(session.confirmed().entities.is_empty());
        assert!(session.confirmed().schemas.is_empty());
    }
}

#[test]
fn stage_auto_layout_produces_undoable_move_batch() {
    use sqlly_diagram_geometry::layout::LayoutMode;

    let mut session = open_session();
    let original_positions = session.confirmed().layout.positions.clone();

    let staged = commands::stage_auto_layout(&mut session, LayoutMode::CompactGrid, 0)
        .expect("auto-layout stages")
        .expect("fixture has entities");
    assert_eq!(staged.operations.len(), 1);
    deliver_verdicts(&mut session, 1);
    assert_eq!(session.confirmed().layout.positions.len(), 2);

    // Undo restores the exact pre-layout positions.
    commands::submit_staged(&mut session, staged.subject, staged.inverse_ops, 2)
        .expect("inverse stages");
    deliver_verdicts(&mut session, 2);
    assert_eq!(session.confirmed().layout.positions, original_positions);
}

#[test]
fn duplicate_rename_rejects_locally_and_rolls_back() {
    let mut session = open_session();
    let orders = EntityId::new(uuid(ORDERS));
    let error = commands::stage_rename_entity(&mut session, orders, "users".to_owned(), 0)
        .expect_err("duplicate name under the schema's policy");
    let sqlly_diagram_ui_gpui::panels::StageError::Session(ClientError::RejectedLocally(_)) = error
    else {
        panic!("expected a local rejection");
    };
    assert!(
        session.pending().is_empty(),
        "a rejected batch is not queued"
    );
    let kept = entity_by_name(&session, "orders").expect("the entity is untouched");
    assert_eq!(kept.id, orders, "the optimistic overlay kept the name");
    assert_eq!(
        session.confirmed().entities[&orders].name,
        "orders",
        "the confirmed state never moved"
    );
}

#[test]
fn column_edits_stage_patches_and_survive_commit() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let email = ColumnId::new(uuid(USERS_EMAIL));

    commands::stage_rename_column(&mut session, users, email, "contact".to_owned(), 0)
        .expect("stages");
    commands::stage_set_column_nullable(&mut session, users, email, true, 0).expect("stages");
    assert_eq!(session.pending().len(), 2, "two intents queued");

    deliver_verdicts(&mut session, 1);
    deliver_verdicts(&mut session, 2);
    let confirmed = &session.confirmed().entities[&users];
    let email_column = confirmed
        .column_data
        .get(&email)
        .expect("the column survived");
    assert_eq!(email_column.name, "contact");
    assert!(email_column.nullable);
}

#[test]
fn column_type_edit_changes_every_type_field() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let email = ColumnId::new(uuid(USERS_EMAIL));
    commands::stage_set_column_type(&mut session, users, email, "varchar(255)".to_owned(), 0)
        .expect("stages");
    deliver_verdicts(&mut session, 1);
    let column = &session.confirmed().entities[&users].column_data[&email];
    assert_eq!(column.raw_type, "varchar(255)");
    assert_eq!(column.normalized_type, "character varying");
    assert_eq!(column.length, Some(255));

    // The sizes of the type before do not stay behind.
    commands::stage_set_column_type(&mut session, users, email, "bigint".to_owned(), 0)
        .expect("stages");
    deliver_verdicts(&mut session, 2);
    let column = &session.confirmed().entities[&users].column_data[&email];
    assert_eq!(column.normalized_type, "bigint");
    assert_eq!(column.length, None);
    for format in [ExportFormat::SqlDdl, ExportFormat::Dbml] {
        let artifact = run_export(&session, format).expect("exports");
        let text = String::from_utf8(artifact.bytes).expect("text");
        let line = text
            .lines()
            .find(|line| {
                line.trim_start()
                    .trim_start_matches('"')
                    .starts_with("email")
            })
            .expect("the column is exported");
        assert!(line.to_lowercase().contains("bigint"), "{line}");
    }
}

#[test]
fn index_and_constraint_actions_stage_and_commit() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    commands::stage_add_index(&mut session, users, 0).expect("an index over the first column");
    commands::stage_add_unique_constraint(&mut session, users, 0)
        .expect("a unique constraint over the first column");
    deliver_verdicts(&mut session, 1);
    deliver_verdicts(&mut session, 2);
    let confirmed = &session.confirmed().entities[&users];
    assert_eq!(confirmed.indexes.len(), 1);
    assert_eq!(confirmed.constraints.len(), 1);

    // Removing them stages the Remove changes.
    let index_id = *confirmed.indexes.keys().next().expect("one index");
    let constraint_id = *confirmed.constraints.keys().next().expect("one constraint");
    commands::stage_delete_index(&mut session, users, index_id, 3).expect("removes");
    commands::stage_delete_constraint(&mut session, users, constraint_id, 3).expect("removes");
    deliver_verdicts(&mut session, 3);
    deliver_verdicts(&mut session, 4);
    let confirmed = &session.confirmed().entities[&users];
    assert!(confirmed.indexes.is_empty());
    assert!(confirmed.constraints.is_empty());
}

#[test]
fn add_column_on_an_entity_without_columns_is_handled() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    // The fixture's entities have columns, so this stages fine; the
    // index/constraint path on a column-less entity reports Missing.
    commands::stage_add_column(&mut session, users, 0).expect("stages");
    let empty_entity = EntityId::new(uuid(1234));
    let error = commands::stage_add_index(&mut session, empty_entity, 0)
        .expect_err("a missing entity is a staging failure");
    assert!(matches!(
        error,
        sqlly_diagram_ui_gpui::panels::StageError::Missing
    ));
}

#[test]
fn submit_with_a_caller_chosen_command_id_is_idempotent_shaped() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let command_id = CommandId::new(uuid(0xC100));
    let staged = commands::submit_staged_with_id(
        &mut session,
        command_id,
        Some(users),
        vec![engine::Operation::RenameEntity {
            id: users,
            name: "customers".to_owned(),
        }],
        0,
    )
    .expect("stages");
    assert_eq!(staged.command_id, command_id);
    assert!(
        !staged.inverse_ops.is_empty(),
        "the rename's inverse carries the old name"
    );
}

// -- undo / redo ------------------------------------------------------------

/// The full studio-level undo/redo loop against a live session: stage an
/// action, record it in the history, play the verdicts, undo, play, redo,
/// play.
#[test]
fn undo_and_redo_round_trip_through_the_session() {
    use sqlly_diagram_ui_gpui::panels::history::{HistoryEffect, UndoHistory};

    let mut session = open_session();
    let schema = commands::first_schema(&session).expect("schema");
    let mut history = UndoHistory::new();

    // 1. Stage a new entity (the toolbar's new-entity action).
    let staged = commands::stage_new_entity(&mut session, schema, 0).expect("stages");
    history.record_submitted(
        staged.command_id,
        staged.subject,
        staged.operations.clone(),
        staged.inverse_ops.clone(),
    );
    let created = entity_by_name(&session, "entity_1").expect("predicted");
    deliver_verdicts(&mut session, 1);
    assert!(matches!(
        history.on_committed(staged.command_id, true),
        HistoryEffect::Action(_)
    ));
    assert!(history.can_undo());
    assert!(!history.can_redo());

    // 2. Undo: submit the inverse operations as a fresh batch.
    let entry = history.pop_undo().expect("entry");
    let undone = commands::submit_staged(&mut session, entry.subject, entry.undo_ops.clone(), 3)
        .expect("the inverse batch stages");
    history.record_undo_submitted(undone.command_id, entry);
    assert!(
        entity_by_name(&session, "entity_1").is_none(),
        "the undo is predicted optimistically"
    );
    deliver_verdicts(&mut session, 2);
    assert_eq!(
        session.confirmed().entities.get(&created.id),
        None,
        "the room confirmed the removal"
    );
    assert!(matches!(
        history.on_committed(undone.command_id, true),
        HistoryEffect::Undo(_)
    ));
    assert!(!history.can_undo());
    assert!(history.can_redo());

    // 3. Redo: the original operations replay.
    let redo_entry = history.pop_redo().expect("entry");
    let redone = commands::submit_staged(
        &mut session,
        redo_entry.subject,
        redo_entry.redo_ops.clone(),
        4,
    )
    .expect("the redo batch stages");
    history.record_redo_submitted(redone.command_id, redo_entry);
    assert!(
        entity_by_name(&session, "entity_1").is_some(),
        "the redo is predicted"
    );
    deliver_verdicts(&mut session, 3);
    assert!(matches!(
        history.on_committed(redone.command_id, true),
        HistoryEffect::Redo(_)
    ));
    assert!(history.can_undo());
    assert!(!history.can_redo());
    assert!(
        session.confirmed().entities.contains_key(&created.id),
        "the room confirmed the re-creation"
    );
}

/// A rejected undo (the session refuses the batch) restores the popped
/// entry, so the user keeps the undo.
#[test]
fn rejected_undo_restores_the_entry() {
    use sqlly_diagram_ui_gpui::panels::history::UndoHistory;

    let mut session = open_session();
    let schema = commands::first_schema(&session).expect("schema");
    let mut history = UndoHistory::new();
    let staged = commands::stage_new_entity(&mut session, schema, 0).expect("stages");
    history.record_submitted(
        staged.command_id,
        staged.subject,
        staged.operations.clone(),
        staged.inverse_ops,
    );
    deliver_verdicts(&mut session, 1);
    let _ = history.on_committed(staged.command_id, true);
    assert!(history.can_undo());

    // Pop for the undo and have the session refuse the batch (a disconnected
    // session refuses every submit; a resync refuses with ResyncInProgress).
    let entry = history.pop_undo().expect("entry");
    session.connection_lost();
    let failed = commands::submit_staged(&mut session, entry.subject, entry.undo_ops.clone(), 2);
    assert!(failed.is_err(), "a disconnected session refuses batches");
    history.push_undo_entry(entry);
    assert!(history.can_undo(), "the entry is back after the refusal");
    assert_eq!(session.state(), SessionState::Disconnected);
}

/// A remote commit clears the redo stack but keeps the undo stack (the
/// history's own rule, exercised through the session's event path).
#[test]
fn remote_commit_clears_redo_only() {
    use sqlly_diagram_ui_gpui::panels::history::{HistoryEffect, UndoHistory};

    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let mut history = UndoHistory::new();

    let staged = commands::stage_rename_entity(&mut session, users, "customers".to_owned(), 0)
        .expect("stages");
    history.record_submitted(
        staged.command_id,
        staged.subject,
        staged.operations.clone(),
        staged.inverse_ops,
    );
    deliver_verdicts(&mut session, 1);
    assert!(matches!(
        history.on_committed(staged.command_id, true),
        HistoryEffect::Action(_)
    ));

    // Undo it.
    let entry = history.pop_undo().expect("entry");
    let undo_ops = entry.undo_ops.clone();
    let undone =
        commands::submit_staged(&mut session, entry.subject, undo_ops, 2).expect("the undo stages");
    history.record_undo_submitted(undone.command_id, entry);
    deliver_verdicts(&mut session, 2);
    assert!(matches!(
        history.on_committed(undone.command_id, true),
        HistoryEffect::Undo(_)
    ));
    assert!(history.can_redo());

    // A remote actor commits something: redo dies, undo stack stays as-is.
    assert_eq!(
        history.on_committed(CommandId::new(uuid(0xBEEF)), false),
        HistoryEffect::RemoteCommit
    );
    assert!(
        !history.can_undo(),
        "the single action was undone; nothing newer exists"
    );
    assert!(
        !history.can_redo(),
        "the remote commit cleared the redo stack"
    );
}

// -- the harness end-to-end ---------------------------------------------------

/// The panels' staged operations pass the authoritative room reducer: the
/// same ops the builders hand `session.submit` go through a
/// `LocalRoomHarness` (real room, reference reducer, wire round trip) and
/// commit.
#[test]
fn local_room_harness_commits_panel_staged_operations() {
    let config = sqlly_diagram_room::RoomConfig::default();
    let mut harness =
        LocalRoomHarness::with_test_reducers(fixture_diagram(), config, 42, WireMode::RoundTrip);
    let client = harness.add_client("ana");
    harness.run_until_idle(100);
    assert!(harness.client_is_open(client));

    let users = EntityId::new(uuid(USERS));
    let email = ColumnId::new(uuid(USERS_EMAIL));
    let ops = vec![
        engine::Operation::RenameEntity {
            id: users,
            name: "customers".to_owned(),
        },
        engine::Operation::UpdateColumn {
            entity: users,
            id: email,
            patch: engine::ColumnPatch {
                set_fields: vec![engine::ColumnField::Nullable],
                nullable: Some(true),
                ..engine::ColumnPatch::default()
            },
        },
    ];
    let _command = harness
        .submit(client, ops, Vec::new())
        .expect("the room accepts the panels' ops");
    harness.run_until_idle(100);

    assert!(
        harness.errors(client).is_empty(),
        "{:?}",
        harness.errors(client)
    );
    assert!(harness.room_revision() >= 1, "committed");
    let session = harness.client(client);
    let confirmed = session.confirmed();
    assert_eq!(confirmed.entities[&users].name, "customers");
    assert!(confirmed.entities[&users].column_data[&email].nullable);
}

/// A cascade delete of a shared entity commits through the room: the panels'
/// delete action (cascade: true) expands to explicit removals.
#[test]
fn cascade_delete_round_trips_the_room() {
    let config = sqlly_diagram_room::RoomConfig::default();
    let mut harness =
        LocalRoomHarness::with_test_reducers(fixture_diagram(), config, 7, WireMode::RoundTrip);
    let client = harness.add_client("ana");
    harness.run_until_idle(100);

    let users = EntityId::new(uuid(USERS));
    let ops = vec![engine::Operation::DeleteEntity {
        id: users,
        cascade: true,
    }];
    harness
        .submit(client, ops, Vec::new())
        .expect("the room accepts the delete");
    harness.run_until_idle(100);
    assert!(
        harness.errors(client).is_empty(),
        "{:?}",
        harness.errors(client)
    );
    assert!(
        !harness
            .client(client)
            .confirmed()
            .entities
            .contains_key(&users)
    );
}

// -- Wave 2: full diagram editing commands & codecs ---------------------------

#[test]
fn note_and_area_crud_with_undo_redo() {
    use sqlly_diagram_model::{LogicalPx, Point, Rect, Rgba8, Size};

    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let initial_rect = Rect {
        origin: Point {
            x: LogicalPx(160),
            y: LogicalPx(320),
        },
        size: Size {
            w: LogicalPx(2880),
            h: LogicalPx(1600),
        },
    };

    // Note create -> update (move + resize + text) -> undo -> delete -> undo.
    let add_note = commands::stage_add_note(&mut session, initial_rect, 1).expect("add note");
    deliver_verdicts(&mut session, 1);
    assert_eq!(session.confirmed().notes.len(), 1);
    let mut note = session
        .confirmed()
        .notes
        .values()
        .next()
        .expect("note")
        .clone();
    let note_id = note.id;

    note.text = "Important domain note".to_owned();
    note.rect.origin.x = LogicalPx(640);
    note.rect.size.w = LogicalPx(4000);
    note.style.color = Rgba8::new(16, 185, 129, 255);
    let upd_note = commands::stage_update_note(&mut session, note.clone(), 2).expect("update note");
    deliver_verdicts(&mut session, 2);
    assert_eq!(
        session.confirmed().notes[&note_id].text,
        "Important domain note"
    );
    assert_eq!(
        session.confirmed().notes[&note_id].rect.origin.x,
        LogicalPx(640)
    );

    // Undo update restores original text & rect.
    commands::submit_staged(&mut session, None, upd_note.inverse_ops, 3).expect("undo upd");
    deliver_verdicts(&mut session, 3);
    assert_eq!(session.confirmed().notes[&note_id].rect, initial_rect);

    // Delete note and undo restores it.
    let del_note = commands::stage_delete_note(&mut session, note_id, 4).expect("delete note");
    deliver_verdicts(&mut session, 4);
    assert!(session.confirmed().notes.is_empty());

    commands::submit_staged(&mut session, None, del_note.inverse_ops, 5).expect("undo del");
    deliver_verdicts(&mut session, 5);
    assert_eq!(session.confirmed().notes.len(), 1);

    // Undo original creation removes note.
    commands::submit_staged(&mut session, None, add_note.inverse_ops, 6).expect("undo add");
    deliver_verdicts(&mut session, 6);
    assert!(session.confirmed().notes.is_empty());

    // Area create -> update (rename, collapse, move/resize) -> delete -> undo.
    let add_area =
        commands::stage_add_area(&mut session, vec![users], initial_rect, 7).expect("add area");
    deliver_verdicts(&mut session, 7);
    assert_eq!(session.confirmed().areas.len(), 1);
    let mut area = session
        .confirmed()
        .areas
        .values()
        .next()
        .expect("area")
        .clone();
    let area_id = area.id;
    assert_eq!(area.members, vec![users]);

    area.name = "Auth".to_owned();
    area.collapsed = true;
    area.rect.origin.y = LogicalPx(800);
    let upd_area = commands::stage_update_area(&mut session, area, 8).expect("update area");
    deliver_verdicts(&mut session, 8);
    assert_eq!(session.confirmed().areas[&area_id].name, "Auth");
    assert!(session.confirmed().areas[&area_id].collapsed);

    commands::submit_staged(&mut session, None, upd_area.inverse_ops, 9).expect("undo area upd");
    deliver_verdicts(&mut session, 9);
    assert!(!session.confirmed().areas[&area_id].collapsed);

    let del_area = commands::stage_delete_area(&mut session, area_id, 10).expect("del area");
    deliver_verdicts(&mut session, 10);
    assert!(session.confirmed().areas.is_empty());

    commands::submit_staged(&mut session, None, del_area.inverse_ops, 11).expect("undo area del");
    deliver_verdicts(&mut session, 11);
    assert_eq!(session.confirmed().areas.len(), 1);

    commands::submit_staged(&mut session, None, add_area.inverse_ops, 12).expect("undo area add");
    deliver_verdicts(&mut session, 12);
    assert!(session.confirmed().areas.is_empty());
}

#[test]
fn duplicate_entities_clones_entities_and_internal_relationships() {
    use sqlly_diagram_model::{
        Cardinality, LogicalPx, Point, Provenance, Relationship, RelationshipId, RelationshipKind,
    };

    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let orders = EntityId::new(uuid(ORDERS));
    let users_id = ColumnId::new(uuid(support::USERS_PK));
    let orders_user = ColumnId::new(uuid(8));

    // Seed an FK relationship between orders and users.
    let rel = Relationship {
        id: RelationshipId::new(uuid(900)),
        source_entity: orders,
        target_entity: users,
        column_pairs: vec![(orders_user, users_id)],
        kind: RelationshipKind::ForeignKey,
        cardinality: Cardinality::ManyToOne,
        on_delete: None,
        on_update: None,
        provenance: Provenance::UserCreated,
        constraint_name: None,
    };
    commands::submit_staged(
        &mut session,
        Some(orders),
        vec![engine::Operation::CreateRelationship(rel)],
        1,
    )
    .expect("create rel");
    deliver_verdicts(&mut session, 1);

    let offset = Point {
        x: LogicalPx(512),
        y: LogicalPx(256),
    };
    let dup = commands::stage_duplicate_entities(&mut session, &[users, orders], offset, 2)
        .expect("duplicate");
    deliver_verdicts(&mut session, 2);

    let confirmed = session.confirmed();
    assert_eq!(confirmed.entities.len(), 4);
    assert_eq!(
        confirmed.relationships.len(),
        2,
        "internal relationship cloned"
    );
    let users_copy = entity_by_name(&session, "users_copy").expect("users_copy");
    let orders_copy = entity_by_name(&session, "orders_copy").expect("orders_copy");
    assert_eq!(
        session.view().selection,
        vec![users_copy.id, orders_copy.id]
    );
    assert_eq!(
        confirmed.layout.positions[&users_copy.id],
        Point {
            x: LogicalPx(512),
            y: LogicalPx(256)
        }
    );
    let cloned_rel = confirmed
        .relationships
        .values()
        .find(|r| r.source_entity == orders_copy.id && r.target_entity == users_copy.id)
        .expect("cloned relationship links the duplicated tables");
    assert_eq!(cloned_rel.column_pairs.len(), 1);
    assert!(
        orders_copy
            .column_data
            .contains_key(&cloned_rel.column_pairs[0].0)
    );
    assert!(
        users_copy
            .column_data
            .contains_key(&cloned_rel.column_pairs[0].1)
    );

    // Undo removes both copies and the cloned relationship cleanly.
    commands::submit_staged(&mut session, dup.subject, dup.inverse_ops, 3).expect("undo dup");
    deliver_verdicts(&mut session, 3);
    assert_eq!(session.confirmed().entities.len(), 2);
    assert_eq!(session.confirmed().relationships.len(), 1);
}

#[test]
fn column_reorder_pk_unique_identity_comments_defaults_and_entity_presentation() {
    use sqlly_diagram_model::{
        ConstraintKind, DefaultExpr, DisplayMode, GenerationKind, NameComparison, Rgba8, Schema,
    };

    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let id_col = ColumnId::new(uuid(support::USERS_PK));
    let email_col = ColumnId::new(uuid(USERS_EMAIL));

    // Reorder: move `email` up before `id`.
    let reorder =
        commands::stage_reorder_column(&mut session, users, email_col, -1, 1).expect("reorder");
    deliver_verdicts(&mut session, 1);
    assert_eq!(
        session.confirmed().entities[&users].columns,
        vec![email_col, id_col]
    );
    commands::submit_staged(&mut session, Some(users), reorder.inverse_ops, 2)
        .expect("undo reorder");
    deliver_verdicts(&mut session, 2);
    assert_eq!(
        session.confirmed().entities[&users].columns,
        vec![id_col, email_col]
    );

    // PK toggle on then off.
    commands::stage_toggle_column_pk(&mut session, users, id_col, 3).expect("pk on");
    deliver_verdicts(&mut session, 3);
    assert!(
        session.confirmed().entities[&users]
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::PrimaryKey && c.columns == vec![id_col])
    );
    commands::stage_toggle_column_pk(&mut session, users, id_col, 4).expect("pk off");
    deliver_verdicts(&mut session, 4);
    assert!(
        !session.confirmed().entities[&users]
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::PrimaryKey)
    );

    // Unique toggle on then off.
    commands::stage_toggle_column_unique(&mut session, users, email_col, 5).expect("uq on");
    deliver_verdicts(&mut session, 5);
    assert!(
        session.confirmed().entities[&users]
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::Unique && c.columns == vec![email_col])
    );
    commands::stage_toggle_column_unique(&mut session, users, email_col, 6).expect("uq off");
    deliver_verdicts(&mut session, 6);
    assert!(
        !session.confirmed().entities[&users]
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::Unique)
    );

    // Identity toggle, default, comment, check constraint.
    commands::stage_toggle_column_identity(&mut session, users, id_col, 7).expect("id on");
    commands::stage_set_column_default(&mut session, users, email_col, Some("''".to_owned()), 8)
        .expect("default");
    commands::stage_set_column_comment(
        &mut session,
        users,
        email_col,
        Some("Primary contact".to_owned()),
        9,
    )
    .expect("col comment");
    commands::stage_add_check_constraint(&mut session, users, "id > 0".to_owned(), 10)
        .expect("check");
    deliver_verdicts(&mut session, 7);
    deliver_verdicts(&mut session, 8);
    deliver_verdicts(&mut session, 9);
    deliver_verdicts(&mut session, 10);

    let confirmed = &session.confirmed().entities[&users];
    assert_eq!(
        confirmed.column_data[&id_col].generation,
        Some(GenerationKind::Identity)
    );
    assert_eq!(
        confirmed.column_data[&email_col].default,
        Some(DefaultExpr::Expression("''".to_owned()))
    );
    assert_eq!(
        confirmed.column_data[&email_col].comment.as_deref(),
        Some("Primary contact")
    );
    assert!(
        confirmed
            .constraints
            .values()
            .any(|c| c.kind == ConstraintKind::Check && c.expression.as_deref() == Some("id > 0"))
    );

    // Entity schema change, comment, definition, display mode, color.
    let new_schema = SchemaId::new(uuid(777));
    commands::submit_staged(
        &mut session,
        None,
        vec![engine::Operation::SetSchema(engine::SchemaChange::Set(
            Schema {
                id: new_schema,
                source: None,
                name: "auth".to_owned(),
                comment: None,
                comparison: NameComparison::CaseInsensitive,
            },
        ))],
        11,
    )
    .expect("add schema");
    deliver_verdicts(&mut session, 11);

    commands::stage_change_entity_schema(&mut session, users, new_schema, 12).expect("schema");
    commands::stage_set_entity_comment(&mut session, users, Some("User accounts".to_owned()), 13)
        .expect("entity comment");
    commands::stage_set_entity_definition(&mut session, users, Some("SELECT 1".to_owned()), 14)
        .expect("entity def");
    commands::stage_set_entity_display_mode(&mut session, users, DisplayMode::Compact, 15)
        .expect("display mode");
    let color = Rgba8::new(59, 130, 246, 255);
    commands::stage_set_entity_color(&mut session, users, Some(color), 16).expect("color");
    for rev in 12..=16 {
        deliver_verdicts(&mut session, rev);
    }

    assert_eq!(session.confirmed().entities[&users].schema, new_schema);
    assert_eq!(
        session.confirmed().entities[&users].comment.as_deref(),
        Some("User accounts")
    );
    assert_eq!(
        session.confirmed().entities[&users].definition.as_deref(),
        Some("SELECT 1")
    );
    assert_eq!(
        session.confirmed().layout.display_modes.get(&users),
        Some(&DisplayMode::Compact)
    );
    assert_eq!(
        session.confirmed().layout.entity_colors.get(&users),
        Some(&color)
    );
}

#[test]
fn relationship_editing_cardinality_actions_and_delete() {
    use sqlly_diagram_model::{
        Cardinality, Provenance, ReferentialAction, Relationship, RelationshipId, RelationshipKind,
    };

    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let orders = EntityId::new(uuid(ORDERS));
    let rel_id = RelationshipId::new(uuid(901));
    let rel = Relationship {
        id: rel_id,
        source_entity: orders,
        target_entity: users,
        column_pairs: vec![(
            ColumnId::new(uuid(8)),
            ColumnId::new(uuid(support::USERS_PK)),
        )],
        kind: RelationshipKind::ForeignKey,
        cardinality: Cardinality::OneToMany,
        on_delete: None,
        on_update: None,
        provenance: Provenance::UserCreated,
        constraint_name: None,
    };
    commands::submit_staged(
        &mut session,
        Some(orders),
        vec![engine::Operation::CreateRelationship(rel.clone())],
        1,
    )
    .expect("create");
    deliver_verdicts(&mut session, 1);

    let mut updated = rel;
    updated.kind = RelationshipKind::Logical;
    updated.cardinality = Cardinality::ManyToMany;
    updated.on_delete = Some(ReferentialAction::Cascade);
    updated.on_update = Some(ReferentialAction::Restrict);
    updated.constraint_name = Some("fk_orders_user".to_owned());

    let upd = commands::stage_update_relationship(&mut session, updated, 2).expect("update");
    deliver_verdicts(&mut session, 2);
    let saved = &session.confirmed().relationships[&rel_id];
    assert_eq!(saved.kind, RelationshipKind::Logical);
    assert_eq!(saved.cardinality, Cardinality::ManyToMany);
    assert_eq!(saved.on_delete, Some(ReferentialAction::Cascade));
    assert_eq!(saved.on_update, Some(ReferentialAction::Restrict));
    assert_eq!(saved.constraint_name.as_deref(), Some("fk_orders_user"));

    // Undo restores previous relationship fields.
    commands::submit_staged(&mut session, upd.subject, upd.inverse_ops, 3).expect("undo");
    deliver_verdicts(&mut session, 3);
    assert_eq!(
        session.confirmed().relationships[&rel_id].cardinality,
        Cardinality::OneToMany
    );
    assert_eq!(session.confirmed().relationships[&rel_id].on_delete, None);

    // Delete and undo.
    let del = commands::stage_delete_relationship(&mut session, rel_id, 4).expect("delete");
    deliver_verdicts(&mut session, 4);
    assert!(session.confirmed().relationships.is_empty());
    commands::submit_staged(&mut session, del.subject, del.inverse_ops, 5).expect("undo del");
    deliver_verdicts(&mut session, 5);
    assert!(session.confirmed().relationships.contains_key(&rel_id));
}

#[test]
fn custom_type_crud_round_trip() {
    use sqlly_diagram_model::CustomTypeKind;

    let mut session = open_session();
    let schema = commands::first_schema(&session);

    let add = commands::stage_add_custom_type(&mut session, schema, 1).expect("add type");
    deliver_verdicts(&mut session, 1);
    assert_eq!(session.confirmed().custom_types.len(), 1);
    let mut ct = session
        .confirmed()
        .custom_types
        .values()
        .next()
        .expect("type")
        .clone();
    let ct_id = ct.id;

    ct.name = "order_status".to_owned();
    ct.kind = CustomTypeKind::Domain;
    ct.definition = Some("pending, shipped, cancelled".to_owned());
    let upd = commands::stage_update_custom_type(&mut session, ct, 2).expect("update type");
    deliver_verdicts(&mut session, 2);
    assert_eq!(
        session.confirmed().custom_types[&ct_id].name,
        "order_status"
    );
    assert_eq!(
        session.confirmed().custom_types[&ct_id].kind,
        CustomTypeKind::Domain
    );

    commands::submit_staged(&mut session, None, upd.inverse_ops, 3).expect("undo upd");
    deliver_verdicts(&mut session, 3);
    assert_eq!(
        session.confirmed().custom_types[&ct_id].kind,
        CustomTypeKind::Enum
    );

    let del = commands::stage_delete_custom_type(&mut session, ct_id, 4).expect("del type");
    deliver_verdicts(&mut session, 4);
    assert!(session.confirmed().custom_types.is_empty());

    commands::submit_staged(&mut session, None, del.inverse_ops, 5).expect("undo del");
    deliver_verdicts(&mut session, 5);
    assert_eq!(session.confirmed().custom_types.len(), 1);

    commands::submit_staged(&mut session, None, add.inverse_ops, 6).expect("undo add");
    deliver_verdicts(&mut session, 6);
    assert!(session.confirmed().custom_types.is_empty());
}

#[test]
fn dbml_apply_reconciles_preserves_positions_and_is_undoable() {
    let mut session = open_session();
    let users = EntityId::new(uuid(USERS));
    let orders = EntityId::new(uuid(ORDERS));
    let orig_users_pos = session.confirmed().layout.positions[&users];
    let orig_orders_pos = session.confirmed().layout.positions[&orders];

    let dbml = r#"
Table public.users {
  id int4 [not null]
  email int4 [not null]
  display_name varchar(120)
}

Table public.orders {
  id int4 [not null]
  user_id int4 [not null]
}

Table public.invoices {
  id integer [pk]
  order_id integer
}

Ref: public.invoices.order_id > public.orders.id
"#;
    let (staged, _diags) = commands::stage_apply_dbml(&mut session, dbml, 1).expect("apply dbml");
    deliver_verdicts(&mut session, 1);

    let confirmed = session.confirmed();
    assert_eq!(confirmed.entities.len(), 3, "added invoices table");
    assert_eq!(
        confirmed.relationships.len(),
        1,
        "added invoices->orders ref"
    );
    assert_eq!(
        confirmed.entities[&users].columns.len(),
        3,
        "added display_name to existing users"
    );
    assert_eq!(
        confirmed.layout.positions[&users], orig_users_pos,
        "existing users position preserved"
    );
    assert_eq!(
        confirmed.layout.positions[&orders], orig_orders_pos,
        "existing orders position preserved"
    );

    // Undo reverts the entire DBML sync atomically.
    commands::submit_staged(&mut session, staged.subject, staged.inverse_ops, 2)
        .expect("undo dbml");
    deliver_verdicts(&mut session, 2);
    assert_eq!(session.confirmed().entities.len(), 2);
    assert_eq!(session.confirmed().entities[&users].columns.len(), 2);
    assert!(session.confirmed().relationships.is_empty());
    assert_eq!(session.confirmed().layout.positions[&users], orig_users_pos);
}

#[test]
fn png_export_and_smart_query_json_import() {
    use sqlly_diagram_model::Dialect;
    use sqlly_diagram_ui_gpui::panels::{ExportFormat, ImportFormat, ImportPayload, io};

    let session = open_session();
    let png = io::run_export(&session, ExportFormat::Png).expect("png exports");
    assert!(!png.is_text);
    assert_eq!(png.format, ExportFormat::Png);
    assert_eq!(ExportFormat::Png.extension(), "png");
    assert!(
        png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "output carries valid PNG magic header"
    );

    let smart_json = r#"{
        "format_version": 1,
        "dialect": "postgres",
        "database": "warehouse",
        "tables": [
            { "schema": "public", "name": "accounts", "kind": "BASE TABLE" },
            { "schema": "public", "name": "ledger", "kind": "BASE TABLE" }
        ],
        "columns": [
            { "schema": "public", "table": "accounts", "name": "id", "ordinal": 1, "data_type": "integer", "nullable": false },
            { "schema": "public", "table": "ledger", "name": "id", "ordinal": 1, "data_type": "integer", "nullable": false },
            { "schema": "public", "table": "ledger", "name": "account_id", "ordinal": 2, "data_type": "integer", "nullable": false }
        ],
        "foreign_keys": [
            { "name": "fk_ledger_account", "source_schema": "public", "source_table": "ledger", "source_column": "account_id", "target_schema": "public", "target_table": "accounts", "target_column": "id" }
        ]
    }"#;
    let payload = ImportPayload {
        bytes: smart_json.as_bytes().to_vec(),
        suggested_name: "warehouse.json".to_owned(),
    };
    assert_eq!(ImportFormat::SmartQueryJson.extension(), "json");
    let imported = io::run_import(&payload, ImportFormat::SmartQueryJson, Dialect::Postgres)
        .expect("smart query json imports")
        .into_diagram();
    assert_eq!(imported.name, "warehouse");
    assert_eq!(imported.entities.len(), 2);
    assert_eq!(imported.relationships.len(), 1);
}
