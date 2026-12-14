//! Pure geometry for SQLLY Diagram Studio: camera transforms, a world-space
//! spatial index, orthogonal edge routing and deterministic automatic layout.
//!
//! The crate is renderer-agnostic and WASM-portable: no GPUI, no rendering
//! backend, no system clock, no OS RNG. All world coordinates are logical
//! pixels in signed 1/16-unit fixed point ([`Fixed`]); the model crate's
//! `LogicalPx(i64)` maps 1:1 by integer value (`Fixed::from_raw(logical.0)` /
//! `fixed.raw() == logical.0`).
//!
//! - [`camera::Camera`]: pan/zoom with clamped zoom (`MIN_ZOOM`..=`MAX_ZOOM`),
//!   pointer-centric zoom and fit transforms, in DPI-independent logical pixels.
//! - [`spatial::SpatialIndex`]: incremental rstar R-tree over port/card/edge
//!   regions; `card_obstacles` feeds the router.
//! - [`hit`]: hit testing with the Spec §9 priority (field ports > cards >
//!   edges > background).
//! - [`route`]: orthogonal routing with obstacle avoidance, manual waypoint
//!   passthrough, parallel-edge offsets and self-loop shapes.
//! - [`layout`]: deterministic layered (or grid) automatic layout with pinned
//!   and hidden nodes, progress polling and cancellation.

#![forbid(unsafe_code)]

pub mod camera;
pub mod fixed;
pub mod hit;
pub mod layout;
pub mod route;
pub mod spatial;

pub use camera::{Camera, MAX_ZOOM, MIN_ZOOM, ScreenPos, clamp_zoom};
pub use fixed::{Fixed, MAX_COORD_LOGICAL, Point, Rect, Size, UNITS_PER_PIXEL};
pub use hit::{Hit, hit_test, hit_test_with_z, hits_in_rect, hits_in_rect_with_z};
pub use layout::{DEFAULT_NODE_SIZE, LayoutMode, LayoutOptions, layout};
pub use route::{Port, RouteOptions, Side, parallel_edge, route, self_loop, self_loop_with_lane};
pub use spatial::{Region, RegionHandle, RegionKind, SpatialIndex};

/// A stage of [`layout`] returned false from its progress closure.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
#[error("layout was cancelled")]
pub struct Cancelled;
