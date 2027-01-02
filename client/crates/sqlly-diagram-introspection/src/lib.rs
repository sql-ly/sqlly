//! `sqlly-diagram-introspection` — database introspection DTOs, the engine
//! capability table and the three-way refresh merge for Diagram Studio
//! (Spec §8).
//!
//! The crate is the *contract* layer between catalog metadata providers
//! and the diagram pipeline:
//!
//! - [`scope`] / [`request`] / [`boundary`] — what to import and what may
//!   cross the boundary, with explicit allow/deny rules and the spec's
//!   four-variant boundary policy.
//! - [`dto`] / [`result`] — normalized, ID-free import records with
//!   per-object provenance (provider id, qualified name, fingerprint, DDL
//!   line) and diagnostics. No credentials in any DTO, ever.
//! - [`capabilities`] — the six-engine metadata capability table from
//!   Spec §8, as queryable data.
//! - [`refresh`] — the deterministic three-way merge: baseline import
//!   snapshot vs fresh introspection vs the user's diagram edits.
//! - [`native`] (feature `native`) — the adapter mapping SQLLY's existing
//!   metadata objects (`sqlly-core`'s object model) into the DTOs.
//!
//! # Boundaries
//!
//! - No GPUI, no database drivers, no engine code, no server runtimes.
//!   The `native` feature maps `sqlly-core` metadata *records*; it never
//!   queries anything.
//! - No system clock, OS RNG, threads, filesystem or networking: the
//!   merge and the fingerprinting are pure functions, so the crate builds
//!   for `wasm32-unknown-unknown` with default features.
//! - Credentials never enter a DTO. `CatalogRef::connection_ref` names an
//!   entry in SQLLY's local connection store; the store is where secrets
//!   live.

#![forbid(unsafe_code)]

pub mod boundary;
pub mod capabilities;
pub mod design_diff;
pub mod dto;
pub mod materialize;
pub mod refresh;
pub mod request;
pub mod result;
pub mod scope;

#[cfg(feature = "native")]
pub mod native;

pub use crate::boundary::{
    BoundaryKinds, BoundaryObjectKind, BoundaryPolicy, BoundaryReference, ImportRequest, KindRule,
    ReferenceDecision, boundary_diagnostics, decide_kind, decide_reference, placeholder_for,
    resolve_references,
};
pub use crate::capabilities::{
    CAPABILITIES, DiagramFeature, EngineCapability, FeatureSupport, MetadataSource, capabilities,
    metadata_source,
};
pub use crate::dto::{
    ImportedColumn, ImportedConstraint, ImportedConstraintKind, ImportedCustomType, ImportedIndex,
    ImportedIndexKey, ImportedPlaceholder, ImportedReference, ImportedTable, ImportedView,
    MetadataArea, MetadataCoverage, MetadataGapCause, SourceProvenance,
};
pub use crate::materialize::{
    MaterializedDiagram, RefreshApplication, RefreshSelection, apply_refresh_plan,
    materialize_diagram,
};
pub use crate::refresh::{
    AddedKind, Addition, Conflict, ConflictKind, ConflictResolution, EditPolicy, Move, MoveKind,
    RefreshInput, RefreshPlan, RefreshPolicy, Removal, RemovalTarget, Rename, RenameMapping,
    Update, UpdateField, UpdateTarget, plan_refresh,
};
pub use crate::request::ImportRequestError;
pub use crate::result::{
    DiagnosticSeverity, ImportDiagnostic, ImportDiagnostics, ImportResult, fingerprint_value,
};
pub use crate::scope::{
    CatalogRef, ImportScope, QualifiedEntityRef, SchemaRef, ScopeError, qualified_name,
};

#[cfg(feature = "native")]
pub use crate::native::{
    MappedTable, MappedView, NativeCatalogSnapshot, NativeCustomTypeRow, NativeForeignKeyRow,
    NativeTableInput, NativeViewRow, SourceEntityKind, build_import_result, map_catalog_snapshot,
    map_column, map_constraint, map_custom_type, map_database, map_index, map_table,
    map_table_with_foreign_keys, map_view, mappable_kind, normalize_type_name, not_exposed,
    parse_referential_action, permission_limited,
};
