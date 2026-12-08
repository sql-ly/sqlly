//! The results toolbar's Graph control opens the graph beside the grid from
//! inside the results view's own update. The graph view must not read the
//! results view back during that update (it subscribes to the grid later).

use super::*;

fn edge_list_result() -> QueryEvent {
    let col = |name: &str| ResultColumn {
        name: name.into(),
        data_type: "text".into(),
        nullable: false,
    };
    QueryEvent::ResultSet {
        index: 0,
        columns: vec![col("src"), col("dst")],
    }
}

fn edge_rows() -> QueryEvent {
    QueryEvent::Rows {
        index: 0,
        rows: [("Ann", "Bob"), ("Ann", "Cy"), ("Bob", "Cy")]
            .into_iter()
            .map(|(a, b)| vec![CellValue::String(a.into()), CellValue::String(b.into())])
            .collect(),
    }
}

#[gpui::test]
fn graph_toggle_opens_the_panel_without_reentering_the_results_view(cx: &mut gpui::TestAppContext) {
    ensure_components_initialized(cx);
    let (view, cx) = cx.add_window_view(|_window, cx| {
        let mut v = ResultsView::new(cx);
        v.handle_event(edge_list_result(), cx);
        v.handle_event(edge_rows(), cx);
        v.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
        v
    });
    cx.run_until_parked();
    // The toolbar's mouse-down handler runs inside `ResultsView`'s update.
    view.update(cx, |v, cx| v.toggle_graph_panel(cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.graph_panel.is_some()));
    // A second click closes it again.
    view.update(cx, |v, cx| v.toggle_graph_panel(cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.graph_panel.is_none()));
}
