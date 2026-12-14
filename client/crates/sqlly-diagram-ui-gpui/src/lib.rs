//! GPUI front end for SQLLY Diagram Studio.
//!
//! Module ownership is split by file: `canvas` (viewport, interactions,
//! cursor overlays) and `panels`/`studio` (inspector, lists, toolbars,
//! the composed `DiagramStudioView` root) are maintained separately and
//! must not be edited from the other side. `lib.rs` declares modules and
//! re-exports only; additions go through the coordinator.

pub mod canvas;
pub mod panels;
pub mod studio;
