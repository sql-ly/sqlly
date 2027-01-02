//! A page on a server that takes every statement and never answers.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::prelude::*;
use gpui::{Context, Entity, Render, TestAppContext, Window, WindowHandle};
use gpui_component::Root;
use sqlly_core::{
    ConnectionProfile, DatabaseType, MaskRule, RuleScope, SecretProvider, SecretRef, StudioResult,
};
use sqlly_services::pg_cockpit::vectors::{
    IndexMethod, Metric, RowKey, TableSize, VectorColumn, VectorIndex, VectorKind, VectorTarget,
};
use sqlly_services::pg_cockpit::{ExtVersion, ServerEnv};
use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};
use tokio::sync::mpsc;

use super::super::WorkbenchContext;
use super::Target;
use crate::service_router::ServiceRouter;

/// Keeps every run open.
#[derive(Default)]
struct Silent(Mutex<Vec<mpsc::Sender<QueryEvent>>>);

#[async_trait::async_trait]
impl QueryExecutor for Silent {
    async fn execute(&self, _: &ConnectionProfile, _: &str, _: usize) -> StudioResult<QueryHandle> {
        let (answers, events) = mpsc::channel(1);
        self.0.lock().unwrap().push(answers);
        Ok(QueryHandle {
            task_id: "silent".to_string(),
            events,
        })
    }

    async fn cancel(&self, _: &str) -> StudioResult<()> {
        Ok(())
    }
}

pub(super) fn postgres() -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".into(),
    };
    let mut profile = ConnectionProfile::sql_login("cockpit", "localhost", "u", secret);
    profile.database_type = DatabaseType::Postgres;
    profile
}

pub(super) fn mask(column: &str) -> MaskRule {
    MaskRule {
        pattern: column.into(),
        scope: RuleScope::ColumnName,
    }
}

pub(super) fn silent_target() -> Target {
    let mut services = sqlly_services::remote::unavailable_services("test");
    services.queries = Arc::new(Silent::default());
    let profile = postgres();
    Target {
        ctx: WorkbenchContext {
            profile: Some(profile.clone()),
            router: ServiceRouter::new(services),
            emit: Rc::new(|_, _| {}),
        },
        profile,
        env: ServerEnv {
            version: 160_000,
            database: "app".into(),
            role: "app".into(),
            ..ServerEnv::default()
        },
        extensions: Arc::default(),
    }
}

/// `app.docs.embedding`, with the primary key `shelf`.
pub(super) fn column() -> VectorColumn {
    VectorColumn {
        target: VectorTarget {
            schema: "app".into(),
            table: "docs".into(),
            expr: "\"embedding\"".into(),
            sql_type: "vector(3)".into(),
            kind: VectorKind::Vector,
            ext_schema: "public".into(),
            key: RowKey::Primary(vec!["shelf".into()]),
            predicate: None,
        },
        column: "embedding".into(),
        dimensions: Some(3),
        size: TableSize {
            rows: Some(1_000),
            bytes: Some(1 << 20),
        },
        partitioned: false,
        version: ExtVersion(0, 8),
        others: vec![("shelf".into(), "text".into())],
    }
}

pub(super) fn index() -> VectorIndex {
    let column = column();
    VectorIndex {
        target: column.target,
        schema: "app".into(),
        name: "docs_idx".into(),
        method: IndexMethod::Hnsw,
        metric: Metric::Cosine,
        options: Vec::new(),
        valid: true,
        bytes: None,
        size: column.size,
        partitioned: false,
        scans: None,
        current: None,
    }
}

pub(super) fn mount<V: Render>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> (WindowHandle<Root>, Entity<V>) {
    // A cancelled run ends on a tokio worker, maybe after the test.
    cx.dispatcher.allow_parking();
    let window = cx.add_window(|window, cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
        let pane = cx.new(|cx| build(window, cx));
        Root::new(pane, window, cx)
    });
    let pane = window
        .update(cx, |root, _, _| root.view().clone().downcast::<V>())
        .unwrap()
        .expect("the pane inside Root");
    (window, pane)
}
