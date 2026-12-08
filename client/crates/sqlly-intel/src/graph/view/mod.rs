//! Pure model behind the graph result view (features 10–14): everything the
//! app's canvas needs that is not drawing.
//!
//! - [`layout`]: deterministic force-directed layout with incremental
//!   placement for expanded nodes (10, 11).
//! - [`viewport`]: pan/zoom transform, fit-to-bounds and hit testing.
//! - [`style`]: label colors, icons, captions and size-by-property (13).
//! - [`path`]: a result path as a chain of steps with properties (12).
//! - [`selection`]: grid rows ↔ graph elements (14).
//! - [`expand`]: which graph a query targets, the expand request for a
//!   clicked node, and merging the next hop back in (11).
//!
//! No UI types; all wasm-safe.

pub mod expand;
pub mod layout;
pub mod path;
pub mod selection;
pub mod style;
pub mod viewport;

pub use expand::{
    ExpandBlocker, ExpandOutcome, QueryGraphContext, context_for_query, expand_request_for_node,
    merge_expansion,
};
pub use layout::{ForceLayout, LayoutParams, Vec2};
pub use path::{PathChain, PathStep, chains_for_row};
pub use selection::{GraphElement, LinkedSelection};
pub use style::{LabelStyle, NodeIcon, NodeVisual, StyleRules};
pub use viewport::{Rect, Viewport};
