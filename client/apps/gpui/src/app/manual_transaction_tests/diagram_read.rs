//! What a diagram reads from its database: closing the diagram ends it, and
//! so does asking for something else.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

use sqlly_core::DatabaseType;
use sqlly_services::intellisense::procedures::ProcedureParameter;
use sqlly_services::metadata::{BulkColumnRow, MetadataNode, MetadataService};

use super::late_sign_in::{end_sign_in, waiting};
use super::notebook::settle;
use super::page_sign_in::signs_in_with_entra;
use super::*;
use crate::app::diagram_host::{LiveSourceBinding, build_blank_diagram, dialect_for_database_type};
use crate::localization::text;

/// A database without tables that takes its time.
#[derive(Default)]
struct Slow {
    holds: AtomicBool,
    asked: AtomicUsize,
    /// Reads somebody stopped waiting for.
    dropped: AtomicUsize,
    /// Reads that went on to the columns.
    went_on: AtomicUsize,
}

impl Slow {
    fn counts(&self) -> [usize; 3] {
        [&self.asked, &self.dropped, &self.went_on].map(|count| count.load(SeqCst))
    }
}

struct Reading<'a> {
    of: &'a Slow,
    done: bool,
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.of.dropped.fetch_add(1, SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl MetadataService for Slow {
    async fn list_schemas(&self, _: &ConnectionProfile, _: &str) -> StudioResult<Vec<String>> {
        Ok(Vec::new())
    }

    async fn list_tables(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.asked.fetch_add(1, SeqCst);
        let mut reading = Reading {
            of: self,
            done: false,
        };
        while self.holds.load(SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        reading.done = true;
        Ok(Vec::new())
    }

    async fn list_views(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_programmable_objects(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_columns(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_procedure_parameters(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<ProcedureParameter>> {
        Ok(Vec::new())
    }

    async fn list_indexes(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_triggers(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_constraints(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_statistics(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_all_columns(
        &self,
        _: &ConnectionProfile,
        _: &str,
    ) -> StudioResult<Vec<BulkColumnRow>> {
        self.went_on.fetch_add(1, SeqCst);
        Ok(Vec::new())
    }
}

/// A diagram in a tab of its own, on a database that holds its answers back.
fn diagram(cx: &mut TestAppContext) -> (Tab<'_>, Arc<Slow>, usize) {
    let mut tab = Tab::open(cx);
    let slow = Arc::new(Slow::default());
    slow.holds.store(true, SeqCst);
    let metadata = slow.clone();
    let app = tab.app.clone();
    let index = tab.cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let mut services = sqlly_services::remote::unavailable_services("test");
            services.metadata = metadata;
            app.service_router = crate::service_router::ServiceRouter::new(services);
            // For the engine of the connection.
            app.new_diagram_tab(None, window, cx)
        })
    });
    settle(&mut tab);
    (tab, slow, index)
}

fn compare(tab: &mut Tab<'_>, index: usize) {
    tab.with(|app, cx| {
        let host = app.tabs[index].diagram.clone().expect("a diagram");
        let binding = LiveSourceBinding {
            connection_ref: None,
            database: "sales".into(),
            dialect: dialect_for_database_type(DatabaseType::SqlServer),
            schema_filter: None,
            table_filter: None,
        };
        app.compare_diagram_with_database(host, binding, cx);
    });
    settle(tab);
}

fn files() -> SessionFileGuard {
    SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new())
}

#[gpui::test]
fn closing_a_diagram_stops_its_comparison(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, slow, index) = diagram(cx);
    compare(&mut tab, index);
    assert_eq!(slow.counts(), [1, 0, 0]);
    assert_eq!(tab.status(), text("shell.diagram.refreshing"));

    tab.with(|app, cx| app.close_tab(index, cx));
    settle(&mut tab);
    assert_eq!(slow.counts(), [1, 1, 0], "stopped while the server is busy");
    assert_eq!(tab.status(), text("shell.status.ready"));

    slow.holds.store(false, SeqCst);
    settle(&mut tab);
    assert_eq!(slow.counts(), [1, 1, 0]);
}

#[gpui::test]
fn another_diagram_in_the_tab_stops_the_comparison(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, slow, index) = diagram(cx);
    compare(&mut tab, index);
    let host = tab.with(|app, _| app.tabs[index].diagram.clone().expect("a diagram"));
    let replace = |tab: &mut Tab<'_>, diagram| {
        tab.cx.update(|window, cx| {
            host.update(cx, |host, cx| host.replace_diagram(diagram, window, cx));
        });
        settle(tab);
    };
    let mut other =
        build_blank_diagram("other", dialect_for_database_type(DatabaseType::SqlServer));
    replace(&mut tab, other.clone());
    assert_eq!(slow.counts(), [1, 1, 0]);
    assert_eq!(tab.status(), text("shell.status.ready"));

    // An update of the diagram itself does not.
    compare(&mut tab, index);
    other.name = "renamed".into();
    replace(&mut tab, other);
    assert_eq!(slow.counts(), [2, 1, 0]);
}

#[gpui::test]
fn a_new_comparison_replaces_the_one_before(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, slow, index) = diagram(cx);
    compare(&mut tab, index);
    compare(&mut tab, index);
    assert_eq!(slow.counts(), [2, 1, 0]);
    assert_eq!(
        tab.status(),
        text("shell.diagram.refreshing"),
        "the second one is still on its way"
    );
    slow.holds.store(false, SeqCst);
    settle(&mut tab);
    assert_eq!(slow.counts(), [2, 1, 1]);
    assert_eq!(
        tab.status(),
        text("workbench.schema_design.status.compared")
    );
}

#[gpui::test]
fn a_diagram_closed_during_its_sign_in_reads_nothing(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, slow, index) = diagram(cx);
    slow.holds.store(false, SeqCst);
    tab.with(|app, _| {
        app.late_sign_ins = Some(Vec::new());
        signs_in_with_entra(app.active_profile.as_mut().expect("connected"));
    });
    for closes in [false, true] {
        compare(&mut tab, index);
        assert_eq!(waiting(&mut tab), 1, "closes: {closes}");
        if closes {
            tab.with(|app, cx| app.close_tab(index, cx));
            settle(&mut tab);
        }
        end_sign_in(&mut tab, None);
        assert_eq!(slow.counts(), [1, 0, 1], "only the first, closes: {closes}");
    }
}
