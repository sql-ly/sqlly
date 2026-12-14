//! Optimistic editing: submit → optimistic overlay → ACK → commit;
//! rejection → rollback; ordering rules of Spec §6.

mod support;

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientError, ClientEvent, SessionState};
use sqlly_diagram_model::CommandId;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_protocol::wire::{CommandResult, Rejection, ServerEnvelope};
use support::*;

fn rename_op(entity: sqlly_diagram_model::EntityId, name: &str) -> engine::Operation {
    engine::Operation::RenameEntity {
        id: entity,
        name: name.to_owned(),
    }
}

fn result_envelope(command: u128, revision: u64, accepted: bool) -> ServerEnvelope {
    ServerEnvelope {
        body: Some(ServerBody::Result(CommandResult {
            command_id: uuid(command).as_bytes().to_vec(),
            revision,
            result: Some(if accepted {
                sqlly_diagram_protocol::wire::command_result::Result::Accepted(true)
            } else {
                sqlly_diagram_protocol::wire::command_result::Result::Rejected(Rejection {
                    code: sqlly_diagram_protocol::wire::ErrorCode::DuplicateName as i32,
                    message: "duplicate name".into(),
                    ..Default::default()
                })
            }),
        })),
    }
}

#[test]
fn submit_predicts_and_commit_confirms() {
    let mut session = open_session();
    let users = users_id();

    // Submit: the optimistic overlay shows the rename; confirmed does not.
    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![rename_op(users, "people")],
            vec![],
            100,
        )
        .unwrap();
    assert_eq!(session.confirmed().entities[&users].name, "users");
    assert_eq!(session.optimistic().entities[&users].name, "people");
    assert_eq!(session.pending().len(), 1);
    assert_eq!(session.confirmed_revision(), 0);

    // The outgoing queue holds exactly one command envelope.
    let outgoing = session.take_outgoing();
    assert_eq!(outgoing.len(), 1);
    match &outgoing[0].body {
        Some(ClientBody::Command(batch)) => {
            assert_eq!(batch.command_id, uuid(300).as_bytes().to_vec());
            assert_eq!(batch.base_revision, 0);
            assert_eq!(batch.operations.len(), 1);
        }
        other => panic!("expected command, got {other:?}"),
    }

    // ACK alone never advances confirmed state (Spec §6).
    let events = session.handle_server_envelope(&result_envelope(300, 1, true), 200);
    assert!(matches!(
        &events[0],
        ClientEvent::BatchAccepted { revision: 1, .. }
    ));
    assert_eq!(session.confirmed_revision(), 0);
    assert_eq!(session.optimistic().entities[&users].name, "people");
    assert_eq!(
        session.pending().entries()[0].status,
        sqlly_diagram_client::PendingStatus::Acked
    );

    // The committed event advances confirmed and clears the intent.
    let events = session.handle_server_envelope(&commit_rename(300, 1, users, "people", 100), 300);
    assert!(matches!(
        &events[0],
        ClientEvent::BatchCommitted {
            own: true,
            revision: 1,
            ..
        }
    ));
    assert_eq!(session.confirmed_revision(), 1);
    assert_eq!(session.confirmed().entities[&users].name, "people");
    assert!(session.pending().is_empty());
    assert_eq!(session.optimistic().entities[&users].name, "people");
    assert_eq!(session.state(), SessionState::Open);
}

#[test]
fn commit_may_arrive_before_the_ack() {
    let mut session = open_session();
    let users = users_id();

    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![rename_op(users, "people")],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();

    // Commit first: confirmed advances, the pending intent resolves.
    let events = session.handle_server_envelope(&commit_rename(300, 1, users, "people", 100), 200);
    assert!(matches!(
        &events[0],
        ClientEvent::BatchCommitted { own: true, .. }
    ));
    assert_eq!(session.confirmed_revision(), 1);
    assert!(session.pending().is_empty());

    // The late ACK is a duplicate: no event, no state change.
    let events = session.handle_server_envelope(&result_envelope(300, 1, true), 300);
    assert!(events.is_empty(), "stale ACKs resolve nothing");
    assert_eq!(session.confirmed_revision(), 1);
}

#[test]
fn rejection_rolls_back_the_overlay() {
    let mut session = open_session();
    let users = users_id();

    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![rename_op(users, "people")],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();
    assert_eq!(session.optimistic().entities[&users].name, "people");

    let events = session.handle_server_envelope(&result_envelope(300, 0, false), 200);
    match &events[0] {
        ClientEvent::BatchRejected {
            command_id,
            rejection,
        } => {
            assert_eq!(*command_id, CommandId::new(uuid(300)));
            assert_eq!(
                rejection.code,
                sqlly_diagram_protocol::wire::ErrorCode::DuplicateName as i32
            );
        }
        other => panic!("expected rejection, got {other:?}"),
    }
    // Rollback: overlay back to confirmed, queue empty.
    assert_eq!(session.confirmed().entities[&users].name, "users");
    assert_eq!(session.optimistic().entities[&users].name, "users");
    assert!(session.pending().is_empty());
}

#[test]
fn remaining_intents_stay_predicted_after_one_is_rejected() {
    let mut session = open_session();
    let users = users_id();
    let orders = orders_id();

    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![rename_op(users, "people")],
            vec![],
            100,
        )
        .unwrap();
    session
        .submit_with_id(
            CommandId::new(uuid(301)),
            vec![rename_op(orders, "purchases")],
            vec![],
            110,
        )
        .unwrap();
    let _ = session.take_outgoing();
    assert_eq!(session.optimistic().entities[&users].name, "people");
    assert_eq!(session.optimistic().entities[&orders].name, "purchases");

    // First intent rejected: the second stays predicted.
    let _events = session.handle_server_envelope(&result_envelope(300, 0, false), 200);
    assert_eq!(
        session.optimistic().entities[&users].name,
        "users",
        "rejected intent rolled back"
    );
    assert_eq!(
        session.optimistic().entities[&orders].name,
        "purchases",
        "later intent still predicted"
    );
    assert_eq!(session.pending().len(), 1);
}

#[test]
fn locally_impossible_batches_never_queue() {
    let mut session = sqlly_diagram_client::DiagramSession::new(
        sqlly_diagram_model::ActorId::new(uuid(100)),
        "ana",
        Box::new(FailingReducer),
        sqlly_diagram_client::SessionConfig::default(),
    );
    let _request = session.connect_request(sqlly_diagram_model::DiagramId::new(uuid(1)));
    session.open_room(response_open(0, false)).unwrap();
    let err = session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![rename_op(users_id(), "people")],
            vec![],
            100,
        )
        .unwrap_err();
    assert!(matches!(err, ClientError::RejectedLocally(_)));
    assert!(session.pending().is_empty());
    assert!(session.take_outgoing().is_empty());
}

#[test]
fn duplicate_commits_apply_exactly_once() {
    let mut session = open_session();
    let users = users_id();
    let commit = commit_rename(300, 1, users, "people", 200);

    let events = session.handle_server_envelope(&commit, 100);
    assert!(matches!(&events[0], ClientEvent::BatchCommitted { .. }));
    assert_eq!(session.confirmed_revision(), 1);

    // The retransmitted event is a no-op.
    let events = session.handle_server_envelope(&commit, 200);
    assert!(events.is_empty());
    assert_eq!(session.confirmed_revision(), 1);
}

#[test]
fn hash_mismatch_demands_resync_instead_of_guessing() {
    let mut session = open_session();
    let users = users_id();

    // A commit whose state hash disagrees with the locally installed state.
    let batch = engine::CommandBatch {
        diagram_id: sqlly_diagram_model::DiagramId::new(uuid(1)),
        command_id: CommandId::new(uuid(300)),
        actor: sqlly_diagram_model::ActorId::new(uuid(200)),
        base_revision: 0,
        operations: vec![rename_op(users, "people")],
        preconditions: vec![],
    };
    let mut event = engine::CommittedEvent {
        revision: 1,
        command_id: batch.command_id,
        actor: batch.actor,
        operations: batch.operations.clone(),
        state_hash: [9u8; 32], // wrong on purpose
    };
    let commit = engine::committed_batch_to_wire(&event).unwrap();
    let events = session.handle_server_envelope(
        &ServerEnvelope {
            body: Some(ServerBody::Commit(commit)),
        },
        100,
    );
    assert!(matches!(&events[0], ClientEvent::ResyncRequired { .. }));
    assert_eq!(session.state(), SessionState::Resyncing);
    assert_eq!(
        session.optimistic().entities[&users].name,
        "users",
        "prediction suspended"
    );
    let _ = &mut event; // silence unused-mut in older toolchains
}

#[test]
fn view_state_is_never_touched_by_server_events() {
    let mut session = open_session();
    let users = users_id();

    // Local selection change lands in the view...
    session.stage_selection(vec![users]);
    assert_eq!(session.view().selection, vec![users]);

    // ...and server events leave the view alone.
    let _ = session.handle_server_envelope(&commit_rename(300, 1, users, "people", 200), 100);
    assert_eq!(
        session.view().selection,
        vec![users],
        "commits never rewrite the view"
    );
    assert_eq!(session.confirmed().entities[&users].name, "people");
}

#[test]
fn consecutive_pending_edits_validate_against_optimistic_state() {
    let mut session = open_session();
    let schema_id = sqlly_diagram_model::SchemaId::new(uuid(2));
    let new_entity_id = sqlly_diagram_model::EntityId::new(uuid(900));
    let new_col_id = sqlly_diagram_model::ColumnId::new(uuid(901));

    let new_entity = sqlly_diagram_model::Entity {
        id: new_entity_id,
        schema: schema_id,
        kind: sqlly_diagram_model::EntityKind::Table,
        name: "invoices".into(),
        columns: Vec::new(),
        column_data: std::collections::BTreeMap::new(),
        constraints: std::collections::BTreeMap::new(),
        indexes: std::collections::BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };

    // 1. Create a brand new entity (still unconfirmed).
    session
        .submit_with_id(
            CommandId::new(uuid(910)),
            vec![engine::Operation::CreateEntity(new_entity)],
            vec![],
            100,
        )
        .expect("create entity succeeds locally");
    assert!(!session.confirmed().entities.contains_key(&new_entity_id));
    assert!(session.optimistic().entities.contains_key(&new_entity_id));

    // 2. Immediately add a column to the NOT-YET-CONFIRMED entity:
    //    must validate against optimistic state and succeed without false rejection!
    let col = sqlly_diagram_model::Column {
        id: new_col_id,
        name: "total_cents".into(),
        ordinal: 0,
        normalized_type: "bigint".into(),
        raw_type: "int8".into(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };
    session
        .submit_with_id(
            CommandId::new(uuid(911)),
            vec![engine::Operation::InsertColumn {
                entity: new_entity_id,
                column: col,
                after: None,
            }],
            vec![],
            110,
        )
        .expect("insert column on pending entity must succeed locally");
    assert_eq!(
        session.optimistic().entities[&new_entity_id].columns,
        vec![new_col_id]
    );

    // 3. Back-to-back renames on the pending entity also succeed locally.
    session
        .submit_with_id(
            CommandId::new(uuid(912)),
            vec![rename_op(new_entity_id, "billing_invoices")],
            vec![],
            120,
        )
        .expect("rename of pending entity succeeds locally");
    session
        .submit_with_id(
            CommandId::new(uuid(913)),
            vec![rename_op(new_entity_id, "final_invoices")],
            vec![],
            130,
        )
        .expect("second back-to-back rename succeeds locally");
    assert_eq!(
        session.optimistic().entities[&new_entity_id].name,
        "final_invoices"
    );
    assert_eq!(session.pending().len(), 4);
}

#[test]
fn admin_role_and_rejection_current_value_are_preserved() {
    let mut session = sqlly_diagram_client::DiagramSession::new(
        sqlly_diagram_model::ActorId::new(uuid(100)),
        "admin",
        Box::new(sqlly_diagram_engine::Reducer),
        sqlly_diagram_client::SessionConfig::default(),
    );
    let _req = session.connect_request(sqlly_diagram_model::DiagramId::new(uuid(1)));
    let mut resp = response_open(0, true);
    resp.role = sqlly_diagram_protocol::wire::SessionRole::Admin as i32;
    session.open_room(resp).unwrap();
    assert_eq!(
        session.role(),
        sqlly_diagram_protocol::wire::SessionRole::Admin
    );
    assert!(session.can_submit());

    session
        .apply_snapshot(&snapshot_response(&fixture_diagram(), 0))
        .unwrap();
    let users = users_id();
    session
        .submit_with_id(
            CommandId::new(uuid(920)),
            vec![rename_op(users, "people")],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();

    let events = session.handle_server_envelope(
        &ServerEnvelope {
            body: Some(ServerBody::Result(CommandResult {
                command_id: uuid(920).as_bytes().to_vec(),
                revision: 0,
                result: Some(
                    sqlly_diagram_protocol::wire::command_result::Result::Rejected(Rejection {
                        code: sqlly_diagram_protocol::wire::ErrorCode::PreconditionFailed as i32,
                        message: "stale name".into(),
                        current_revision: 1,
                        current_value: Some("customers".into()),
                        ..Default::default()
                    }),
                ),
            })),
        },
        200,
    );
    match &events[0] {
        ClientEvent::BatchRejected { rejection, .. } => {
            assert_eq!(rejection.current_value.as_deref(), Some("customers"));
            assert_eq!(rejection.current_revision, 1);
        }
        other => panic!("expected BatchRejected, got {other:?}"),
    }
}
