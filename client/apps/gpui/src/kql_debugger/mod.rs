//! Interactive KQL pipeline debugger (KST-004): a per-tab right-hand panel
//! listing every `|` stage of the Kusto statement under the caret, running a
//! chosen prefix as a bounded preview, and showing what flows out of it
//! (rows, columns vs. the previous stage, and the exact request sent).
//!
//! Nothing runs while you type: edits only re-plan locally. Requests go one
//! at a time through the normal query service.

#![cfg(not(target_arch = "wasm32"))]

#[cfg(debug_assertions)]
mod demo;
pub mod join_checks;
pub mod lost_row;
pub mod model;
pub mod run;
pub mod text;
mod view;
pub mod what_if;

pub use view::{KqlDebuggerEvent, KqlDebuggerPanel};

/// Default width of the panel beside the editor, in logical pixels.
pub const DEFAULT_PANEL_WIDTH: f32 = 440.0;
/// Width bounds for the panel's divider drag.
pub const MIN_PANEL_WIDTH: f32 = 320.0;
pub const MAX_PANEL_WIDTH: f32 = 900.0;
