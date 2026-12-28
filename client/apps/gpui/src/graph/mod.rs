//! Property graph UI. Pure graph logic lives in `sqlly_lang::graph` (model,
//! patterns) and `sqlly_intel::graph` (SQL generation, catalogs, result
//! extraction); this module holds only gpui wiring, one file per parallel
//! slice (see `docs/graph/ownership.md`). Each slice wires its entry point
//! (results toolbar, schema tree, editor menus, command palette) with a
//! one-line hook in the owning surface's file.

pub mod age_highlight;
pub mod capability;
pub mod convert_actions;
pub mod designer;
pub mod editor_intel;
pub mod expand;
pub mod falkordb;
pub mod fk_generate_dialog;
pub mod highlight;
pub mod index_advisor_view;
pub mod layout;
pub mod linked_selection;
mod masked;
pub mod path_view;
pub mod plan_overlay;
pub mod result_view;
pub mod schema_diagram;
pub mod schema_tree;
pub mod sqlserver_lint;
pub mod stats_panel;
pub mod studio;
pub mod style;
