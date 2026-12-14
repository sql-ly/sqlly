//! Post-decode structural validation for messages with `oneof` payloads.
//!
//! prost silently drops fields it does not know. For a `oneof` that means an
//! unknown variant decodes to `None` — exactly the "unknown command variants
//! must fail explicitly, not become no-ops" hazard of Spec §6.2. Every
//! oneof-carrying message gets a `validate` here; transports call it right
//! after `decode`, before any conversion.

use crate::error::{ProtocolError, Result};
use crate::wire::client_envelope::Body as ClientEnvelopeBody;
use crate::wire::server_envelope::Body as ServerEnvelopeBody;
use crate::wire::{
    AreaChange, ClientEnvelope, CommandResult, ConstraintChange, DefaultExpr, ExtensionChange,
    IndexChange, NoteAnchor, NoteChange, Operation, Provenance, SchemaChange, ServerEnvelope,
    SnapshotResponse, SourceChange, Subject, TypeChange,
};

/// Every message in this list must surface the same check: a decoded `oneof`
/// that is `None` is an unknown variant, never a legal message.
pub trait ValidateOneof {
    /// Reject the message when its `oneof` (or any nested `oneof`) decoded to
    /// no variant.
    fn validate(&self) -> Result<()>;
}

fn require_variant(kind: &Option<impl Sized>, message: &'static str) -> Result<()> {
    if kind.is_some() {
        Ok(())
    } else {
        Err(ProtocolError::UnknownVariant { message })
    }
}

impl ValidateOneof for Operation {
    /// An `Operation` with no known kind (or a nested change/anchor/provenance/
    /// default_expr oneof with no known variant) is rejected explicitly.
    fn validate(&self) -> Result<()> {
        let Some(kind) = &self.kind else {
            return Err(ProtocolError::UnknownVariant {
                message: "Operation",
            });
        };
        use crate::wire::operation::Kind;
        match kind {
            Kind::CreateEntity(entity) => {
                for entry in &entity.column_data {
                    if let Some(column) = &entry.value
                        && let Some(default_expr) = &column.default_expr
                    {
                        default_expr.validate()?;
                    }
                }
            }
            Kind::InsertColumn(insert) => {
                if let Some(column) = &insert.column
                    && let Some(default_expr) = &column.default_expr
                {
                    default_expr.validate()?;
                }
            }
            Kind::UpdateColumn(update) => {
                if let Some(patch) = &update.patch
                    && let Some(default_expr) = &patch.default_expr
                {
                    default_expr.validate()?;
                }
            }
            Kind::CreateRelationship(rel) | Kind::UpdateRelationship(rel) => {
                if let Some(provenance) = &rel.provenance {
                    provenance.validate()?;
                }
            }
            Kind::SetIndex(change) => change.validate()?,
            Kind::SetConstraint(change) => change.validate()?,
            Kind::SetCustomType(change) => change.validate()?,
            Kind::SetArea(change) => change.validate()?,
            Kind::SetNote(change) => {
                change.validate()?;
                if let Some(crate::wire::note_change::Change::Set(note)) = &change.change
                    && let Some(anchor) = &note.anchor
                {
                    anchor.validate()?;
                }
            }
            Kind::SetSchema(change) => change.validate()?,
            Kind::SetSource(change) => change.validate()?,
            Kind::SetExtension(change) => change.validate()?,
            Kind::RenameEntity(_)
            | Kind::MoveEntities(_)
            | Kind::DeleteEntity(_)
            | Kind::DeleteColumn(_)
            | Kind::DeleteRelationship(_)
            | Kind::SetPresentation(_)
            | Kind::RenameDiagram(_)
            | Kind::UpdateEntity(_)
            | Kind::ReorderColumns(_)
            | Kind::MoveArea(_) => {}
        }
        Ok(())
    }
}

impl ValidateOneof for CommandResult {
    /// A `CommandResult` must say accepted or rejected, and any diagnostic
    /// subject on a rejection must carry a known variant.
    fn validate(&self) -> Result<()> {
        let Some(result) = &self.result else {
            return Err(ProtocolError::UnknownVariant {
                message: "CommandResult",
            });
        };
        if let crate::wire::command_result::Result::Rejected(rejection) = result {
            for diagnostic in &rejection.diagnostics {
                if let Some(subject) = &diagnostic.subject {
                    subject.validate()?;
                }
            }
        }
        Ok(())
    }
}

impl ValidateOneof for DefaultExpr {
    /// A `DefaultExpr` must be a literal or an expression.
    fn validate(&self) -> Result<()> {
        require_variant(&self.kind, "DefaultExpr")
    }
}

impl ValidateOneof for Provenance {
    /// A `Provenance` must be imported, user-created or inferred.
    fn validate(&self) -> Result<()> {
        require_variant(&self.kind, "Provenance")
    }
}

impl ValidateOneof for NoteAnchor {
    /// A `NoteAnchor` must anchor to an entity or a column.
    fn validate(&self) -> Result<()> {
        require_variant(&self.kind, "NoteAnchor")
    }
}

impl ValidateOneof for Subject {
    /// A `Subject` must name a known object kind.
    fn validate(&self) -> Result<()> {
        require_variant(&self.kind, "Subject")
    }
}

impl ValidateOneof for IndexChange {
    /// An `IndexChange` must set or remove an index.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "IndexChange")
    }
}

impl ValidateOneof for ConstraintChange {
    /// A `ConstraintChange` must set or remove a constraint.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "ConstraintChange")
    }
}

impl ValidateOneof for TypeChange {
    /// A `TypeChange` must set or remove a custom type.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "TypeChange")
    }
}

impl ValidateOneof for AreaChange {
    /// An `AreaChange` must set or remove an area.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "AreaChange")
    }
}

impl ValidateOneof for NoteChange {
    /// A `NoteChange` must set or remove a note.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "NoteChange")
    }
}

impl ValidateOneof for SchemaChange {
    /// A `SchemaChange` must set or remove a schema.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "SchemaChange")
    }
}

impl ValidateOneof for SourceChange {
    /// A `SourceChange` must set or remove a source.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "SourceChange")
    }
}

impl ValidateOneof for ExtensionChange {
    /// An `ExtensionChange` must set or remove an extension entry.
    fn validate(&self) -> Result<()> {
        require_variant(&self.change, "ExtensionChange")
    }
}

impl ValidateOneof for SnapshotResponse {
    /// A `SnapshotResponse` must carry a document or a page.
    fn validate(&self) -> Result<()> {
        require_variant(&self.payload, "SnapshotResponse")
    }
}

/// Validate the stream envelopes plus every nested oneof they can reach:
/// an envelope whose body decodes but whose `Operation`s were sent by a newer
/// peer must still fail explicitly.
pub fn validate_client_envelope(envelope: &ClientEnvelope) -> Result<()> {
    validate_client_envelope_with_len(envelope, None)
}

/// Validate a [`ClientEnvelope`] and every nested oneof it can reach, using a
/// caller-provided encoded length when known to skip a redundant
/// `encoded_len()` walk.
pub fn validate_client_envelope_with_len(
    envelope: &ClientEnvelope,
    known_len: Option<usize>,
) -> Result<()> {
    envelope.validate_with_len(known_len)?;
    validate_client_envelope_oneofs(envelope)
}

/// Validate only the oneofs reachable inside a [`ClientEnvelope`] (no encoded
/// size check).
pub fn validate_client_envelope_oneofs(envelope: &ClientEnvelope) -> Result<()> {
    envelope.validate_oneofs()?;
    if let Some(ClientEnvelopeBody::Command(batch)) = &envelope.body {
        for operation in &batch.operations {
            operation.validate()?;
        }
    }
    Ok(())
}

/// Validate a [`ServerEnvelope`] and every nested oneof it can reach.
pub fn validate_server_envelope(envelope: &ServerEnvelope) -> Result<()> {
    validate_server_envelope_with_len(envelope, None)
}

/// Validate a [`ServerEnvelope`] and every nested oneof it can reach, using a
/// caller-provided encoded length when known to skip a redundant
/// `encoded_len()` walk.
pub fn validate_server_envelope_with_len(
    envelope: &ServerEnvelope,
    known_len: Option<usize>,
) -> Result<()> {
    envelope.validate_with_len(known_len)?;
    validate_server_envelope_oneofs(envelope)
}

/// Validate only the oneofs reachable inside a [`ServerEnvelope`] (no encoded
/// size check).
pub fn validate_server_envelope_oneofs(envelope: &ServerEnvelope) -> Result<()> {
    envelope.validate_oneofs()?;
    if let Some(ServerEnvelopeBody::Commit(batch)) = &envelope.body {
        for operation in &batch.operations {
            operation.validate()?;
        }
    }
    if let Some(ServerEnvelopeBody::Result(result)) = &envelope.body {
        result.validate()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{CommittedBatch, RenameEntity};

    #[test]
    fn operation_without_kind_is_rejected() {
        assert_eq!(
            Operation { kind: None }.validate().unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "Operation"
            }
        );
        let known = Operation {
            kind: Some(crate::wire::operation::Kind::RenameEntity(RenameEntity {
                entity_id: vec![0u8; 16],
                name: "t".into(),
            })),
        };
        assert!(known.validate().is_ok());
    }

    #[test]
    fn nested_operations_are_reached_through_the_envelope() {
        let unknown_operation = Operation {
            kind: None, // an unknown variant was dropped here by prost
        };
        let envelope = ClientEnvelope {
            body: Some(ClientEnvelopeBody::Command(crate::wire::CommandBatch {
                operations: vec![unknown_operation],
                ..crate::wire::CommandBatch::default()
            })),
        };
        assert!(envelope.validate().is_ok());
        assert_eq!(
            validate_client_envelope(&envelope).unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "Operation"
            }
        );
    }

    #[test]
    fn committed_batches_are_validated_on_the_server_path() {
        let envelope = ServerEnvelope {
            body: Some(ServerEnvelopeBody::Commit(CommittedBatch {
                operations: vec![Operation { kind: None }],
                ..CommittedBatch::default()
            })),
        };
        assert!(envelope.validate().is_ok());
        assert_eq!(
            validate_server_envelope(&envelope).unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "Operation"
            }
        );
    }

    #[test]
    fn command_result_must_have_a_result() {
        assert_eq!(
            CommandResult {
                result: None,
                ..CommandResult::default()
            }
            .validate()
            .unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "CommandResult"
            }
        );
    }

    #[test]
    fn nested_change_and_anchor_and_subject_oneofs_are_validated_through_envelopes() {
        // Empty IndexChange.change inside ClientEnvelope
        let env = ClientEnvelope {
            body: Some(ClientEnvelopeBody::Command(crate::wire::CommandBatch {
                operations: vec![Operation {
                    kind: Some(crate::wire::operation::Kind::SetIndex(IndexChange {
                        entity_id: vec![1u8; 16],
                        change: None,
                    })),
                }],
                ..crate::wire::CommandBatch::default()
            })),
        };
        assert_eq!(
            validate_client_envelope(&env).unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "IndexChange"
            }
        );

        // Empty NoteAnchor inside SetNote
        let env_anchor = ClientEnvelope {
            body: Some(ClientEnvelopeBody::Command(crate::wire::CommandBatch {
                operations: vec![Operation {
                    kind: Some(crate::wire::operation::Kind::SetNote(NoteChange {
                        change: Some(crate::wire::note_change::Change::Set(crate::wire::Note {
                            anchor: Some(NoteAnchor { kind: None }),
                            ..crate::wire::Note::default()
                        })),
                    })),
                }],
                ..crate::wire::CommandBatch::default()
            })),
        };
        assert_eq!(
            validate_client_envelope(&env_anchor).unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "NoteAnchor"
            }
        );

        // Empty Subject inside Rejection.diagnostics in ServerEnvelope
        let env_subject = ServerEnvelope {
            body: Some(ServerEnvelopeBody::Result(CommandResult {
                result: Some(crate::wire::command_result::Result::Rejected(
                    crate::wire::Rejection {
                        diagnostics: vec![crate::wire::Diagnostic {
                            subject: Some(Subject { kind: None }),
                            ..crate::wire::Diagnostic::default()
                        }],
                        ..crate::wire::Rejection::default()
                    },
                )),
                ..CommandResult::default()
            })),
        };
        assert_eq!(
            validate_server_envelope(&env_subject).unwrap_err(),
            ProtocolError::UnknownVariant { message: "Subject" }
        );
    }
}
