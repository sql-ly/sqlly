//! Graph Database Studio: the backend-neutral half of the visual graph
//! explorer (search, expand, inspect, find paths, build patterns, stage
//! edits) described in `docs/graph/studio.md`.
//!
//! The Studio works in three graph modes over one shared model:
//! - **native**: a real graph on the server (SQL Server node/edge tables,
//!   SQL/PGQ property graphs on PostgreSQL 19, Oracle 23ai and DuckPGQ,
//!   Apache AGE, FalkorDB);
//! - **relational**: a virtual graph built from tables, keys and foreign
//!   keys, on every SQL engine SQLly connects to, with no schema change;
//! - **mapped**: an arbitrary result set mapped to nodes and edges.
//!
//! Layering:
//! - [`identity`]: scoped node/edge identities that never collide across
//!   connections, databases, tables or modes.
//! - [`schema`]: [`StudioSchema`], the node and edge *types* the Studio can
//!   show, whatever mode they came from.
//! - [`target`]: [`StudioTarget`], what the connected engine can run.
//! - [`ir`]: the typed query IR (search, expand, pattern, path) every
//!   generated query is compiled from.
//! - [`compile`]: IR → SQL (or Cypher) per target, plus the result mapping
//!   that turns the rows back into graph elements.
//! - [`scene`]: what is on the canvas, with provenance, pins, hiding, caps
//!   and request generations.
//!
//! Everything here is pure and wasm-safe; the app executes the SQL.

pub mod algorithms;
pub mod compile;
pub mod export;
pub mod identity;
pub mod ir;
pub mod layout;
pub mod mapping;
pub mod native;
pub mod persist;
pub mod perspective;
pub mod probe;
pub mod relational;
pub mod scene;
pub mod schema;
pub mod search;
pub mod sqltext;
pub mod target;
pub mod writes;

pub use compile::{CompileError, CompiledQuery, QueryParam, RowMapping, compile};
pub use identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
pub use ir::{
    CompareOp, Direction, ExpandSpec, Limits, PathSpec, PatternEdge, PatternNode, PatternSpec,
    Predicate, Projection, SearchSpec, StudioQuery,
};
pub use scene::{ExpansionId, Scene, SceneCommand, SceneEdge, SceneError, SceneNode, SceneStatus};
pub use schema::{
    EdgeTypeDef, EdgeTypeKind, NodeTypeDef, PropertyInfo, SchemaWarning, StudioSchema, TypeId,
};
pub use target::{StudioCapabilities, StudioTarget};
