use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::lance::backend::fake::{FakeBackend, schema_metadata, search_rows, table_rows};

fn ensure_components_initialized(cx: &mut TestAppContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
    });
}

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "local-lance",
        "/tmp/chunks.lance",
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = sqlly_core::DatabaseType::LanceDb;
    profile
}

fn commit_receipt(new_version: u64) -> CommitReceipt {
    CommitReceipt {
        operation: sqlly_lance::mutation::MutationKind::Update,
        operation_hash: "approved-operation".into(),
        target: sqlly_lance::mutation::MutationTarget {
            backend: sqlly_lance::BackendKind::EmbeddedLanceDb,
            path: std::path::PathBuf::from("/tmp/chunks.lance"),
            table: "chunks".into(),
        },
        old_version: new_version - 1,
        new_version,
        affected_rows: 1,
        outcome: sqlly_lance::mutation::MutationOutcome::Committed,
        restored_version: None,
        committed_at: chrono::Utc::now(),
    }
}

fn open_view(
    cx: &mut TestAppContext,
    backend: Arc<FakeBackend>,
) -> (Entity<LanceTableView>, &mut VisualTestContext) {
    ensure_components_initialized(cx);
    let slot = Rc::new(RefCell::new(None));
    let opened = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let view = cx.new(|cx| {
            LanceTableView::with_backend(backend, profile(), "chunks".into(), None, window, cx)
        });
        *opened.borrow_mut() = Some(view.clone());
        gpui_component::Root::new(view, window, cx)
    });
    let view = slot.borrow().clone().expect("Lance view was opened");
    (view, cx)
}

fn pump(cx: &mut VisualTestContext, count: usize) {
    for _ in 0..count {
        if !cx.executor().tick() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

fn settle(
    view: &Entity<LanceTableView>,
    cx: &mut VisualTestContext,
    predicate: impl Fn(&LanceTableView) -> bool,
) {
    for _ in 0..200 {
        pump(cx, 1);
        if view.read_with(cx, |view, _cx| predicate(view)) {
            return;
        }
    }
    panic!("Lance view did not reach the expected state within the bounded settle");
}

fn set_vector(view: &Entity<LanceTableView>, cx: &mut VisualTestContext, value: &str) {
    view.update_in(cx, |view, window, cx| {
        view.vector_input.update(cx, |input, cx| {
            input.replace_all(value.to_string(), window, cx);
        });
    });
    pump(cx, 5);
}

#[gpui::test]
fn saving_the_connection_read_only_turns_an_open_tab_read_only(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    let mut writable = profile();
    writable.id = view.read_with(cx, |view, _| view.profile().id);
    writable.enforce_read_only = false;
    writable.block_all_but_select = false;
    view.update(cx, |view, cx| view.adopt_saved_profile(&writable, cx));
    view.read_with(cx, |view, _| {
        assert_eq!(view.access_chip(), LanceAccessChip::WritesEnabled);
    });

    let mut read_only = writable.clone();
    read_only.enforce_read_only = true;
    view.update(cx, |view, cx| view.adopt_saved_profile(&read_only, cx));
    view.read_with(cx, |view, _| {
        assert_eq!(view.access_chip(), LanceAccessChip::ReadOnly);
        assert!(view.management_view.is_none());
    });

    // Another connection's save leaves the tab alone.
    let mut other = writable.clone();
    other.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
    view.update(cx, |view, cx| view.adopt_saved_profile(&other, cx));
    view.read_with(cx, |view, _| {
        assert_eq!(view.access_chip(), LanceAccessChip::ReadOnly);
    });
}

#[gpui::test]
fn data_grid_contains_real_rows_types_and_a_read_only_inspector(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });

    view.read_with(cx, |view, cx| {
        let data = view.data.as_ref().unwrap();
        assert_eq!(data.rows.len(), 2);
        assert_eq!(data.resolved_version, 7);
        assert!(data.columns[2].data_type.contains("FixedSizeList"));
        assert_eq!(data.rows[0][1], CellValue::String("first record".into()));
        // The vector column is not read until asked for.
        assert_eq!(
            data.rows[0][2],
            CellValue::String(paging::vector_placeholder(&view.page.lazy[0]))
        );
        let grid = view.data_grid.as_ref().unwrap();
        let request = backend.page_requests.lock().unwrap();
        assert_eq!(request[0].limit, paging::PAGE_SIZES[0] + 1);
        assert_eq!(request[0].offset, 0);
        assert_eq!(request[0].projection, ["id", "text"]);
        assert_eq!(
            request[0]
                .order_by
                .as_ref()
                .map(|order| order.column.as_str()),
            Some("id"),
            "the inferred ID column is the default ordering key"
        );
        assert_eq!(request[0].table, "chunks");
        assert_eq!(request[0].version, None);
        drop(request);
        let grid = grid.read(cx).state.read(cx);
        assert_eq!(grid.data.rows.len(), 2);
    });
    view.read_with(cx, |view, _| {
        assert!(
            !view.inspector_visible,
            "Cell Details stays closed until a cell is selected"
        );
    });
    cx.update(|_, cx| {
        let grid = view.read(cx).data_grid.clone().unwrap();
        crate::tool_dialog::assert_grid_shows_rows(&grid, 1, "Lance data", cx);
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = Selection::Cell(0, 1);
            cx.notify();
        });
    });
    view.update(cx, |view, cx| view.sync_inspector(cx));
    view.read_with(cx, |view, cx| {
        assert_eq!(view.last_focus.map(|focus| focus.source_row), Some(0));
        assert!(view.inspector_visible);
        assert!(matches!(
            view.inspector.read(cx).edit_gate(),
            Some(CellEditGate::ReadOnly(_))
        ));
    });
}

#[gpui::test]
fn metadata_loads_actual_rows_and_distinguishes_empty_from_failures(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.indexes_operation.phase() == OperationPhase::Succeeded
            && view.versions_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.indexes.as_ref().unwrap().indices[0].name,
            "embedding_idx"
        );
        assert_eq!(view.versions.as_ref().unwrap().versions[0].version, 7);
        assert_eq!(
            view.indexes_grid
                .as_ref()
                .unwrap()
                .read(cx)
                .state
                .read(cx)
                .data
                .rows
                .len(),
            1
        );
    });

    backend.empty_indexes();
    backend.empty_versions();
    view.update(cx, |view, cx| {
        view.load_indexes(cx);
        view.load_versions(cx);
    });
    settle(&view, cx, |view| {
        view.indexes_operation.phase() == OperationPhase::Succeeded
            && view.versions_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        assert!(view.indexes.as_ref().unwrap().indices.is_empty());
        assert!(view.versions.as_ref().unwrap().versions.is_empty());
        assert!(view.indexes_error.is_none());
        assert!(view.versions_error.is_none());
    });

    backend.fail_indexes(BackendError::new(
        LanceErrorKind::Unsupported,
        "index metadata is unsupported",
    ));
    backend.fail_versions(BackendError::new(
        LanceErrorKind::Unknown,
        "version metadata is unknown",
    ));
    view.update(cx, |view, cx| {
        view.load_indexes(cx);
        view.load_versions(cx);
    });
    settle(&view, cx, |view| {
        view.indexes_operation.phase() == OperationPhase::Failed
            && view.versions_operation.phase() == OperationPhase::Failed
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(
            view.indexes_error.as_ref().map(|error| error.kind),
            Some(LanceErrorKind::Unsupported)
        );
        assert_eq!(
            view.versions_error.as_ref().map(|error| error.kind),
            Some(LanceErrorKind::Unknown)
        );
    });

    backend.fail_indexes(BackendError::new(
        LanceErrorKind::PermissionDenied,
        "permission denied",
    ));
    backend.fail_versions(BackendError::new(
        LanceErrorKind::Failed,
        "manifest read failed",
    ));
    view.update(cx, |view, cx| {
        view.load_indexes(cx);
        view.load_versions(cx);
    });
    settle(&view, cx, |view| {
        view.indexes_error.as_ref().map(|error| error.kind)
            == Some(LanceErrorKind::PermissionDenied)
            && view.versions_error.as_ref().map(|error| error.kind) == Some(LanceErrorKind::Failed)
    });
}

#[gpui::test]
fn leaving_full_text_mode_brings_the_metrics_back(cx: &mut TestAppContext) {
    use crate::lance::search_playground::PlaygroundMode;
    let (view, cx) = open_view(cx, Arc::new(FakeBackend::default()));
    settle(&view, cx, |view| view.schema.is_some());
    view.update(cx, |view, cx| view.set_section(LanceSection::Search, cx));
    settle(&view, cx, |view| view.search_playground.is_some());
    let panel = view.read_with(cx, |view, _| {
        view.search_playground.as_ref().unwrap().panel.clone()
    });
    pump(cx, 5);
    let metrics = panel.read_with(cx, |panel, _| panel.shown_metrics().to_vec());
    assert!(!metrics.is_empty());

    panel.update(cx, |panel, cx| panel.set_mode(PlaygroundMode::FullText, cx));
    pump(cx, 5);
    assert!(panel.read_with(cx, |panel, _| panel.shown_metrics().is_empty()));
    panel.update(cx, |panel, cx| panel.set_mode(PlaygroundMode::Vector, cx));
    pump(cx, 5);
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.shown_metrics().to_vec()),
        metrics
    );
}

#[gpui::test]
fn search_validates_then_preserves_native_order_distance_and_request_fields(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| view.schema.is_some());
    view.update(cx, |view, cx| view.set_section(LanceSection::Search, cx));
    set_vector(&view, cx, "[1, 2]");
    view.update(cx, |view, cx| view.run_search(cx));
    view.read_with(cx, |view, _cx| {
        assert!(matches!(
            view.search_validation,
            Some(SearchValidationError::Vector(
                VectorInputError::DimensionMismatch {
                    expected: 3,
                    actual: 2
                }
            ))
        ));
        assert_eq!(backend.search_calls.load(Ordering::SeqCst), 0);
    });

    set_vector(&view, cx, "[1, 2, 3]");
    view.update_in(cx, |view, window, cx| {
        view.handle_playground_event(
            &crate::lance::search_playground::PlaygroundEvent::MetricChanged(
                DistanceMetric::Cosine,
            ),
            window,
            cx,
        );
        view.mode_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(1)), window, cx);
            cx.emit(SelectEvent::Confirm(Some(crate::localization::text(
                "lance.search.execution_ann",
            ))));
        });
    });
    pump(cx, 5);
    view.update(cx, |view, cx| view.run_search(cx));
    settle(&view, cx, |view| {
        view.search_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, cx| {
        let requests = backend.search_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].k, 10);
        assert_eq!(requests[0].metric, DistanceMetric::Cosine);
        assert_eq!(requests[0].mode, SearchMode::Approximate);
        assert_eq!(requests[0].vector, vec![1.0, 2.0, 3.0]);
        drop(requests);
        let result = view.search_result.as_ref().unwrap();
        assert_eq!(result.elapsed_ms, 12);
        assert_eq!(result.table.resolved_version, 7);
        assert_eq!(result.provenance.execution, SearchExecution::Exact);
        assert_eq!(result.table.columns[0].name, "_rank");
        assert_eq!(result.table.columns.last().unwrap().name, "_distance");
        assert_eq!(result.table.rows[0][0], CellValue::I64(1));
        assert_eq!(result.table.rows[1][0], CellValue::I64(2));
        assert_eq!(result.table.rows[0].last(), Some(&CellValue::F64(0.125)));
        assert_eq!(
            view.search_grid
                .as_ref()
                .unwrap()
                .read(cx)
                .state
                .read(cx)
                .data
                .rows
                .len(),
            2
        );
    });
}

#[gpui::test]
fn stale_scan_and_search_results_are_discarded(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    let (stale_generation, _) = view.update(cx, |view, _| {
        view.scan_operation.begin().expect("first scan generation")
    });
    let (fresh_generation, _) = view.update(cx, |view, _| {
        view.scan_operation.begin().expect("second scan generation")
    });
    let mut stale = table_rows();
    stale.resolved_version = 99;
    let mut fresh = table_rows();
    fresh.resolved_version = 8;
    view.update(cx, |view, cx| {
        view.apply_page(
            stale_generation,
            Ok(PageRows {
                table: stale,
                elapsed_ms: 1,
            }),
            cx,
        )
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.data.as_ref().unwrap().resolved_version, 7)
    });
    view.update(cx, |view, cx| {
        view.apply_page(
            fresh_generation,
            Ok(PageRows {
                table: fresh,
                elapsed_ms: 1,
            }),
            cx,
        )
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.data.as_ref().unwrap().resolved_version, 8);
        assert_eq!(view.successful_scan_versions, [7, 8]);
    });

    view.update(cx, |view, cx| view.set_section(LanceSection::Search, cx));
    set_vector(&view, cx, "[1, 2, 3]");
    let (stale_generation, _) = view.update(cx, |view, _| {
        view.search_operation
            .begin()
            .expect("first search generation")
    });
    let (fresh_generation, _) = view.update(cx, |view, _| {
        view.search_operation
            .begin()
            .expect("second search generation")
    });
    let mut stale = search_rows();
    stale.elapsed_ms = 999;
    view.update(cx, |view, cx| {
        view.apply_search(stale_generation, Ok(stale), cx)
    });
    view.read_with(cx, |view, _cx| assert!(view.search_result.is_none()));
    view.update(cx, |view, cx| {
        view.apply_search(fresh_generation, Ok(search_rows()), cx)
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.search_result.as_ref().unwrap().elapsed_ms, 12);
        assert_eq!(view.successful_search_elapsed_ms, [12]);
    });
}

#[gpui::test]
fn cancel_is_requested_then_confirmed_and_shutdown_rejects_late_results(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    backend.pend_scan();
    view.update(cx, |view, cx| view.load_data(cx));
    view.update(cx, |view, cx| {
        assert!(view.cancel_active_operation(cx));
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.scan_operation.phase(), OperationPhase::CancelRequested)
    });
    backend.complete_scan(Err(BackendError::cancelled()));
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Cancelled
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.data.as_ref().unwrap().resolved_version, 7)
    });

    view.update(cx, |view, cx| view.load_data(cx));
    backend.cancellation_observed.store(false, Ordering::SeqCst);
    view.update(cx, |view, _| view.shutdown());
    let mut late = table_rows();
    late.resolved_version = 99;
    backend.complete_scan(Ok(late));
    pump(cx, 20);
    view.read_with(cx, |view, _cx| {
        assert!(view.closed);
        assert_eq!(view.data.as_ref().unwrap().resolved_version, 7);
        assert_eq!(view.successful_scan_versions, [7]);
        assert!(backend.cancellation_observed.load(Ordering::SeqCst));
    });
}

#[gpui::test]
fn alt_arrows_switch_sections_in_both_directions(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    settle(&view, cx, |view| view.schema.is_some());
    view.update(cx, |view, cx| view.request_focus(cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-right");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Overview)
    });
    cx.simulate_keystrokes("alt-left");
    view.read_with(cx, |view, _cx| assert_eq!(view.section, LanceSection::Data));
    cx.simulate_keystrokes("alt-left");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, adjacent_section(LanceSection::Data, false))
    });
    cx.simulate_keystrokes("alt-right");
    view.read_with(cx, |view, _cx| assert_eq!(view.section, LanceSection::Data));
}

#[gpui::test]
fn management_events_request_opt_in_and_refresh_after_a_verified_commit(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let recorded = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &LanceTableEvent, _| {
            recorded.borrow_mut().push(event.clone());
        })
        .detach();
    });

    view.update(cx, |view, cx| {
        view.handle_management_event(&LanceManagementEvent::WriteOptInRequested, cx);
        view.handle_management_event(&LanceManagementEvent::Committed(commit_receipt(8)), cx);
    });
    settle(&view, cx, |view| view.successful_scan_versions.len() == 2);

    view.read_with(cx, |view, _cx| {
        assert_eq!(view.successful_scan_versions, [7, 7]);
        assert!(view.management_view.is_none());
    });
    assert_eq!(backend.page_requests.lock().unwrap().len(), 2);
    assert!(matches!(
        events.borrow().as_slice(),
        [
            LanceTableEvent::WriteOptInRequested,
            LanceTableEvent::Committed(receipt)
        ] if receipt.new_version == 8
    ));
}

#[gpui::test]
fn version_selection_emits_the_actual_dataset_version(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    settle(&view, cx, |view| {
        view.versions_operation.phase() == OperationPhase::Succeeded
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let recorded = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &LanceTableEvent, _| {
            if let LanceTableEvent::OpenVersion(version) = event {
                recorded.borrow_mut().push(*version);
            }
        })
        .detach();
    });
    cx.update(|_, cx| {
        let grid = view.read(cx).versions_grid.clone().unwrap();
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = Selection::Cell(0, 0);
            cx.notify();
        });
    });
    view.update(cx, |view, cx| {
        let _ = view.render_versions(cx);
        let version = view.selected_version.expect("selected version");
        cx.emit(LanceTableEvent::OpenVersion(version));
    });
    assert_eq!(events.borrow().as_slice(), &[7]);
}

#[gpui::test]
fn metadata_sections_complete_independently(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    backend.pend_schema();
    view.update(cx, |view, cx| view.load_schema(cx));
    let mut refreshed = schema_metadata();
    refreshed.resolved_version = 8;
    backend.complete_schema(Ok(refreshed));
    settle(&view, cx, |view| {
        view.schema_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.schema.as_ref().unwrap().resolved_version, 8);
        assert_eq!(view.data.as_ref().unwrap().resolved_version, 7);
    });
}

fn select_cell(
    view: &Entity<LanceTableView>,
    cx: &mut VisualTestContext,
    row: usize,
    column: usize,
) {
    cx.update(|_, cx| {
        let grid = view.read(cx).data_grid.clone().unwrap();
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = Selection::Cell(row, column);
            cx.notify();
        });
    });
    view.update(cx, |view, cx| view.sync_inspector(cx));
}

#[gpui::test]
fn vectors_load_only_for_the_selected_row(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    select_cell(&view, cx, 1, 0);
    view.update(cx, |view, cx| view.load_row_vectors(cx));
    settle(&view, cx, |view| {
        view.vector_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        let data = view.data.as_ref().unwrap();
        assert_eq!(data.rows[1][2], CellValue::String("[0.0, 1.0, 0.0]".into()));
        assert_eq!(
            data.rows[0][2],
            CellValue::String(paging::vector_placeholder(&view.page.lazy[0])),
            "other rows keep their placeholder"
        );
        assert_eq!(view.loaded_vector_rows, [1]);
    });
    let requests = backend.full_row_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].key,
        Some(crate::lance::backend::RowKey {
            column: "id".into(),
            value: crate::lance::backend::RowKeyValue::Signed(2),
        }),
        "the row is found again by its ID, not its offset"
    );
    assert_eq!(requests[0].version, Some(7));
    assert_eq!(requests[0].projection, ["embedding"]);
}

#[gpui::test]
fn a_duplicate_id_or_an_unstable_offset_never_loads_another_rows_vector(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    // Both stored rows now carry ID 2.
    backend.full_rows.lock().unwrap().rows[0][0] = CellValue::I64(2);
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    select_cell(&view, cx, 1, 0);
    view.update(cx, |view, cx| view.load_row_vectors(cx));
    settle(&view, cx, |view| {
        view.vector_operation.phase() == OperationPhase::Failed
    });
    view.read_with(cx, |view, _cx| {
        assert!(view.loaded_vector_rows.is_empty());
        let message = view.vector_error.as_ref().unwrap().display_text();
        assert_eq!(
            message,
            crate::localization::format(
                "lance.data.vector_key_not_unique",
                &[("column_name", &"id".to_string())],
            )
        );
        assert_eq!(
            view.data.as_ref().unwrap().rows[1][2],
            CellValue::String(paging::vector_placeholder(&view.page.lazy[0]))
        );
    });

    // No ID column and engine order: refused before any read.
    view.update(cx, |view, cx| {
        view.page.configure(&schema_metadata(), None);
        view.vector_error = None;
        view.load_row_vectors(cx);
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(
            view.vector_error.as_ref().unwrap().display_text(),
            crate::localization::text("lance.data.vector_reread_unstable")
        );
    });
    assert_eq!(backend.full_row_requests.lock().unwrap().len(), 1);
}

#[gpui::test]
fn overview_reports_exact_rows_and_capabilities_and_the_id_role_reorders_pages(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.overview_operation.phase() == OperationPhase::Succeeded
            && view.scan_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        let data = view.overview.as_ref().unwrap();
        let facts = overview::overview_facts(data, &view.overview_date_format);
        assert_eq!(facts[0].value, "2");
        assert!(facts[0].basis.is_some(), "the count says it is exact");
        // Only the refused capability by default; "Show all" lists both.
        let rows = overview::capability_rows(data, view.show_all_capabilities, false);
        assert_eq!(rows.len(), 1);
        assert!(view.page_summary().contains('2'));
        let roles = view.resolved_roles().unwrap();
        assert_eq!(roles.id, roles::RoleSource::Inferred("id".into()));
    });

    view.update(cx, |view, cx| view.toggle_all_capabilities(cx));
    view.read_with(cx, |view, _cx| {
        let data = view.overview.as_ref().unwrap();
        let rows = overview::capability_rows(data, view.show_all_capabilities, false);
        assert_eq!(rows.len(), 2);
        // The supported capability has no reason; the refused one has the
        // catalog's sentence.
        assert!(rows.iter().any(|row| row.cells[2].is_empty()));
        assert!(rows.iter().any(|row| row.cells[2].starts_with("Needs")));
    });

    view.update(cx, |view, cx| {
        view.set_role_override(SemanticRole::Id, Some("text".into()), cx)
    });
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(
            view.resolved_roles().unwrap().id,
            roles::RoleSource::User("text".into())
        );
        assert_eq!(view.retrieval_id_column(), "text");
    });
    let requests = backend.page_requests.lock().unwrap();
    assert_eq!(
        requests
            .last()
            .and_then(|request| request.order_by.as_ref())
            .map(|order| order.column.as_str()),
        Some("text")
    );
    drop(requests);
    view.update(cx, |view, cx| {
        view.set_role_override(SemanticRole::Id, None, cx)
    });
}

#[gpui::test]
fn the_sql_hand_off_carries_the_page_filter_and_order(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    view.update(cx, |view, _cx| {
        view.page.set_filter("id > 1");
    });
    let sql = view.read_with(cx, |view, _cx| view.editor_sql());
    assert!(sql.contains("FROM \"chunks\""), "{sql}");
    assert!(sql.contains("WHERE id > 1"), "{sql}");
    assert!(sql.contains("ORDER BY \"id\" ASC"), "{sql}");
    assert!(sql.contains("LIMIT 100"), "{sql}");
    assert!(sql.starts_with("-- "), "{sql}");
}

/// The Data and Search grids share one inspector: switching to a grid with
/// no selection clears it, and each grid's own selection drives it.
#[gpui::test]
fn inspector_follows_the_active_grid_not_the_other_one(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    select_cell(&view, cx, 1, 1);
    let data_value = view.read_with(cx, |view, cx| {
        let value = view.inspector.read(cx).value_for_open();
        assert_eq!(
            value.as_ref(),
            Some(&view.data.as_ref().unwrap().rows[1][1]),
            "the Data selection is inspected"
        );
        value
    });

    view.update(cx, |view, cx| view.set_section(LanceSection::Search, cx));
    set_vector(&view, cx, "[1, 2, 3]");
    view.update(cx, |view, cx| view.run_search(cx));
    settle(&view, cx, |view| {
        view.search_operation.phase() == OperationPhase::Succeeded
    });
    view.update(cx, |view, cx| view.sync_inspector(cx));
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.inspector.read(cx).value_for_open(),
            None,
            "no Search row is selected, so the Data row must not stay on screen"
        );
    });

    cx.update(|_, cx| {
        let grid = view.read(cx).search_grid.clone().unwrap();
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = Selection::Cell(1, 1);
            cx.notify();
        });
    });
    view.update(cx, |view, cx| view.sync_inspector(cx));
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.inspector.read(cx).value_for_open().as_ref(),
            Some(&view.search_result.as_ref().unwrap().table.rows[1][1]),
            "the same coordinates in the Search grid show the Search row"
        );
    });

    view.update(cx, |view, cx| view.set_section(LanceSection::Data, cx));
    view.update(cx, |view, cx| view.sync_inspector(cx));
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.inspector.read(cx).value_for_open(),
            data_value,
            "back on Data, its own selection is inspected again"
        );
    });
}

/// G4: "Search like this row" reads the row's stored vector by its ID at the
/// page's version, opens Search and runs a vector search with it.
#[gpui::test]
fn search_like_this_row_searches_with_the_rows_stored_vector(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
            && view.schema_operation.phase() == OperationPhase::Succeeded
    });
    view.update(cx, |view, cx| {
        view.handle_grid_action(
            grid_menu::GridAction::SearchLikeRow {
                row: 1,
                column: "embedding".into(),
            },
            cx,
        )
    });
    settle(&view, cx, |view| {
        view.search_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Search);
        assert_eq!(view.form.vector_column.as_deref(), Some("embedding"));
        assert_eq!(view.form.vector_json, "[0.0,1.0,0.0]");
    });
    let reads = backend.full_row_requests.lock().unwrap();
    assert_eq!(
        reads[0].key,
        Some(crate::lance::backend::RowKey {
            column: "id".into(),
            value: crate::lance::backend::RowKeyValue::Signed(2),
        }),
        "the row is found again by its ID, not its offset"
    );
    assert_eq!(reads[0].version, Some(7));
    let searches = backend.search_requests.lock().unwrap();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].vector_column, "embedding");
    assert_eq!(searches[0].vector, [0.0, 1.0, 0.0]);
}

/// With typed questions off, Search leads with "Search like this record":
/// the typed ID's stored vector (read by that ID at the schema's version)
/// becomes the query; a non-number for a numeric ID is refused up front.
#[gpui::test]
fn search_like_this_record_searches_with_the_typed_ids_vector(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
            && view.schema_operation.phase() == OperationPhase::Succeeded
            && view.form.vector_column.is_some()
    });
    view.update_in(cx, |view, window, cx| {
        assert!(matches!(view.question_support(), Some(Err(_))));
        view.question
            .record_input
            .update(cx, |input, cx| input.set_value("two", window, cx));
        view.search_like_record(cx);
        assert!(!view.question.record_operation.is_active());
        assert!(view.question.record_error.is_some());
        view.question
            .record_input
            .update(cx, |input, cx| input.set_value(" 2 ", window, cx));
        view.search_like_record(cx);
        assert!(view.question.record_error.is_none());
    });
    settle(&view, cx, |view| {
        view.search_operation.phase() == OperationPhase::Succeeded
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Search);
        assert_eq!(view.form.vector_json, "[0.0,1.0,0.0]");
    });
    let reads = backend.full_row_requests.lock().unwrap();
    assert_eq!(
        reads[0].key,
        Some(crate::lance::backend::RowKey {
            column: "id".into(),
            value: crate::lance::backend::RowKeyValue::Signed(2),
        })
    );
    assert_eq!(reads[0].projection, ["embedding"]);
    let searches = backend.search_requests.lock().unwrap();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].vector, [0.0, 1.0, 0.0]);
}

/// G4: a typed question is embedded with the model the vector column
/// records; without a recorded model the box says why and stays off.
#[gpui::test]
fn typed_questions_use_the_columns_recorded_model(cx: &mut TestAppContext) {
    use crate::lance::query_input_model::QuestionBlocker;

    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend.clone());
    settle(&view, cx, |view| {
        view.schema_operation.phase() == OperationPhase::Succeeded
            && view.form.vector_column.is_some()
    });
    view.update_in(cx, |view, window, cx| {
        assert_eq!(
            view.question_support(),
            Some(Err(QuestionBlocker::NoRecordedModel))
        );
        view.question.input.update(cx, |input, cx| {
            input.set_value("how long do refunds take", window, cx)
        });
        // Refused before any embedding call.
        view.search_question(cx);
        assert!(!view.question.operation.is_active());

        let schema = view.schema_metadata.as_mut().unwrap();
        schema.vector_candidates[0].metadata = [
            ("embedding.provider", "ollama:nomic-embed-text"),
            ("embedding.model", "nomic-embed-text"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        assert!(matches!(view.question_support(), Some(Ok(_))));
        view.search_question(cx);
    });
    settle(&view, cx, |view| {
        view.search_operation.phase() == OperationPhase::Succeeded
    });
    assert!(backend.question_requests.lock().unwrap().len() == 1);
    assert_eq!(
        backend.question_requests.lock().unwrap()[0],
        (
            "how long do refunds take".to_string(),
            "ollama:nomic-embed-text".to_string()
        )
    );
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.form.vector_json, "[0.0,0.0,1.0]");
        assert!(view.question.error.is_none());
    });
    let searches = backend.search_requests.lock().unwrap();
    assert_eq!(searches.last().unwrap().vector, [0.0, 0.0, 1.0]);
}

#[gpui::test]
fn data_grid_row_numbers_follow_the_page_caption(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    settle(&view, cx, |view| {
        view.scan_operation.phase() == OperationPhase::Succeeded
    });
    view.update(cx, |view, cx| {
        let grid = view.data_grid.clone().unwrap();
        assert_eq!(grid.read(cx).state.read(cx).row_number_offset(), 0);

        // On the third page the gutter starts where "Rows X–Y" does.
        view.page.page_index = 2;
        let data = view.data.clone().unwrap();
        let grid = view.build_data_grid(&data, cx).unwrap();
        let offset = grid.read(cx).state.read(cx).row_number_offset();
        assert_eq!(offset, 2 * view.page.page_size);
        assert_eq!(
            view.page.row_range(data.rows.len()).map(|(first, _)| first),
            Some(offset + 1)
        );
    });
}

#[test]
fn compare_button_pairs_a_selected_older_version_with_the_current_one() {
    let list = VersionList {
        table: "chunks".into(),
        resolved_version: 3,
        versions: (1..=3)
            .map(|version| sqlly_lance::VersionMetadata {
                version,
                timestamp: chrono::Utc::now(),
                metadata: Default::default(),
                manifest_size: None,
            })
            .collect(),
    };
    assert_eq!(compare_target_for(Some(1), Some(&list)), Some(1));
    // The newest row, no selection or no list keep Time Machine's default.
    assert_eq!(compare_target_for(Some(3), Some(&list)), None);
    assert_eq!(compare_target_for(None, Some(&list)), None);
    assert_eq!(compare_target_for(Some(1), None), None);
}

#[gpui::test]
fn stale_versions_response_does_not_overwrite_version_tags(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeBackend::default());
    let (view, cx) = open_view(cx, backend);
    view.update(cx, |view, cx| {
        let (stale_gen, _) = view.versions_operation.begin().expect("first generation");
        let (fresh_gen, _) = view.versions_operation.begin().expect("second generation");

        let fresh_versions = VersionList {
            table: "chunks".into(),
            resolved_version: 2,
            versions: vec![],
        };
        let mut fresh_tags = std::collections::BTreeMap::new();
        fresh_tags.insert(2, vec!["fresh-tag".into()]);
        view.apply_versions(fresh_gen, Ok((fresh_versions, fresh_tags.clone())), cx);
        assert_eq!(view.version_tags, fresh_tags);

        let stale_versions = VersionList {
            table: "chunks".into(),
            resolved_version: 1,
            versions: vec![],
        };
        let mut stale_tags = std::collections::BTreeMap::new();
        stale_tags.insert(1, vec!["stale-tag".into()]);
        view.apply_versions(stale_gen, Ok((stale_versions, stale_tags)), cx);
        assert_eq!(
            view.version_tags, fresh_tags,
            "stale response must not overwrite version_tags"
        );
    });
}
