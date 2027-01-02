//! The Graph Database Studio window (spec `docs/graph/studio-spec.md`,
//! design `docs/graph/studio.md`): search, expand, inspect and find paths
//! on a canvas, over a native graph or a relational graph built from
//! foreign keys, on every SQL engine and on FalkorDB.
//!
//! - [`model`]: camera, hit testing, edge geometry, keyboard order, the
//!   read-only gate and request bookkeeping (pure, unit tested).
//! - [`backend`]: the one place the window calls the pure Studio core
//!   (schema builders, search parser, probe, export, saved projects).
//! - [`view`]: window state and the request pipeline.
//! - `input`, `paint`, `render`: pointer/keyboard, canvas painting, layout.

pub mod backend;
mod input;
pub mod model;
mod paint;
mod render;
pub mod view;
#[cfg(test)]
mod view_tests;

use gpui::{App, AppContext as _, Bounds, Entity, SharedString, px, size};
use sqlly_lang::sqlmodel::DatabaseType;

pub use view::StudioView;

use crate::capabilities::Capability;
use crate::tool_dialog::ToolDialogContext;

/// Whether the Studio can open for an engine: every SQL engine (relational
/// mode at least) and the Redis family, where the window's probe decides
/// whether FalkorDB is there. Other command engines have no graph.
pub fn availability(db: DatabaseType) -> Capability {
    use DatabaseType::*;
    match db {
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
            Capability::Available
        }
        db if db.is_command_engine() || db.is_document_store() => {
            Capability::Unavailable("graph.studio.unavailable_engine")
        }
        Lance | LanceDb => Capability::Unavailable("lance.metadata.unsupported"),
        _ => Capability::Available,
    }
}

/// The window's title: "Graph Database Studio — <database>". Also drawn in
/// the Studio's own title bar.
pub(crate) fn window_title(database: &str) -> String {
    if database.is_empty() {
        crate::localization::text("graph.studio.window.title")
    } else {
        crate::localization::format(
            "graph.studio.window.database_title",
            &[("database", database)],
        )
    }
}

/// Open the Studio in its own window. `seed` is a `(schema, table)` to
/// sample once the schema is loaded ("Explore in Graph Studio" on a table).
/// Returns the view so the host can subscribe to its events.
pub fn open_studio_window(
    context: ToolDialogContext,
    database: String,
    seed: Option<(String, String)>,
    cx: &mut App,
) -> Option<Entity<StudioView>> {
    let title = window_title(&database);
    let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
    let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<StudioView>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot_in = slot.clone();
    let opened = cx.open_window(
        crate::window_menu_bar::secondary_window_options(SharedString::from(title), bounds),
        move |window, cx| {
            let view = cx.new(|cx| {
                StudioView::new(context.clone(), database.clone(), seed.clone(), window, cx)
            });
            window.focus(&view.read(cx).focus_handle.clone(), cx);
            *slot_in.borrow_mut() = Some(view.clone());
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        },
    );
    if opened.is_err() {
        return None;
    }
    slot.borrow_mut().take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sql_engine_and_redis_can_open_the_studio() {
        assert!(availability(DatabaseType::SqlServer).is_available());
        assert!(availability(DatabaseType::Sqlite).is_available());
        assert!(availability(DatabaseType::Redis).is_available());
    }

    #[test]
    fn lance_datasets_do_not_open_the_relational_graph_studio() {
        assert!(!availability(DatabaseType::Lance).is_available());
        assert!(!availability(DatabaseType::LanceDb).is_available());
    }
}
