//! Windowed gpui tests for the composed studio root, and the i18n
//! completeness check for the panels' keys.
//!
//! Per the repo rules: windowed tests install the component theme first and
//! wrap the root in `gpui_component::Root`.

mod support;

use gpui::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled as _, Window, div,
};
use gpui_component::Root;
use sqlly_diagram_client::DiagramSession;
use sqlly_diagram_model::{Diagram, DiagramId};
use sqlly_diagram_ui_gpui::studio::{DiagramIoHooks, DiagramStudioView, StudioEvent};
use std::sync::{Arc, Mutex};
use support::{ensure_components_initialized, open_session, test_clock, uuid};

// -- fixtures -----------------------------------------------------------------

/// A minimal stand-in canvas: the injected seam means the studio renders
/// any view in the center pane.
struct StubCanvas;

impl Render for StubCanvas {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().id("stub-canvas").flex().flex_1().child("canvas stub")
    }
}

/// Build the studio inside a `Root`-wrapped window (the repo's windowed-test
/// rule) and return the studio entity.
fn studio_in_window(
    cx: &mut gpui::TestAppContext,
    session: DiagramSession,
    canvas: Option<gpui::AnyView>,
) -> gpui::Entity<DiagramStudioView> {
    studio_in_window_with_hooks(cx, session, canvas, DiagramIoHooks::default())
}

/// [`studio_in_window`] with explicit io hooks.
fn studio_in_window_with_hooks(
    cx: &mut gpui::TestAppContext,
    session: DiagramSession,
    canvas: Option<gpui::AnyView>,
    hooks: DiagramIoHooks,
) -> gpui::Entity<DiagramStudioView> {
    ensure_components_initialized(cx);
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), move |window, cx| {
            let session = cx.new(|_| session);
            let studio = cx
                .new(|cx| DiagramStudioView::new(session, canvas, test_clock(), hooks, window, cx));
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    any_view
        .downcast::<DiagramStudioView>()
        .expect("the root wraps the studio")
}

// -- the composition -------------------------------------------------------------

#[gpui::test]
fn studio_composes_panels_over_an_open_session(cx: &mut gpui::TestAppContext) {
    let studio = studio_in_window(cx, open_session(), None);
    studio.update(cx, |studio, cx| {
        assert_eq!(studio.entity_list().read(cx).visible_count(cx), 2);
        assert!(studio.inspector().read(cx).selected_entity(cx).is_none());
        assert!(!studio.shows_empty_state(cx));
        assert!(studio.canvas().is_none(), "no canvas injected here");
        assert_eq!(
            studio.session().read(cx).state(),
            sqlly_diagram_client::SessionState::Open
        );
    });
}

#[gpui::test]
fn studio_with_injected_canvas_uses_it(cx: &mut gpui::TestAppContext) {
    ensure_components_initialized(cx);
    let canvas = cx.update(|cx| cx.new(|_| StubCanvas));
    let studio = studio_in_window(cx, open_session(), Some(canvas.into()));
    studio.update(cx, |studio, _cx| {
        assert!(studio.canvas().is_some(), "the stub canvas is injected");
    });
}

#[gpui::test]
fn studio_shows_the_empty_state_when_no_diagram_is_open(cx: &mut gpui::TestAppContext) {
    ensure_components_initialized(cx);
    let hooks = DiagramIoHooks::default();
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), move |window, cx| {
            // A session that never opened: no diagram bound.
            let session = cx.new(|_| {
                DiagramSession::new(
                    sqlly_diagram_model::ActorId::new(uuid(100)),
                    "tester",
                    Box::new(sqlly_diagram_client::engine_api::Reducer),
                    sqlly_diagram_client::SessionConfig::default(),
                )
            });
            let studio =
                cx.new(|cx| DiagramStudioView::new(session, None, test_clock(), hooks, window, cx));
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    let studio = any_view.downcast::<DiagramStudioView>().expect("studio");
    studio.update(cx, |studio, cx| {
        assert!(studio.shows_empty_state(cx));
        // New-entity on an unbound session fails cleanly into the status bar.
        studio.new_entity(cx);
        assert!(
            studio.last_error(cx).is_some(),
            "the no-schema error is surfaced"
        );
    });
}

// -- the studio's undo/redo wiring ------------------------------------------------

#[gpui::test]
fn studio_new_entity_then_undo_round_trips(cx: &mut gpui::TestAppContext) {
    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());

    // The toolbar's action, driven directly.
    studio.update(cx, |studio, cx| studio.new_entity(cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).optimistic().entities.len()),
        3
    );
    assert_eq!(cx.update(|cx| session.read(cx).pending().len()), 1);

    // Play the room: ACK + commit.
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 1));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert!(
        cx.update(|cx| studio.read(cx).history().read(cx).can_undo()),
        "the committed action is undoable"
    );

    // Undo: the inverse batch is queued; play it; the entity is gone.
    studio.update(cx, |studio, cx| studio.undo(cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).optimistic().entities.len()),
        2
    );
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 2));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().entities.len()),
        2
    );
    let history = cx.update(|cx| studio.read(cx).history());
    assert!(!cx.update(|cx| history.read(cx).can_undo()));
    assert!(cx.update(|cx| history.read(cx).can_redo()));

    // Redo brings it back.
    studio.update(cx, |studio, cx| studio.redo(cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).optimistic().entities.len()),
        3
    );
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 3));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().entities.len()),
        3
    );
    assert!(cx.update(|cx| history.read(cx).can_undo()));
    assert!(!cx.update(|cx| history.read(cx).can_redo()));
}

#[gpui::test]
fn studio_pump_reflects_a_rejection(cx: &mut gpui::TestAppContext) {
    use sqlly_diagram_protocol::wire;

    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());

    studio.update(cx, |studio, cx| studio.new_entity(cx));
    // The room rejects the batch (the panels' ops are valid here, so drive
    // the rejection wire directly).
    studio.update(cx, |studio, cx| {
        let command_id = session.read(cx).pending().entries()[0].batch.command_id;
        let rejection = wire::ServerEnvelope {
            body: Some(wire::server_envelope::Body::Result(wire::CommandResult {
                command_id: command_id.as_uuid().as_bytes().to_vec(),
                revision: 1,
                result: Some(wire::command_result::Result::Rejected(wire::Rejection {
                    code: wire::ErrorCode::DuplicateName as i32,
                    message: "duplicate name".into(),
                    ..Default::default()
                })),
            })),
        };
        let events = session.update(cx, |session, _| {
            session.handle_server_envelope(&rejection, 1)
        });
        studio.pump(events, cx);
    });
    assert_eq!(
        cx.update(|cx| session.read(cx).optimistic().entities.len()),
        2,
        "the overlay rolled back"
    );
    assert!(
        !cx.update(|cx| studio.read(cx).history().read(cx).can_undo()),
        "a rejected action never enters the history"
    );
    studio.update(cx, |studio, cx| {
        assert!(studio.last_error(cx).is_some(), "the rejection is surfaced");
    });
}

// -- save + export/import hooks ------------------------------------------------------

#[gpui::test]
fn save_hands_the_document_to_the_host_hook(cx: &mut gpui::TestAppContext) {
    let saved: Arc<Mutex<Option<Diagram>>> = Default::default();
    ensure_components_initialized(cx);
    let hook_saved = saved.clone();
    let hooks = DiagramIoHooks {
        save_diagram: Some(Arc::new(move |diagram: &Diagram| {
            *hook_saved.lock().unwrap() = Some(diagram.clone());
        })),
        ..Default::default()
    };
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), move |window, cx| {
            let session = cx.new(|_| open_session());
            let studio =
                cx.new(|cx| DiagramStudioView::new(session, None, test_clock(), hooks, window, cx));
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    let studio = any_view.downcast::<DiagramStudioView>().expect("studio");
    studio.update(cx, |studio, cx| studio.save(cx));
    let saved_diagram = saved
        .lock()
        .unwrap()
        .clone()
        .expect("the hook received the document");
    assert_eq!(saved_diagram.id, DiagramId::new(uuid(1)));
    assert_eq!(saved_diagram.name, "fixture");
}

#[gpui::test]
fn export_produces_an_artifact_through_the_hook(cx: &mut gpui::TestAppContext) {
    let artifacts: Arc<Mutex<Vec<sqlly_diagram_ui_gpui::panels::ExportArtifact>>> =
        Arc::new(Mutex::new(Vec::new()));
    ensure_components_initialized(cx);
    let hook_artifacts = artifacts.clone();
    let hooks = DiagramIoHooks {
        export_sink: Some(Arc::new(move |artifact, _| {
            hook_artifacts.lock().unwrap().push(artifact);
            gpui::Task::ready(())
        })),
        ..Default::default()
    };
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), move |window, cx| {
            let session = cx.new(|_| open_session());
            let studio =
                cx.new(|cx| DiagramStudioView::new(session, None, test_clock(), hooks, window, cx));
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    let studio = any_view.downcast::<DiagramStudioView>().expect("studio");
    studio.update(cx, |studio, cx| {
        studio.request_export(sqlly_diagram_ui_gpui::panels::ExportFormat::Json, cx);
    });
    let sink = artifacts.lock().unwrap();
    assert_eq!(sink.len(), 1, "the artifact reached the host");
    let artifact = &sink[0];
    assert!(artifact.is_text);
    assert!(String::from_utf8(artifact.bytes.clone()).is_ok());
}

#[gpui::test]
fn import_opens_a_new_diagram_through_the_event(cx: &mut gpui::TestAppContext) {
    use sqlly_diagram_ui_gpui::panels::ImportFormat;

    let opened: Arc<Mutex<Vec<Diagram>>> = Arc::new(Mutex::new(Vec::new()));
    ensure_components_initialized(cx);
    let hook_opened = opened.clone();
    let ddl = b"CREATE TABLE imported_items (id integer primary key);".to_vec();
    let hooks = DiagramIoHooks {
        import_source: Some(Arc::new(move |_format, _| {
            gpui::Task::ready(Ok(Some(sqlly_diagram_ui_gpui::panels::ImportPayload {
                bytes: ddl.clone(),
                suggested_name: "imported.sql".to_owned(),
            })))
        })),
        ..Default::default()
    };
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), move |window, cx| {
            let session = cx.new(|_| open_session());
            let studio =
                cx.new(|cx| DiagramStudioView::new(session, None, test_clock(), hooks, window, cx));
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    let studio = any_view.downcast::<DiagramStudioView>().expect("studio");

    // Subscribe from the studio's own context so the emitted event lands in
    // the test's sink.
    studio.update(cx, |studio, cx| {
        let sink = hook_opened.clone();
        cx.subscribe(
            &cx.entity(),
            move |_this, _studio, event: &StudioEvent, _cx| {
                if let StudioEvent::ImportOpened(boxed) = event {
                    sink.lock().unwrap().push((**boxed).clone());
                }
            },
        )
        .detach();
        studio.request_import(ImportFormat::SqlDdl, cx);
    });
    cx.run_until_parked();
    let opened_list = opened.lock().unwrap();
    assert_eq!(
        opened_list.len(),
        1,
        "the parsed import reached the host event"
    );
    assert_eq!(opened_list[0].entities.len(), 1);
}

#[gpui::test]
fn bound_canvas_mutations_record_in_studio_undo_history_and_wire_events(
    cx: &mut gpui::TestAppContext,
) {
    use sqlly_diagram_geometry::layout::LayoutMode;
    use sqlly_diagram_ui_gpui::canvas::DiagramCanvas;
    use sqlly_diagram_ui_gpui::panels::PanelEvent;

    ensure_components_initialized(cx);
    let mut canvas_holder: Option<gpui::Entity<DiagramCanvas>> = None;
    let window_handle = cx.update(|cx| {
        cx.open_window(gpui::WindowOptions::default(), |window, cx| {
            let session = cx.new(|_| open_session());
            let canvas = cx.new(|cx| DiagramCanvas::new(session.clone(), window, cx));
            canvas_holder = Some(canvas.clone());
            let studio = cx.new(|cx| {
                DiagramStudioView::new(
                    session,
                    Some(canvas.into()),
                    test_clock(),
                    DiagramIoHooks::default(),
                    window,
                    cx,
                )
            });
            cx.new(|cx| Root::new(gpui::AnyView::from(studio), window, cx))
        })
        .expect("opens")
    });
    let root = window_handle.root(cx).expect("root view");
    let any_view = cx.update(|cx| root.read(cx).view().clone());
    let studio = any_view.downcast::<DiagramStudioView>().expect("studio");
    let canvas = canvas_holder.expect("canvas");
    let session = cx.update(|cx| studio.read(cx).session());
    let original_positions = cx.update(|cx| session.read(cx).confirmed().layout.positions.clone());

    // 1. Canvas-initiated auto-layout stages through CanvasEvent::Staged -> UndoHistory.
    let staged = canvas.update(cx, |canvas, cx| {
        canvas.auto_layout(LayoutMode::DependencyLayered, cx)
    });
    assert!(staged);
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 1));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert!(
        cx.update(|cx| studio.read(cx).history().read(cx).can_undo()),
        "canvas mutation landed in studio undo history"
    );

    // Undo restores the original positions.
    studio.update(cx, |studio, cx| studio.undo(cx));
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 2));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().layout.positions.clone()),
        original_positions
    );

    // 2. Toolbar FitRequested and RelationshipModeToggled propagate to the bound canvas.
    let toolbar = cx.update(|cx| studio.read(cx).toolbar());
    toolbar.update(cx, |_tb, cx| {
        cx.emit(PanelEvent::RelationshipModeToggled(true))
    });
    assert!(
        cx.update(|cx| canvas.read(cx).relationship_mode()),
        "relationship mode forwarded to bound canvas"
    );
    canvas.update(cx, |c, cx| c.zoom_step(4.0, cx));
    let zoomed = cx.update(|cx| canvas.read(cx).zoom());
    toolbar.update(cx, |_tb, cx| cx.emit(PanelEvent::FitRequested));
    let after_fit = cx.update(|cx| canvas.read(cx).zoom());
    assert_ne!(
        after_fit, zoomed,
        "fit request updated the bound canvas camera"
    );
}

#[gpui::test]
fn studio_auto_layout_is_undoable(cx: &mut gpui::TestAppContext) {
    use sqlly_diagram_geometry::layout::LayoutMode;

    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());
    let original_positions = cx.update(|cx| session.read(cx).confirmed().layout.positions.clone());

    studio.update(cx, |studio, cx| {
        studio.auto_layout(LayoutMode::CompactGrid, cx)
    });
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 1));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert!(cx.update(|cx| studio.read(cx).history().read(cx).can_undo()));

    studio.update(cx, |studio, cx| studio.undo(cx));
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 2));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().layout.positions.clone()),
        original_positions
    );
}

#[gpui::test]
fn studio_visibility_filtering_is_non_destructive_and_search_matches_columns(
    cx: &mut gpui::TestAppContext,
) {
    use sqlly_diagram_model::{EntityId, SchemaId};

    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());
    let entity_list = cx.update(|cx| studio.read(cx).entity_list());
    let users = EntityId::new(uuid(support::USERS));
    let schema = SchemaId::new(uuid(support::SCHEMA));

    // Toggling visibility mutates only personal view filters, never canonical document.
    entity_list.update(cx, |list, cx| {
        list.toggle_relationships_visibility(cx);
        list.toggle_entity_visibility(users, cx);
        list.toggle_schema_visibility(schema, cx);
    });
    cx.update(|cx| {
        let s = session.read(cx);
        assert!(
            s.pending().is_empty(),
            "visibility filters never stage commands"
        );
        assert_eq!(
            s.optimistic().entities.len(),
            2,
            "canonical entities intact"
        );
        assert!(s.view().filters.hide_relationships);
        assert!(s.view().filters.hidden_entities.contains(&users));
        assert!(s.view().filters.hidden_schemas.contains(&schema));
    });

    // Search matches column name ("email" is a column on `users`).
    let window = cx.windows()[0];
    window
        .update(cx, |_, window, cx| {
            entity_list.update(cx, |list, cx| {
                list.set_query("email".to_owned(), window, cx);
            });
        })
        .expect("window updates");
    let rows = cx.update(|cx| entity_list.read(cx).grouped_rows(cx));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.len(), 1);
    assert_eq!(rows[0].1[0].name, "users");
}

#[gpui::test]
fn studio_dbml_split_sync_and_apply_is_undoable(cx: &mut gpui::TestAppContext) {
    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());
    let dbml_editor = cx.update(|cx| studio.read(cx).dbml_editor());

    assert!(!cx.update(|cx| studio.read(cx).dbml_open()));
    studio.update(cx, |studio, cx| studio.toggle_dbml(cx));
    assert!(cx.update(|cx| studio.read(cx).dbml_open()));

    let next_dbml = r#"
Table public.users {
  id int4 [not null]
  email int4 [not null]
}

Table public.orders {
  id int4 [not null]
  user_id int4 [not null]
}

Table public.audit_log {
  id integer [pk]
}
"#
    .to_owned();
    let window = cx.windows()[0];
    window
        .update(cx, |_, window, cx| {
            dbml_editor.update(cx, |editor, cx| editor.set_text(next_dbml, window, cx));
        })
        .expect("window updates");
    assert!(cx.update(|cx| dbml_editor.read(cx).is_dirty()));

    dbml_editor.update(cx, |editor, cx| editor.apply_to_canvas(cx));
    assert!(!cx.update(|cx| dbml_editor.read(cx).is_dirty()));
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 1));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().entities.len()),
        3
    );
    assert!(cx.update(|cx| studio.read(cx).history().read(cx).can_undo()));

    studio.update(cx, |studio, cx| studio.undo(cx));
    let events = session.update(cx, |session, _| support::deliver_verdicts(session, 2));
    studio.update(cx, |studio, cx| studio.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().entities.len()),
        2
    );
}

#[gpui::test]
fn studio_note_area_duplicate_and_toolbar_events(cx: &mut gpui::TestAppContext) {
    use sqlly_diagram_model::EntityId;
    use sqlly_diagram_ui_gpui::panels::{InspectorTarget, PanelEvent};

    let studio = studio_in_window(cx, open_session(), None);
    let session = cx.update(|cx| studio.read(cx).session());
    let toolbar = cx.update(|cx| studio.read(cx).toolbar());
    let inspector = cx.update(|cx| studio.read(cx).inspector());

    // Capture StudioEvents emitted by toolbar actions.
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    studio.update(cx, |_studio, cx| {
        cx.subscribe(
            &cx.entity(),
            move |_this, _studio, event: &StudioEvent, _cx| {
                let tag = match event {
                    StudioEvent::RefreshRequested => "refresh".to_owned(),
                    StudioEvent::LibraryRequested => "library".to_owned(),
                    StudioEvent::AiConvertRequested => "ai_convert".to_owned(),
                    StudioEvent::CopySmartQuery(sql) => {
                        assert!(sql.contains("information_schema"), "valid smart query SQL");
                        "copy_smart_query".to_owned()
                    }
                    _ => "other".to_owned(),
                };
                sink.lock().unwrap().push(tag);
            },
        )
        .detach();
    });

    toolbar.update(cx, |_tb, cx| {
        cx.emit(PanelEvent::LibraryRequested);
        cx.emit(PanelEvent::RefreshRequested);
        cx.emit(PanelEvent::AiConvertRequested);
        cx.emit(PanelEvent::CopySmartQueryRequested);
    });
    assert_eq!(
        *received.lock().unwrap(),
        vec!["library", "refresh", "ai_convert", "copy_smart_query"]
    );

    // Add note -> automatically inspects Note.
    studio.update(cx, |s, cx| s.add_note(cx));
    let events = session.update(cx, |s, _| support::deliver_verdicts(s, 1));
    studio.update(cx, |s, cx| s.pump(events, cx));
    assert_eq!(cx.update(|cx| session.read(cx).confirmed().notes.len()), 1);
    assert!(matches!(
        cx.update(|cx| inspector.read(cx).target(cx)),
        Some(InspectorTarget::Note(_))
    ));

    // Add area wrapping selected entity -> automatically inspects Area.
    let users = EntityId::new(uuid(support::USERS));
    session.update(cx, |s, _| s.stage_selection(vec![users]));
    studio.update(cx, |s, cx| s.add_area(cx));
    let events = session.update(cx, |s, _| support::deliver_verdicts(s, 2));
    studio.update(cx, |s, cx| s.pump(events, cx));
    assert_eq!(cx.update(|cx| session.read(cx).confirmed().areas.len()), 1);
    assert!(matches!(
        cx.update(|cx| inspector.read(cx).target(cx)),
        Some(InspectorTarget::Area(_))
    ));

    // Duplicate selection via studio.
    studio.update(cx, |s, cx| s.duplicate_selection(cx));
    let events = session.update(cx, |s, _| support::deliver_verdicts(s, 3));
    studio.update(cx, |s, cx| s.pump(events, cx));
    assert_eq!(
        cx.update(|cx| session.read(cx).confirmed().entities.len()),
        3
    );
}

#[gpui::test]
fn register_keybindings_parses_cleanly(cx: &mut gpui::TestAppContext) {
    cx.update(DiagramStudioView::register_keybindings);
}

// -- i18n -------------------------------------------------------------------------

/// Every panel and studio key the views render; the test asserts each
/// resolves in the compiled catalog. The sqlly-i18n build script asserts
/// key- and placeholder-identity across all ten catalogs (en, es, zh-CN, ja,
/// pt-BR, ko, de, ru, fr, zh-TW) at build time, so a pass here plus a
/// compiling build means all ten carry every key.
#[test]
fn i18n_catalogs_carry_every_panel_key() {
    for key in PANEL_KEYS {
        let rendered = sqlly_i18n::text(key);
        assert_ne!(rendered, *key, "the catalog is missing the key {key}");
    }
    // The parameterized messages format.
    let presence = sqlly_i18n::format(
        "diagram_studio.panels.status.presence_count",
        &[("count", "2")],
    )
    .expect("presence_count formats");
    assert!(presence.contains('2'), "{presence}");
    let zoom = sqlly_i18n::format(
        "diagram_studio.panels.toolbar.zoom_percent",
        &[("percent", "150")],
    )
    .expect("zoom_percent formats");
    assert!(zoom.contains("150"), "{zoom}");
    let constraint = sqlly_i18n::format(
        "diagram_studio.panels.inspector.constraint_summary",
        &[("kind", "unique"), ("columns", "2")],
    )
    .expect("constraint_summary formats");
    assert!(constraint.contains('2'), "{constraint}");
}

/// Every panel and studio key the views render.
const PANEL_KEYS: &[&str] = &[
    // toolbar
    "diagram_studio.panels.toolbar.diagram_title",
    "diagram_studio.panels.toolbar.library",
    "diagram_studio.panels.toolbar.undo",
    "diagram_studio.panels.toolbar.redo",
    "diagram_studio.panels.toolbar.new_entity",
    "diagram_studio.panels.toolbar.add_column",
    "diagram_studio.panels.toolbar.add_note",
    "diagram_studio.panels.toolbar.add_area",
    "diagram_studio.panels.toolbar.relationship_mode",
    "diagram_studio.panels.toolbar.auto_layout_menu",
    "diagram_studio.panels.toolbar.layout_layered",
    "diagram_studio.panels.toolbar.layout_grid",
    "diagram_studio.panels.toolbar.fit",
    "diagram_studio.panels.toolbar.dbml",
    "workbench.schema_design.toolbar.compare",
    "workbench.schema_design.toolbar.import_design_file",
    "workbench.schema_design.toolbar.export_design_file",
    "diagram_studio.panels.toolbar.ai_convert",
    "diagram_studio.panels.toolbar.save",
    "diagram_studio.panels.toolbar.import_menu",
    "diagram_studio.panels.toolbar.export_menu",
    "diagram_studio.panels.toolbar.import_native",
    "diagram_studio.panels.toolbar.import_json",
    "diagram_studio.panels.toolbar.import_sql",
    "diagram_studio.panels.toolbar.import_dbml",
    "diagram_studio.panels.toolbar.import_smart_query",
    "diagram_studio.panels.toolbar.copy_smart_query",
    "diagram_studio.panels.toolbar.export_native",
    "diagram_studio.panels.toolbar.export_json",
    "diagram_studio.panels.toolbar.export_svg",
    "diagram_studio.panels.toolbar.export_png",
    "diagram_studio.panels.toolbar.export_sql",
    "diagram_studio.panels.toolbar.export_dbml",
    "diagram_studio.panels.toolbar.zoom_percent",
    // entity list
    "diagram_studio.panels.entity_list.title",
    "diagram_studio.panels.entity_list.search_placeholder",
    "diagram_studio.panels.entity_list.empty",
    "diagram_studio.panels.entity_list.no_matches",
    "diagram_studio.panels.entity_list.delete_tooltip",
    "diagram_studio.panels.entity_list.toggle_relationships_tooltip",
    "diagram_studio.panels.entity_list.toggle_schema_visibility_tooltip",
    "diagram_studio.panels.entity_list.toggle_entity_visibility_tooltip",
    "diagram_studio.panels.entity_list.locate_tooltip",
    "diagram_studio.panels.entity_list.duplicate_tooltip",
    "diagram_studio.panels.entity_list.areas_header",
    "diagram_studio.panels.entity_list.add_area_tooltip",
    "diagram_studio.panels.entity_list.toggle_area_visibility_tooltip",
    "diagram_studio.panels.entity_list.toggle_area_collapse_tooltip",
    "diagram_studio.panels.entity_list.delete_area_tooltip",
    "diagram_studio.panels.entity_list.notes_header",
    "diagram_studio.panels.entity_list.add_note_tooltip",
    "diagram_studio.panels.entity_list.delete_note_tooltip",
    "diagram_studio.panels.entity_list.types_header",
    "diagram_studio.panels.entity_list.add_type_tooltip",
    "diagram_studio.panels.entity_list.delete_type_tooltip",
    // dbml editor
    "diagram_studio.panels.dbml.title",
    "diagram_studio.panels.dbml.dirty_badge",
    "diagram_studio.panels.dbml.sync_from_canvas",
    "diagram_studio.panels.dbml.apply_to_canvas",
    "diagram_studio.panels.dbml.diagnostics_count",
    "diagram_studio.panels.dbml.first_error",
    "diagram_studio.panels.dbml.placeholder",
    // canvas chrome
    "diagram_studio.canvas.toggle_minimap",
    "diagram_studio.canvas.align_left",
    "diagram_studio.canvas.align_center",
    "diagram_studio.canvas.align_top",
    "diagram_studio.canvas.align_middle",
    "diagram_studio.canvas.distribute_h",
    "diagram_studio.canvas.distribute_v",
    "diagram_studio.canvas.group_into_area",
    "diagram_studio.canvas.duplicate",
    "diagram_studio.canvas.delete",
    "diagram_studio.canvas.menu_duplicate",
    "diagram_studio.canvas.menu_toggle_compact",
    "diagram_studio.canvas.menu_add_column",
    "diagram_studio.canvas.menu_delete",
    "diagram_studio.canvas.menu_new_table",
    "diagram_studio.canvas.menu_new_note",
    "diagram_studio.canvas.menu_new_area",
    "diagram_studio.canvas.menu_fit",
    "diagram_studio.canvas.menu_auto_layout",
    // inspector
    "diagram_studio.panels.inspector.no_selection",
    "diagram_studio.panels.inspector.duplicate_entity",
    "diagram_studio.panels.inspector.schema_label",
    "diagram_studio.panels.inspector.display_mode_expanded",
    "diagram_studio.panels.inspector.display_mode_compact",
    "diagram_studio.panels.inspector.color_header",
    "diagram_studio.panels.inspector.clear_color",
    "diagram_studio.panels.inspector.comment_placeholder",
    "diagram_studio.panels.inspector.definition_header",
    "diagram_studio.panels.inspector.definition_placeholder",
    "diagram_studio.panels.inspector.apply_definition",
    "diagram_studio.panels.inspector.columns_header",
    "diagram_studio.panels.inspector.column_move_up",
    "diagram_studio.panels.inspector.column_move_down",
    "diagram_studio.panels.inspector.column_pk",
    "diagram_studio.panels.inspector.column_unique",
    "diagram_studio.panels.inspector.column_identity",
    "diagram_studio.panels.inspector.column_default_placeholder",
    "diagram_studio.panels.inspector.column_comment_placeholder",
    "diagram_studio.panels.inspector.constraints_header",
    "diagram_studio.panels.inspector.check_expression_placeholder",
    "diagram_studio.panels.inspector.add_check_constraint",
    "diagram_studio.panels.inspector.indexes_header",
    "diagram_studio.panels.inspector.add_column",
    "diagram_studio.panels.inspector.add_constraint",
    "diagram_studio.panels.inspector.add_index",
    "diagram_studio.panels.inspector.delete_entity",
    "diagram_studio.panels.inspector.nullable_label",
    "diagram_studio.panels.inspector.unnamed_constraint",
    "diagram_studio.panels.inspector.constraint_summary",
    "diagram_studio.panels.inspector.index_summary",
    "diagram_studio.panels.inspector.constraint_kind_pk",
    "diagram_studio.panels.inspector.constraint_kind_fk",
    "diagram_studio.panels.inspector.constraint_kind_unique",
    "diagram_studio.panels.inspector.constraint_kind_check",
    "diagram_studio.panels.inspector.relationship_header",
    "diagram_studio.panels.inspector.relationship_kind_label",
    "diagram_studio.panels.inspector.rel_kind_fk",
    "diagram_studio.panels.inspector.rel_kind_logical",
    "diagram_studio.panels.inspector.rel_kind_dependency",
    "diagram_studio.panels.inspector.relationship_cardinality_label",
    "diagram_studio.panels.inspector.rel_card_one_to_one",
    "diagram_studio.panels.inspector.rel_card_one_to_many",
    "diagram_studio.panels.inspector.rel_card_many_to_one",
    "diagram_studio.panels.inspector.rel_card_many_to_many",
    "diagram_studio.panels.inspector.on_delete_label",
    "diagram_studio.panels.inspector.on_update_label",
    "diagram_studio.panels.inspector.action_none",
    "diagram_studio.panels.inspector.action_no_action",
    "diagram_studio.panels.inspector.action_cascade",
    "diagram_studio.panels.inspector.action_set_null",
    "diagram_studio.panels.inspector.action_restrict",
    "diagram_studio.panels.inspector.action_set_default",
    "diagram_studio.panels.inspector.relationship_constraint_placeholder",
    "diagram_studio.panels.inspector.delete_relationship",
    "diagram_studio.panels.inspector.area_header",
    "diagram_studio.panels.inspector.area_name_placeholder",
    "diagram_studio.panels.inspector.area_collapsed",
    "diagram_studio.panels.inspector.area_members_count",
    "diagram_studio.panels.inspector.delete_area",
    "diagram_studio.panels.inspector.note_header",
    "diagram_studio.panels.inspector.note_text_placeholder",
    "diagram_studio.panels.inspector.apply_note",
    "diagram_studio.panels.inspector.delete_note",
    "diagram_studio.panels.inspector.type_header",
    "diagram_studio.panels.inspector.type_name_placeholder",
    "diagram_studio.panels.inspector.type_kind_label",
    "diagram_studio.panels.inspector.type_kind_enum",
    "diagram_studio.panels.inspector.type_kind_domain",
    "diagram_studio.panels.inspector.type_kind_composite",
    "diagram_studio.panels.inspector.type_kind_opaque",
    "diagram_studio.panels.inspector.type_definition_placeholder",
    "diagram_studio.panels.inspector.apply_type_definition",
    "diagram_studio.panels.inspector.delete_type",
    // status bar
    "diagram_studio.panels.status.state_open",
    "diagram_studio.panels.status.state_handshaking",
    "diagram_studio.panels.status.state_resyncing",
    "diagram_studio.panels.status.state_disconnected",
    "diagram_studio.panels.status.saved",
    "diagram_studio.panels.status.dirty",
    "diagram_studio.panels.status.syncing",
    "diagram_studio.panels.status.presence_count",
    "diagram_studio.panels.status.entity_count",
    "diagram_studio.panels.status.selection_count",
    // io messages
    "diagram_studio.panels.io.import_failed",
    "diagram_studio.panels.io.export_failed",
    "diagram_studio.panels.io.action_failed",
    "diagram_studio.panels.io.import_diagnostics",
    // studio root
    "diagram_studio.studio.empty_title",
    "diagram_studio.studio.empty_hint",
    "diagram_studio.studio.canvas_placeholder",
];
