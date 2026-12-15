//! `sqlly-diagram-ui-web` — browser/WASM Canvas2D renderer and engineering
//! smoke harness for SQLLY Diagram Studio (Spec §§3.1, 9, 14).
//!
//! - [`canvas2d`]: renderer-neutral [`canvas2d::Canvas2dOp`] command emitter
//!   lowering [`sqlly_diagram_scene::DrawList`] into deterministic Canvas2D
//!   instructions, plus a `wasm32` executor for
//!   `web_sys::CanvasRenderingContext2d`.
//! - [`events`]: DOM pointer, wheel and keyboard event bridge into
//!   [`sqlly_diagram_scene::SceneController`].
//! - `wasm` (`wasm32` only): `wasm_bindgen` [`wasm::DiagramWebCanvas`] smoke
//!   harness binding an HTML `<canvas>` element and exposing
//!   `sqlly-diagram-transport-remote`'s browser WebSocket and gRPC-Web clients.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod canvas2d;
pub mod events;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

pub use canvas2d::{
    Canvas2dOp, Canvas2dStroke, CanvasTextAlign, CanvasTextBaseline, CanvasTheme,
    DEFAULT_DASH_PATTERN, MinimapCard, MinimapOverlay, arrow_wings, emit_canvas2d_ops,
    emit_canvas2d_ops_from_primitives, format_font, format_rgba, header_ink_for,
};
pub use events::{
    DOM_DELTA_LINE, DOM_DELTA_PAGE, DOM_DELTA_PIXEL, DomEvent, DomKeyEvent, DomModifiers,
    DomPointerEvent, DomWheelEvent, dispatch_dom_event, map_pointer_button,
};

#[cfg(target_arch = "wasm32")]
pub use canvas2d::{
    draw_minimap_on_canvas2d, execute_canvas2d_ops, execute_draw_list_on_canvas2d,
    execute_draw_list_on_canvas2d_themed,
};
#[cfg(target_arch = "wasm32")]
pub use wasm::DiagramWebCanvas;
