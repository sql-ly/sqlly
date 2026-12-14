//! Shared fixtures for the studio test-suite.

#![allow(dead_code)]

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientEvent, DiagramSession, SessionConfig, SessionState};
use sqlly_diagram_model as model;
use sqlly_diagram_model::{ActorId, ColumnId, CommandId, DiagramId, EntityId, SchemaId};
use sqlly_diagram_protocol::wire;
use std::sync::Arc;
use uuid::Uuid;

#[must_use]
pub fn uuid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

pub const DIAGRAM: u128 = 1;
pub const SCHEMA: u128 = 2;
pub const USERS: u128 = 3;
pub const ORDERS: u128 = 4;
pub const USERS_PK: u128 = 5;
pub const USERS_EMAIL: u128 = 6;
pub const ACTOR: u128 = 100;

/// The fixture diagram: two Postgres tables under `public` with a layout.
#[must_use]
pub fn fixture_diagram() -> model::Diagram {
    let schema_id = SchemaId::new(uuid(SCHEMA));
    let entity = |id: EntityId, name: &str, columns: &[(ColumnId, &str)]| model::Entity {
        id,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: name.to_owned(),
        columns: columns.iter().map(|(id, _)| *id).collect(),
        column_data: columns
            .iter()
            .map(|(id, name)| {
                (
                    *id,
                    model::Column {
                        id: *id,
                        name: (*name).to_owned(),
                        ordinal: 0,
                        normalized_type: "integer".into(),
                        raw_type: "int4".into(),
                        length: None,
                        precision: None,
                        scale: None,
                        nullable: false,
                        default: None,
                        generation: None,
                        collation: None,
                        comment: None,
                    },
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>(),
        constraints: std::collections::BTreeMap::new(),
        indexes: std::collections::BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let users = EntityId::new(uuid(USERS));
    let orders = EntityId::new(uuid(ORDERS));

    let mut diagram = model::Diagram::new(
        DiagramId::new(uuid(DIAGRAM)),
        "fixture",
        model::Dialect::Postgres,
    );
    diagram.schemas.insert(
        schema_id,
        model::Schema {
            id: schema_id,
            source: None,
            name: "public".into(),
            comment: None,
            comparison: model::NameComparison::CaseInsensitive,
        },
    );
    diagram.entities.insert(
        users,
        entity(
            users,
            "users",
            &[
                (ColumnId::new(uuid(USERS_PK)), "id"),
                (ColumnId::new(uuid(USERS_EMAIL)), "email"),
            ],
        ),
    );
    diagram.entities.insert(
        orders,
        entity(
            orders,
            "orders",
            &[
                (ColumnId::new(uuid(7)), "id"),
                (ColumnId::new(uuid(8)), "user_id"),
            ],
        ),
    );
    diagram.layout.positions.insert(
        users,
        model::Point {
            x: model::LogicalPx(0),
            y: model::LogicalPx(0),
        },
    );
    diagram.layout.positions.insert(
        orders,
        model::Point {
            x: model::LogicalPx(6400),
            y: model::LogicalPx(0),
        },
    );
    diagram
}

/// A fresh open session bound to the fixture diagram (the honest cold-open
/// flow: open → snapshot demanded → snapshot applied).
#[must_use]
pub fn open_session() -> DiagramSession {
    open_session_over(fixture_diagram())
}

/// [`open_session`] over a caller-supplied diagram.
#[must_use]
pub fn open_session_over(diagram: model::Diagram) -> DiagramSession {
    let mut session = DiagramSession::new(
        ActorId::new(uuid(ACTOR)),
        "tester",
        Box::new(engine::Reducer),
        SessionConfig::default(),
    );
    let _request = session.connect_request(diagram.id);
    session
        .open_room(wire::OpenRoomResponse {
            session_id: uuid(500).as_bytes().to_vec(),
            revision: 0,
            protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
            snapshot_required: true,
            capability_mask: DiagramSession::requested_capabilities(),
            role: wire::SessionRole::Editor as i32,
            color_rgba: 0xE548_4DFF,
        })
        .expect("handshake applies");
    let document = wire::Document::try_from(&diagram).expect("encodes");
    let bytes = {
        use prost::Message as _;
        document.encode_to_vec()
    };
    session
        .apply_snapshot(&wire::SnapshotResponse {
            revision: 0,
            sha256: sqlly_diagram_client::session::sha256(&bytes).to_vec(),
            payload: Some(wire::snapshot_response::Payload::Document(bytes)),
        })
        .expect("snapshot applies");
    assert_eq!(session.state(), SessionState::Open);
    session
}

/// Play the room's verdicts for the session's pending commands, in the
/// order the room emits them: an ACK per command, then the commit event.
/// The committed event is re-derived with the reference reducer, exactly
/// what an authoritative room does.
pub fn deliver_verdicts(session: &mut DiagramSession, revision: u64) -> Vec<ClientEvent> {
    let mut events = Vec::new();
    let pending: Vec<CommandId> = session
        .pending()
        .entries()
        .iter()
        .map(|entry| entry.batch.command_id)
        .collect();
    let confirmed = session.confirmed().clone();
    for command_id in pending {
        let entry = session
            .pending()
            .entries()
            .iter()
            .find(|entry| entry.batch.command_id == command_id)
            .expect("still pending")
            .batch
            .clone();
        let applied = engine::DiagramReducer::apply(&engine::Reducer, &confirmed, &entry)
            .expect("the staged batch applies");
        let ack = wire::ServerEnvelope {
            body: Some(wire::server_envelope::Body::Result(wire::CommandResult {
                command_id: command_id.as_uuid().as_bytes().to_vec(),
                revision,
                result: Some(wire::command_result::Result::Accepted(true)),
            })),
        };
        events.extend(session.handle_server_envelope(&ack, 1));
        let commit_event = engine::CommittedEvent {
            revision,
            command_id,
            actor: entry.actor,
            operations: applied.committed[0].operations.clone(),
            state_hash: [0u8; 32],
        };
        let commit = engine::committed_batch_to_wire(&commit_event).expect("commit encodes");
        events.extend(session.handle_server_envelope(
            &wire::ServerEnvelope {
                body: Some(wire::server_envelope::Body::Commit(commit)),
            },
            2,
        ));
    }
    events
}

/// The entity named `name` in the optimistic overlay, if any.
#[must_use]
pub fn entity_by_name(session: &DiagramSession, name: &str) -> Option<model::Entity> {
    session
        .optimistic()
        .entities
        .values()
        .find(|entity| entity.name == name)
        .cloned()
}

/// The windowed-test component init (the repo rule: install the component
/// theme before any windowed test).
pub fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
}

/// The host clock the tests use (the runtime-neutral session takes time
/// from the host; the tests pin it to zero).
#[must_use]
pub fn test_clock() -> sqlly_diagram_ui_gpui::panels::toolbar::Clock {
    Arc::new(|| 0)
}
