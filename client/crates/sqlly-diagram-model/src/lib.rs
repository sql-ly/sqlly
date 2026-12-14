//! `sqlly-diagram-model` — the canonical typed document model for Diagram
//! Studio.
//!
//! This crate owns the diagram document's shape: typed IDs, fixed-point
//! geometry, the [`Diagram`] aggregate and every record it carries, the
//! validation invariants, the deterministic canonical hash, deletion
//! previews and the local-only [`PersonalView`]. The reducer, protocol,
//! interchange and persistence crates all build on these exact types (see
//! `docs/diagram-studio/CONTRACTS.md`).
//!
//! # Boundaries
//!
//! - No GPUI, no database drivers, no server runtimes.
//! - No system clock, OS RNG, threads, filesystem or networking anywhere:
//!   IDs and time arrive through command inputs, so the reducer and the
//!   canonical hash stay deterministic and the crate compiles for
//!   `wasm32-unknown-unknown`.
//! - Unknown data is preserved, never reinterpreted: vendor type strings and
//!   extension fields ride along verbatim within documented size limits.

#![forbid(unsafe_code)]

pub mod canonical;
pub mod cascade;
pub mod coords;
pub mod dialect;
pub mod document;
pub mod extensions;
pub mod ids;
pub mod validation;
pub mod view;

pub use crate::canonical::{canonical_hash, canonical_hash_hex, to_json};
pub use crate::cascade::{CascadePreview, CascadeRemoval, preview_cascade};
pub use crate::coords::{LogicalPx, ParseLogicalPxError, Point, Rect, Size};
pub use crate::dialect::{Dialect, IdentifierPolicy, NameComparison};
pub use crate::document::{
    Area, Cardinality, Column, Constraint, ConstraintKind, CustomType, CustomTypeKind, DefaultExpr,
    Diagram, DiagramLayout, DisplayMode, EnforcementMeta, Entity, EntityKind, FORMAT_VERSION,
    GenerationKind, Index, IndexKey, Note, NoteAnchor, NoteStyle, Provenance, ReferentialAction,
    Relationship, RelationshipKind, Rgba8, Schema, SortDirection, SourceCapabilities,
    SourceDescriptor, SourceIdentity,
};
pub use crate::extensions::{ExtensionBag, ExtensionError};
pub use crate::ids::{
    ActorId, AreaId, ColumnId, CommandId, ConstraintId, DiagramId, EntityId, IndexId, NoteId,
    RelationshipId, SchemaId, SessionId, SourceId, TypeId,
};
pub use crate::validation::{Diagnostic, Severity, SubjectId, validate};
pub use crate::view::{CameraState, PersonalView, ThemePreference, ViewFilters};
