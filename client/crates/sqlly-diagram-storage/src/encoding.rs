//! Blob codecs for the stored rows.
//!
//! Every stored blob is a canonical encoding, not a second serialization:
//!
//! | row column              | encoding                                                      |
//! |-------------------------|---------------------------------------------------------------|
//! | `diagram_event.event`   | prost `wire::CommittedBatch` (the protocol's canonical form)  |
//! | `…receipt.result`       | prost `wire::CommandResult`                                   |
//! | `…receipt.request_hash` | SHA-256 over the prost `wire::CommandBatch` bytes             |
//! | `diagram.snapshot`      | the model's canonical JSON ([`sqlly_diagram_model::to_json`])  |
//!
//! Events and receipts ride the protocol's protobuf encodings. The snapshot
//! uses the canonical JSON — the exact bytes the engine's state hash is
//! taken over (Spec §11: "explicit JSON mapping" of the same document
//! schema), so a stored snapshot, a replayed document and an exported
//! `.sqllydiagram.json` all agree byte-for-byte on one deterministic
//! encoding. (The protobuf `wire::Document` path is not usable for this
//! yet: its converter rejects the model's absent `GenerationKind`, a
//! protocol-crate bug reported separately.)
//!
//! `snapshot_hash` is SHA-256 over the stored snapshot bytes — corruption
//! detection in the spirit of the `.sqllydiagram` container header
//! (Spec §11), not a semantic hash. The semantic check happens on replay,
//! where the reconstructed document is validated and compared through the
//! canonical hash.

use crate::error::{Result, StorageError};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlly_diagram_model::dialect::Dialect;
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::DiagramId;
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::validate::ValidateOneof;
use sqlly_diagram_protocol::wire;

/// Encode a committed event into the `diagram_event.event` blob.
pub fn encode_event(event: &wire::CommittedBatch) -> Vec<u8> {
    event.encode_to_vec()
}

/// Decode and structurally validate an event blob.
///
/// Structural validation covers every nested `Operation` oneof (unknown
/// variants must fail explicitly — Spec §6.2) and the 32-byte state hash.
pub fn decode_event(bytes: &[u8]) -> Result<wire::CommittedBatch> {
    let event = wire::CommittedBatch::decode(bytes)
        .map_err(|e| corrupt_nil(format!("event blob does not decode as CommittedBatch: {e}")))?;
    validate_committed_batch(&event)?;
    Ok(event)
}

/// Structural checks applied to every event the store reads or writes.
pub fn validate_committed_batch(event: &wire::CommittedBatch) -> Result<()> {
    for operation in &event.operations {
        operation
            .validate()
            .map_err(|e| corrupt_nil(format!("event operation is not a known variant: {e}")))?;
    }
    wire_uuid::hash_from_bytes(&event.state_hash, "state_hash")
        .map_err(|e| corrupt_nil(format!("event state_hash is malformed: {e}")))?;
    Ok(())
}

/// Encode the canonical document into the `diagram.snapshot` blob: the
/// model's canonical compact JSON — the same bytes the engine's state hash
/// covers.
pub fn encode_document(diagram: &Diagram) -> Result<Vec<u8>> {
    Ok(sqlly_diagram_model::to_json(diagram).into_bytes())
}

/// Decode the `diagram.snapshot` blob back into the canonical document.
///
/// Unknown JSON fields are preserved by serde's default (ignored), so a
/// newer writer's extra fields never wedge an older reader on open —
/// forward documents fail the format-version check elsewhere, not here.
pub fn decode_document(diagram_id: DiagramId, bytes: &[u8]) -> Result<Diagram> {
    serde_json::from_slice(bytes).map_err(|e| StorageError::Corrupt {
        diagram: diagram_id,
        reason: format!("snapshot blob does not decode as a canonical document: {e}"),
        backup: None,
    })
}

/// Encode a receipt result into the `…receipt.result` blob.
pub fn encode_result(result: &wire::CommandResult) -> Result<Vec<u8>> {
    result
        .validate()
        .map_err(|e| StorageError::Invalid(format!("receipt result is not valid: {e}")))?;
    Ok(result.encode_to_vec())
}

/// Decode a `…receipt.result` blob.
pub fn decode_result(bytes: &[u8]) -> Result<wire::CommandResult> {
    let result = wire::CommandResult::decode(bytes).map_err(|e| {
        corrupt_nil(format!(
            "receipt result blob does not decode as CommandResult: {e}"
        ))
    })?;
    result
        .validate()
        .map_err(|e| corrupt_nil(format!("receipt result has no known variant: {e}")))?;
    Ok(result)
}

/// The request hash persisted with every receipt: SHA-256 over the canonical
/// `wire::CommandBatch` encoding. Hosts computing it by hand must use this
/// function so receipt comparisons agree.
pub fn request_hash(batch: &wire::CommandBatch) -> [u8; 32] {
    let digest = Sha256::digest(batch.encode_to_vec());
    let mut hash = [0_u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

/// Integrity hash for a stored snapshot blob: SHA-256 over the exact bytes.
pub fn snapshot_hash(blob: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(blob);
    let mut hash = [0_u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

/// Static token form of [`dialect_token`] for internal zero-allocation SQL
/// parameter binding.
pub(crate) const fn dialect_token_str(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "sql_server",
        Dialect::Postgres => "postgres",
        Dialect::MySql => "my_sql",
        Dialect::MariaDb => "maria_db",
        Dialect::Sqlite => "sqlite",
        Dialect::CockroachDb => "cockroach_db",
        Dialect::ClickHouse => "click_house",
    }
}

/// Dialect token for the `dialect` TEXT column: the model's own snake_case
/// serde name (e.g. `"sql_server"`), so the stored token follows the model
/// instead of a second naming table.
pub fn dialect_token(dialect: Dialect) -> String {
    dialect_token_str(dialect).to_owned()
}

/// Inverse of [`dialect_token`].
pub fn dialect_from_token(token: &str) -> Result<Dialect> {
    match token {
        "sql_server" => Ok(Dialect::SqlServer),
        "postgres" => Ok(Dialect::Postgres),
        "my_sql" => Ok(Dialect::MySql),
        "maria_db" => Ok(Dialect::MariaDb),
        "sqlite" => Ok(Dialect::Sqlite),
        "cockroach_db" => Ok(Dialect::CockroachDb),
        "click_house" => Ok(Dialect::ClickHouse),
        _ => Err(StorageError::Corrupt {
            diagram: DiagramId::from(uuid::Uuid::nil()),
            reason: format!("dialect column holds an unknown token {token:?}"),
            backup: None,
        }),
    }
}

fn corrupt_nil(reason: String) -> StorageError {
    StorageError::Corrupt {
        diagram: DiagramId::from(uuid::Uuid::nil()),
        reason,
        backup: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::dialect::Dialect;
    use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId};
    use sqlly_diagram_protocol::wire::CommittedBatch;
    use uuid::Uuid;

    fn sample_event() -> CommittedBatch {
        CommittedBatch {
            revision: 1,
            command_id: wire_uuid::uuid_to_bytes(CommandId::from(Uuid::from_u128(7)).as_uuid()),
            actor_id: wire_uuid::uuid_to_bytes(ActorId::from(Uuid::from_u128(8)).as_uuid()),
            operations: Vec::new(),
            state_hash: [9_u8; 32].to_vec(),
        }
    }

    #[test]
    fn event_blobs_round_trip_byte_for_byte() {
        let encoded = encode_event(&sample_event());
        let decoded = decode_event(&encoded).unwrap();
        assert_eq!(decoded, sample_event());
        assert_eq!(encode_event(&decoded), encoded);
    }

    #[test]
    fn truncated_event_blobs_are_corrupt() {
        let encoded = encode_event(&sample_event());
        let err = decode_event(&encoded[..encoded.len() - 3]).unwrap_err();
        assert!(matches!(err, StorageError::Corrupt { .. }));
    }

    #[test]
    fn unknown_operation_variants_are_rejected_on_decode() {
        let mut event = sample_event();
        event
            .operations
            .push(sqlly_diagram_protocol::wire::Operation { kind: None });
        let encoded = encode_event(&event);
        let err = decode_event(&encoded).unwrap_err();
        assert!(matches!(err, StorageError::Corrupt { .. }));
    }

    #[test]
    fn short_state_hashes_are_rejected() {
        let mut event = sample_event();
        event.state_hash = vec![0_u8; 31];
        let encoded = encode_event(&event);
        assert!(decode_event(&encoded).is_err());
    }

    #[test]
    fn documents_round_trip_through_the_wire_codec() {
        let diagram = Diagram::new(DiagramId::from(Uuid::from_u128(3)), "d", Dialect::Postgres);
        let blob = encode_document(&diagram).unwrap();
        let back = decode_document(diagram.id, &blob).unwrap();
        assert_eq!(back, diagram);
        // Determinism: the same document encodes to identical bytes.
        assert_eq!(encode_document(&back).unwrap(), blob);
    }

    #[test]
    fn snapshot_hash_detects_flipped_bytes() {
        let diagram = Diagram::new(DiagramId::from(Uuid::from_u128(3)), "d", Dialect::Postgres);
        let blob = encode_document(&diagram).unwrap();
        let hash = snapshot_hash(&blob);
        let mut flipped = blob.clone();
        flipped[0] ^= 0xFF;
        assert_ne!(snapshot_hash(&flipped), hash);
    }

    #[test]
    fn request_hash_is_stable_over_the_canonical_batch() {
        let batch = wire::CommandBatch {
            diagram_id: wire_uuid::uuid_to_bytes(DiagramId::from(Uuid::from_u128(1)).as_uuid()),
            command_id: wire_uuid::uuid_to_bytes(CommandId::from(Uuid::from_u128(2)).as_uuid()),
            base_revision: 4,
            operations: Vec::new(),
            preconditions: Vec::new(),
        };
        let a = request_hash(&batch);
        let b = request_hash(&batch);
        assert_eq!(a, b);
        let mut different = batch.clone();
        different.base_revision = 5;
        assert_ne!(request_hash(&different), a);
    }

    #[test]
    fn dialect_tokens_round_trip_through_the_model_names() {
        for dialect in [
            Dialect::SqlServer,
            Dialect::Postgres,
            Dialect::MySql,
            Dialect::MariaDb,
            Dialect::Sqlite,
            Dialect::CockroachDb,
            Dialect::ClickHouse,
        ] {
            assert_eq!(
                dialect_from_token(&dialect_token(dialect)).unwrap(),
                dialect
            );
        }
        assert_eq!(dialect_token(Dialect::SqlServer), "sql_server");
    }

    #[test]
    fn receipt_results_round_trip() {
        let result = wire::CommandResult {
            command_id: wire_uuid::uuid_to_bytes(CommandId::from(Uuid::from_u128(7)).as_uuid()),
            revision: 2,
            result: Some(sqlly_diagram_protocol::wire::command_result::Result::Accepted(true)),
        };
        let blob = encode_result(&result).unwrap();
        assert_eq!(decode_result(&blob).unwrap(), result);
    }
}
