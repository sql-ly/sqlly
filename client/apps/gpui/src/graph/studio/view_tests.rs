//! Windowed tests of the Studio view against the stub services (no
//! server): it opens and settles, a failed request keeps the scene, the
//! keyboard walks and edits the scene, and a drag released outside the
//! canvas ends cleanly.

use gpui::{Modifiers, MouseButton, point, px};
use serde_json::Map;
use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};
use sqlly_intel::graph::studio::identity::{KeyValue, NodeIdentity};
use sqlly_intel::graph::studio::scene::{DeltaNode, ExpansionKind, GraphDelta, SceneStatus};
use sqlly_intel::graph::studio::schema::TypeId;
use sqlly_services::Services;

use super::view::{CanvasDrag, LoadState, StudioView};
use crate::tool_dialog::ToolDialogContext;

fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
}

fn test_context() -> ToolDialogContext {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let profile = ConnectionProfile::sql_login("test", "host", "sa", secret);
    ToolDialogContext::new(profile, Services::new())
}

fn open_view(
    cx: &mut gpui::TestAppContext,
) -> (gpui::Entity<StudioView>, &mut gpui::VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    ensure_components_initialized(cx);
    cx.dispatcher.allow_parking();
    let (view, cx) = cx.add_window_view(|window, cx| {
        StudioView::new(test_context(), "Sales".to_string(), None, window, cx)
    });
    // The probe and schema load hop through the tokio runtime; poll until
    // they land (wall-clock bound, as in the relationship graph tests).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if view.read_with(cx, |v, _| v.schema_state != LoadState::Loading) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    (view, cx)
}

/// Put `n` customers on the canvas in a row, 120 units apart.
fn seed(view: &mut StudioView, n: usize) -> Vec<String> {
    let scope = view.scene.scope.clone();
    let ticket = view.scene.begin(ExpansionKind::Search, "seed", Vec::new());
    let nodes: Vec<DeltaNode> = (0..n)
        .map(|i| DeltaNode {
            id: NodeIdentity::new(scope.clone(), "dbo.Customer", vec![KeyValue::Int(i as i64)]),
            type_id: TypeId::new("dbo.Customer"),
            caption: format!("Customer {i}"),
            properties: Map::new(),
        })
        .collect();
    view.scene
        .apply(
            &ticket,
            GraphDelta {
                nodes,
                ..GraphDelta::default()
            },
            true,
        )
        .unwrap();
    let ids: Vec<String> = view.scene.nodes().map(|n| n.id.canonical()).collect();
    for (i, id) in ids.iter().enumerate() {
        view.positions.insert(id.clone(), (i as f32 * 120.0, 0.0));
    }
    ids
}

#[gpui::test]
fn opens_and_settles_without_a_server(cx: &mut gpui::TestAppContext) {
    let (view, cx) = open_view(cx);
    view.read_with(cx, |v, _| {
        // The stub metadata service has no tables: the window settles into
        // an honest state instead of hanging in Loading.
        assert_ne!(v.schema_state, LoadState::Loading);
        assert_ne!(v.probe_state, LoadState::Loading);
        assert!(v.scene.is_empty());
        assert!(v.requests.is_empty());
    });
}

#[gpui::test]
fn a_failed_request_keeps_the_scene(cx: &mut gpui::TestAppContext) {
    // G19: errors are reported and the prior scene stays.
    let (view, cx) = open_view(cx);
    let ids = view.update(cx, |v, cx| {
        let ids = seed(v, 2);
        let pk = sqlly_services::metadata::PrimaryKeyRow {
            schema: "dbo".into(),
            table: "Customer".into(),
            column: "Id".into(),
            key_ordinal: 1,
        };
        let id_col = sqlly_services::BulkColumnRow {
            schema: "dbo".into(),
            object: "Customer".into(),
            column: "Id".into(),
            type_name: Some("int".into()),
            nullable: Some(false),
            is_identity: false,
        };
        v.relational = Some(sqlly_intel::graph::studio::relational::build_schema(
            &super::backend::relational_input(
                sqlly_lang::sqlmodel::DatabaseType::SqlServer,
                &[("dbo".into(), "Customer".into(), false)],
                &[],
                &[pk],
                &[id_col],
            ),
        ));
        v.schema = v.relational.clone().unwrap();
        v.search_text = "Customer".into();
        v.run_search(cx);
        ids
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if view.read_with(cx, |v, _| v.requests.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    view.read_with(cx, |v, _| {
        let last = v.scene.expansions().last().unwrap();
        assert_eq!(last.status, SceneStatus::Failed);
        assert!(last.error.is_some());
        for id in &ids {
            assert!(v.scene.node(id).is_some(), "the scene was kept");
        }
        assert!(v.notice.is_some());
    });
}

#[gpui::test]
fn keyboard_walks_inspects_and_removes(cx: &mut gpui::TestAppContext) {
    // G31: select, inspect and dismiss without a pointer.
    let (view, cx) = open_view(cx);
    let ids = view.update_in(cx, |v, window, cx| {
        window.focus(&v.focus_handle, cx);
        seed(v, 3)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab");
    view.read_with(cx, |v, _| {
        assert_eq!(v.focus_node.as_deref(), Some(ids[0].as_str()));
        assert!(v.scene.selection.contains(&ids[0]));
    });
    cx.simulate_keystrokes("right");
    view.read_with(cx, |v, _| {
        assert_eq!(v.focus_node.as_deref(), Some(ids[1].as_str()))
    });
    cx.simulate_keystrokes("space");
    view.read_with(cx, |v, _| {
        assert_eq!(
            v.inspected,
            Some(super::view::Inspected::Node(ids[1].clone()))
        );
    });
    cx.simulate_keystrokes("shift-tab");
    view.read_with(cx, |v, _| {
        assert_eq!(v.focus_node.as_deref(), Some(ids[0].as_str()))
    });
    cx.simulate_keystrokes("delete");
    view.read_with(cx, |v, _| {
        assert!(v.scene.node(&ids[0]).is_none());
        assert_eq!(v.scene.node_count(), 2);
    });
    // Undo is a scene action, ⌘Z / Ctrl+Z.
    view.update(cx, |v, cx| v.undo(cx));
    view.read_with(cx, |v, _| assert_eq!(v.scene.node_count(), 3));
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |v, _| assert!(v.scene.selection.is_empty()));
}

#[gpui::test]
fn a_drag_released_outside_the_canvas_ends_and_pins(cx: &mut gpui::TestAppContext) {
    // G30: the release arrives through window-level listeners.
    let (view, cx) = open_view(cx);
    let ids = view.update(cx, |v, _| seed(v, 1));
    cx.run_until_parked();
    let Some(bounds) = view.read_with(cx, |v, _| v.canvas_bounds.get()) else {
        panic!("canvas was not painted");
    };
    let node_screen = view.read_with(cx, |v, _| v.camera.to_screen(v.positions[&ids[0]]));
    let at = point(
        bounds.origin.x + px(node_screen.0),
        bounds.origin.y + px(node_screen.1),
    );
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    // Drag up into the toolbar, outside the canvas, and let go there.
    let outside = point(at.x + px(40.0), bounds.origin.y - px(20.0));
    cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
    view.read_with(cx, |v, _| {
        assert_eq!(v.drag, CanvasDrag::None, "no stuck drag");
        let node = v.scene.node(&ids[0]).unwrap();
        assert!(node.pinned, "dropping pins the node");
        let p = v.positions[&ids[0]];
        assert!(p.0 > 10.0, "the node followed the pointer: {p:?}");
    });
}
