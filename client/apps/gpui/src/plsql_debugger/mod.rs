//! The PL/SQL debugger panel beside an Oracle query tab: runs the tab's
//! block under `sqlly_engines::oracle::debug`, shows the stored code it stops
//! in, the call stack and the variables.
//!
//! The panel has its own source viewer because execution mostly stops in
//! packages no tab shows.

#![cfg(not(target_arch = "wasm32"))]

pub mod keys;
mod levels;
pub mod model;
mod text;
mod view;

pub use view::{PlsqlDebuggerEvent, PlsqlDebuggerPanel};

/// Width of the panel beside the editor, in logical pixels.
pub const DEFAULT_PANEL_WIDTH: f32 = 760.0;
pub const MIN_PANEL_WIDTH: f32 = 380.0;
pub const MAX_PANEL_WIDTH: f32 = 1100.0;
