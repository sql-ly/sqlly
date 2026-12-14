//! The harness's reducer supply.
//!
//! Both sides normally run the engine's reference [`Reducer`] (the room's
//! authoritative verdict, the client's pre-check). The harness also offers
//! [`PassThroughReducer`] — a client-side reducer that accepts everything —
//! so tests can drive a genuine SERVER rejection (the batch survives the
//! pre-check, the room rejects it, the client rolls back).

use sqlly_diagram_client::engine_api as client_engine;
use sqlly_diagram_model as model;
use sqlly_diagram_room::engine_api as room_engine;

/// A client-side reducer that installs batches mechanically with no
/// validation — the server's verdict is what exercises the client's
/// rollback path.
#[derive(Debug, Default)]
pub struct PassThroughReducer;

impl PassThroughReducer {
    /// A fresh reducer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl client_engine::DiagramReducer for PassThroughReducer {
    fn apply(
        &self,
        state: &model::Diagram,
        batch: &client_engine::CommandBatch,
    ) -> Result<client_engine::AppliedBatch, client_engine::DiagramError> {
        let mut candidate = state.clone();
        let applied = client_engine::apply_operations(&mut candidate, &batch.operations)?;
        let revision = batch.base_revision + 1;
        Ok(client_engine::AppliedBatch {
            revision,
            committed: vec![client_engine::CommittedEvent {
                revision,
                command_id: batch.command_id,
                actor: batch.actor,
                operations: applied.normalized,
                state_hash: [0u8; 32],
            }],
            inverse: Vec::new(),
            diagram: candidate,
        })
    }
}

/// A factory for the room's authoritative reducer.
pub type RoomReducerFactory = Box<dyn Fn() -> Box<dyn sqlly_diagram_room::RoomReducer>>;

/// A factory for a client's pre-check reducer.
pub type ClientReducerFactory = Box<dyn Fn() -> Box<dyn client_engine::DiagramReducer>>;

/// The standard reducer pairing: the engine's reference reducer for the
/// room AND the clients (identical verdicts on both sides — the local
/// pre-check mirrors the authoritative one).
#[must_use]
pub fn test_reducer_pair() -> (RoomReducerFactory, ClientReducerFactory) {
    (
        Box::new(|| Box::new(room_engine::Reducer)),
        Box::new(|| Box::new(client_engine::Reducer)),
    )
}

/// A pairing with a lenient client pre-check: the room keeps the reference
/// reducer, clients accept everything (for server-rejection round trips).
#[must_use]
pub fn lenient_client_reducer_pair() -> (RoomReducerFactory, ClientReducerFactory) {
    (
        Box::new(|| Box::new(room_engine::Reducer)),
        Box::new(|| Box::new(PassThroughReducer::new())),
    )
}
