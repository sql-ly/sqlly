//! Command batches and preconditions: the write path's envelope types.
//!
//! A [`CommandBatch`] is one atomic transaction against a diagram. The room
//! derives the actor from the authenticated session and fills it in before
//! the batch reaches the engine; the wire contract deliberately does not
//! carry it. Preconditions pin the expected version of an `(object, field)`
//! pair so concurrent field-level edits fail loudly instead of silently
//! overwriting each other (Spec §5.1).

use serde::{Deserialize, Serialize};
use std::fmt;

use sqlly_diagram_model::{ActorId, CommandId, DiagramId};

use crate::operation::Operation;

/// A kind-agnostic object reference: any of the diagram's typed IDs, carried
/// by its raw UUID. Precondition checks and not-found errors name objects by
/// this type because a precondition does not need to know what kind of object
/// it pins.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ObjectId(uuid::Uuid);

impl ObjectId {
    /// The nil UUID. A precondition pinned to the nil object never matches
    /// anything but version zero.
    pub const NIL: Self = Self(uuid::Uuid::nil());

    /// Wraps an existing UUID without regenerating it.
    #[must_use]
    pub const fn new(value: uuid::Uuid) -> Self {
        Self(value)
    }

    /// The wrapped UUID, for transports that carry raw 16-byte IDs.
    #[must_use]
    pub const fn as_uuid(&self) -> uuid::Uuid {
        self.0
    }

    /// True when this is the nil placeholder rather than a real object.
    #[must_use]
    pub const fn is_nil(&self) -> bool {
        self.0.is_nil()
    }
}

impl From<uuid::Uuid> for ObjectId {
    fn from(value: uuid::Uuid) -> Self {
        Self(value)
    }
}

impl From<ObjectId> for uuid::Uuid {
    fn from(value: ObjectId) -> Self {
        value.0
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

/// The precondition fields the engine version-tracks and therefore accepts.
///
/// The list is closed and documented: a precondition naming anything else is
/// rejected ([`crate::DiagramError::UnknownPreconditionField`]) rather than
/// silently ignored. `object` is always tracked — every committed touch of an
/// object bumps it. The remaining names are bumped when a committed operation
/// actually changes that field of the object, which is what makes field-level
/// conflict detection (Spec §5.1: "same field edited twice") possible for
/// comments, note text, positions and the like.
///
/// The wire contract mirrors these strings 1:1; a decoder that meets an
/// unknown wire value must reject it rather than map it onto a default.
pub mod fields {
    /// Whole-object version: bumped by every committed touch of the object.
    pub const OBJECT: &str = "object";
    /// A column's ordinal position.
    pub const ORDINAL: &str = "ordinal";
    /// Display name of a diagram, schema, entity, column, constraint, index,
    /// type or area.
    pub const NAME: &str = "name";
    /// Note text.
    pub const TEXT: &str = "text";
    /// Comment field of a diagram, schema, entity or column.
    pub const COMMENT: &str = "comment";
    /// SQL definition of a view or user-defined type.
    pub const DEFINITION: &str = "definition";
    /// SQL expression of a constraint or index predicate.
    pub const EXPRESSION: &str = "expression";
    /// An entity's ordered column list.
    pub const COLUMNS: &str = "columns";
    /// A relationship's ordered column pairs.
    pub const COLUMN_PAIRS: &str = "column_pairs";
    /// A relationship's declared cardinality.
    pub const CARDINALITY: &str = "cardinality";
    /// A relationship's or foreign key's ON DELETE action.
    pub const ON_DELETE: &str = "on_delete";
    /// A relationship's or foreign key's ON UPDATE action.
    pub const ON_UPDATE: &str = "on_update";
    /// A note's anchor.
    pub const ANCHOR: &str = "anchor";
    /// The world rectangle of an area or note.
    pub const RECT: &str = "rect";
    /// An area's member entities.
    pub const MEMBERS: &str = "members";
    /// An area's enclosing area.
    pub const PARENT: &str = "parent";
    /// Whether an area's content is collapsed.
    pub const COLLAPSED: &str = "collapsed";
    /// Color of an entity, area or note.
    pub const COLOR: &str = "color";
    /// A note's visual style.
    pub const STYLE: &str = "style";
    /// Kind of a constraint, relationship, custom type or entity.
    pub const KIND: &str = "kind";
    /// Whether a column accepts NULL.
    pub const NULLABLE: &str = "nullable";
    /// A column's default expression.
    pub const DEFAULT: &str = "default";
    /// A column's identity/generated classification.
    pub const GENERATION: &str = "generation";
    /// A column's collation.
    pub const COLLATION: &str = "collation";
    /// A column's vendor type string.
    pub const RAW_TYPE: &str = "raw_type";
    /// A column's normalized SQLLY type.
    pub const NORMALIZED_TYPE: &str = "normalized_type";
    /// A column's length parameter.
    pub const LENGTH: &str = "length";
    /// A column's precision parameter.
    pub const PRECISION: &str = "precision";
    /// A column's scale parameter.
    pub const SCALE: &str = "scale";
    /// Whether an index enforces uniqueness.
    pub const UNIQUE: &str = "unique";
    /// An index's method (`btree`, `gin`, …).
    pub const METHOD: &str = "method";
    /// An index's partial predicate.
    pub const PREDICATE: &str = "predicate";
    /// An index's ordered key members.
    pub const KEYS: &str = "keys";
    /// An index's covering columns.
    pub const INCLUDES: &str = "includes";
    /// The name of a relationship's backing constraint.
    pub const CONSTRAINT_NAME: &str = "constraint_name";
    /// Whether and how a constraint is enforced.
    pub const ENFORCEMENT: &str = "enforcement";
    /// A custom type's dependency list.
    pub const DEPENDENCIES: &str = "dependencies";
    /// The schema a custom type lives in.
    pub const SCHEMA: &str = "schema";
    /// A relationship's source endpoint.
    pub const SOURCE: &str = "source";
    /// A relationship's target endpoint.
    pub const TARGET: &str = "target";
    /// A relationship's provenance.
    pub const PROVENANCE: &str = "provenance";
    /// An entity's canvas position.
    pub const POSITION: &str = "position";
    /// An entity's display mode (compact vs expanded).
    pub const DISPLAY_MODE: &str = "display_mode";
    /// A schema's identifier comparison policy.
    pub const COMPARISON: &str = "comparison";
    /// Diagram-level namespaced extensions.
    pub const EXTENSIONS: &str = "extensions";
    /// An entity's card size on the canvas.
    pub const SIZE: &str = "size";
    /// An entity's imported source identity.
    pub const SOURCE_IDENTITY: &str = "source_identity";
    /// An index's vendor-specific properties map.
    pub const VENDOR_PROPERTIES: &str = "vendor_properties";
    /// A relationship's manual edge waypoints.
    pub const WAYPOINTS: &str = "waypoints";
    /// The diagram's entity draw order (diagram-object field).
    pub const Z_ORDER: &str = "z_order";

    /// Every known field, in strictly ascending lexicographic order. The
    /// protocol maps these strings 1:1; unknown wire values are rejected at
    /// decode.
    pub const ALL: &[&str] = &[
        ANCHOR,
        CARDINALITY,
        COLLAPSED,
        COLLATION,
        COLOR,
        COLUMN_PAIRS,
        COLUMNS,
        COMMENT,
        COMPARISON,
        CONSTRAINT_NAME,
        DEFAULT,
        DEFINITION,
        DEPENDENCIES,
        DISPLAY_MODE,
        ENFORCEMENT,
        EXPRESSION,
        EXTENSIONS,
        GENERATION,
        INCLUDES,
        KEYS,
        KIND,
        LENGTH,
        MEMBERS,
        METHOD,
        NAME,
        NORMALIZED_TYPE,
        NULLABLE,
        OBJECT,
        ON_DELETE,
        ON_UPDATE,
        ORDINAL,
        PARENT,
        POSITION,
        PRECISION,
        PREDICATE,
        PROVENANCE,
        RAW_TYPE,
        RECT,
        SCALE,
        SCHEMA,
        SIZE,
        SOURCE,
        SOURCE_IDENTITY,
        STYLE,
        TARGET,
        TEXT,
        UNIQUE,
        VENDOR_PROPERTIES,
        WAYPOINTS,
        Z_ORDER,
    ];

    /// True when `field` names a tracked precondition field.
    #[must_use]
    pub fn is_known(field: &str) -> bool {
        ALL.binary_search(&field).is_ok()
    }

    /// Recovers the `'static` spelling of a known field name, or `None`.
    ///
    /// This is how the engine's serde impl for [`super::Precondition`]
    /// rebuilds its `&'static str` field from decoded wire or JSON input
    /// without leaking memory: unknown names fail the deserialization.
    #[must_use]
    pub fn lookup(field: &str) -> Option<&'static str> {
        ALL.binary_search(&field).ok().map(|idx| ALL[idx])
    }
}

/// The expected version of an `(object, field)` pair a batch relies on.
///
/// Versions start at zero for objects that do not exist yet — so a
/// precondition with `expected_version: 0` doubles as a "must not exist"
/// guard — and are bumped by [`crate::DocumentHead`] once per accepted batch
/// that touches the pair. `field` is one of the names in [`fields`].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Serialize)]
pub struct Precondition {
    /// The object whose field is pinned.
    pub object_id: ObjectId,
    /// The pinned field; see [`fields`]. `'static` because the engine owns
    /// the closed name list.
    pub field: &'static str,
    /// The version the submitting client last observed.
    pub expected_version: u64,
}

impl<'de> Deserialize<'de> for Precondition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Shadow {
            object_id: ObjectId,
            field: String,
            expected_version: u64,
        }
        let shadow = Shadow::deserialize(deserializer)?;
        let field = fields::lookup(&shadow.field).ok_or_else(|| {
            serde::de::Error::custom(format!("unknown precondition field `{}`", shadow.field))
        })?;
        Ok(Self {
            object_id: shadow.object_id,
            field,
            expected_version: shadow.expected_version,
        })
    }
}

/// One atomic command: an ordered list of operations applied together, or
/// not at all.
///
/// `base_revision` is the head revision the submitter saw; the authoritative
/// head rejects stale batches. `command_id` doubles as the idempotency key
/// within a diagram (the room dedupes by `(actor, command_id)`; the engine's
/// head additionally refuses to commit the same `command_id` twice).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct CommandBatch {
    /// The diagram this batch mutates. Must match the engine state's ID.
    pub diagram_id: DiagramId,
    /// Idempotency key, unique per diagram and actor.
    pub command_id: CommandId,
    /// Who submitted the batch. Filled in by the room from the authenticated
    /// session; never trusted from the wire.
    pub actor: ActorId,
    /// The head revision the submitter based this batch on.
    pub base_revision: u64,
    /// The operations, applied in order.
    pub operations: Vec<Operation>,
    /// Field/object version pins that must hold for the batch to apply.
    pub preconditions: Vec<Precondition>,
}

#[cfg(test)]
mod tests {
    use super::{CommandBatch, ObjectId, Precondition, fields};
    use crate::operation::Operation;
    use sqlly_diagram_model::{ActorId, CommandId, DiagramId};

    fn uid(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n)
    }

    #[test]
    fn every_declared_field_is_known_and_lookup_recovers_it() {
        for pair in fields::ALL.windows(2) {
            assert!(
                pair[0] < pair[1],
                "fields::ALL must be strictly lexicographically sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        for field in fields::ALL {
            assert!(fields::is_known(field), "{field} must be known");
            assert_eq!(fields::lookup(field), Some(*field));
        }
        assert!(!fields::is_known("no_such_field"));
        assert_eq!(fields::lookup("no_such_field"), None);
    }

    #[test]
    fn precondition_serde_round_trips_through_the_static_field_list() {
        let precondition = Precondition {
            object_id: ObjectId::from(uid(9)),
            field: fields::NAME,
            expected_version: 4,
        };
        let json = serde_json::to_string(&precondition).expect("serialize");
        assert_eq!(
            serde_json::from_str::<Precondition>(&json).expect("deserialize"),
            precondition
        );
    }

    #[test]
    fn precondition_serde_rejects_unknown_field_names() {
        let json = r#"{"object_id":"00000000-0000-0000-0000-000000000001","field":"voice","expected_version":1}"#;
        assert!(serde_json::from_str::<Precondition>(json).is_err());
    }

    #[test]
    fn object_id_display_and_conversions() {
        let id = ObjectId::from(uid(0xabc));
        assert_eq!(id.to_string(), "00000000-0000-0000-0000-000000000abc");
        assert_eq!(uuid::Uuid::from(id), uid(0xabc));
        assert!(ObjectId::NIL.is_nil());
    }

    #[test]
    fn command_batch_serde_round_trips() {
        let batch = CommandBatch {
            diagram_id: DiagramId::from(uid(1)),
            command_id: CommandId::from(uid(2)),
            actor: ActorId::from(uid(3)),
            base_revision: 7,
            operations: vec![Operation::RenameDiagram("renamed".into())],
            preconditions: vec![Precondition {
                object_id: ObjectId::from(uid(1)),
                field: fields::OBJECT,
                expected_version: 2,
            }],
        };
        let json = serde_json::to_string(&batch).expect("serialize");
        assert_eq!(
            serde_json::from_str::<CommandBatch>(&json).expect("deserialize"),
            batch
        );
    }
}
