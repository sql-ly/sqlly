//! The connection's property graphs for the editor (graph IntelliSense,
//! lint, the Cypher/CTE converters and the SQL Server graph checks).
//!
//! Loaded once per (connection, database) when IntelliSense for it is
//! applied, cached for the session, and pushed to every editor tab like the
//! completion catalog. A schema change on the server (a DDL run, including
//! `CREATE / ALTER / DROP PROPERTY GRAPH`, or the explorer's Refresh) marks
//! that server's entries stale: the old graphs stay in the editors until the
//! reload lands, so completion never blanks in between.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::Context;

use super::AppView;
use crate::graph::editor_intel::GraphEditorContext;

type Key = (uuid::Uuid, String);

#[derive(Default)]
pub(crate) struct GraphContextState {
    loaded: HashMap<Key, Arc<GraphEditorContext>>,
    in_flight: HashSet<Key>,
    /// Entries (loaded or in flight) a schema change has outdated; reloaded
    /// the next time they are needed.
    stale: HashSet<Key>,
}

impl GraphContextState {
    /// Whether `key` needs a load now, marking it in flight when it does.
    /// A stale entry reloads; a load already running is not doubled (if it
    /// was outdated while running, [`Self::finish`] asks for another).
    fn begin(&mut self, key: &Key) -> bool {
        if self.in_flight.contains(key)
            || (self.loaded.contains_key(key) && !self.stale.contains(key))
        {
            return false;
        }
        self.stale.remove(key);
        self.in_flight.insert(key.clone());
        true
    }

    /// Store a finished load. Returns true when the entry was outdated
    /// while it loaded, so the caller should load it again.
    fn finish(&mut self, key: Key, context: GraphEditorContext) -> bool {
        self.in_flight.remove(&key);
        let again = self.stale.contains(&key);
        self.loaded.insert(key, Arc::new(context));
        again
    }

    /// A schema change on `server_id`: every database of it is stale.
    fn invalidate_server(&mut self, server_id: uuid::Uuid) {
        let keys = self.loaded.keys().chain(self.in_flight.iter());
        let stale: Vec<Key> = keys.filter(|(id, _)| *id == server_id).cloned().collect();
        self.stale.extend(stale);
    }
}

impl AppView {
    /// The graph context of the active connection (empty when none is
    /// loaded yet or the server has no graphs).
    pub(crate) fn active_graph_context(&self) -> Arc<GraphEditorContext> {
        self.active_profile
            .as_ref()
            .map(Self::datamodel_key)
            .and_then(|key| self.graph_contexts.loaded.get(&key).cloned())
            .unwrap_or_default()
    }

    /// Push the active connection's graph context to every editor tab, and
    /// start loading it when it is not cached yet.
    pub(super) fn sync_graph_context(&mut self, cx: &mut Context<Self>) {
        let context = self.active_graph_context();
        for tab in &self.tabs {
            let context = context.clone();
            tab.editor
                .update(cx, |e, cx| e.set_graph_context(context, cx));
        }
        self.load_graph_context(cx);
    }

    /// A DDL run or explorer refresh changed `server_id`'s schema (property
    /// graphs included): reload the active connection's graphs so every tab
    /// sees a graph another tab just created, altered or dropped.
    pub(super) fn invalidate_graph_contexts(
        &mut self,
        server_id: uuid::Uuid,
        cx: &mut Context<Self>,
    ) {
        self.graph_contexts.invalidate_server(server_id);
        self.load_graph_context(cx);
    }

    fn load_graph_context(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        // A command engine skips the SQL probe path (FalkorDB graphs are
        // keys), but its editors still need the sampled graphs — completion
        // and the label lint read them from this context.
        if !profile.database_type.is_command_engine()
            && !crate::graph::schema_tree::shows_graph_folder(profile.database_type)
        {
            return;
        }
        let key = Self::datamodel_key(&profile);
        if !self.graph_contexts.begin(&key) {
            return;
        }
        let services = self.services_for_profile(&profile);
        let database = profile.database.clone().unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let context = if profile.database_type.is_command_engine() {
                // FalkorDB: sample the profile's graphs exactly like the
                // explorer's Graphs folder does. FalkorDB Cypher runs path
                // quantifiers natively, so the lint may suggest them.
                let graphs = crate::graph::falkordb::load_graphs(&services, &profile).await;
                crate::graph::editor_intel::GraphEditorContext {
                    graphs,
                    lint: sqlly_intel::graph::lint::LintOptions {
                        quantifiers_supported: Some(true),
                    },
                }
            } else {
                crate::graph::schema_tree::load_editor_graph_context(&services, &profile, &database)
                    .await
            };
            this.update(cx, |this, cx| {
                let again = this.graph_contexts.finish(key.clone(), context);
                if this.active_profile.as_ref().map(Self::datamodel_key) == Some(key) {
                    let context = this.active_graph_context();
                    for tab in &this.tabs {
                        let context = context.clone();
                        tab.editor
                            .update(cx, |e, cx| e.set_graph_context(context, cx));
                    }
                    if again {
                        this.load_graph_context(cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(server: u128, db: &str) -> Key {
        (uuid::Uuid::from_u128(server), db.to_string())
    }

    fn with_graph(name: &str) -> GraphEditorContext {
        let mut g = sqlly_lang::graph::model::sample_social_graph();
        g.name = name.to_string();
        GraphEditorContext {
            graphs: vec![g],
            ..Default::default()
        }
    }

    #[test]
    fn loads_once_until_a_schema_change() {
        let mut s = GraphContextState::default();
        let k = key(1, "chinook");
        assert!(s.begin(&k));
        assert!(!s.begin(&k), "already in flight");
        assert!(!s.finish(k.clone(), GraphEditorContext::default()));
        assert!(!s.begin(&k), "cached");
        // CREATE PROPERTY GRAPH ran on that server: reload, but keep the old
        // entry for the editors until the new one lands.
        s.invalidate_server(uuid::Uuid::from_u128(1));
        assert!(s.loaded.contains_key(&k));
        assert!(s.begin(&k));
        assert!(!s.finish(k.clone(), with_graph("chinook_graph")));
        assert_eq!(s.loaded[&k].graphs[0].name, "chinook_graph");
        assert!(!s.begin(&k));
    }

    #[test]
    fn a_change_during_a_load_loads_again() {
        let mut s = GraphContextState::default();
        let k = key(1, "chinook");
        assert!(s.begin(&k));
        // The DDL finished while the (pre-DDL) catalog read was running.
        s.invalidate_server(uuid::Uuid::from_u128(1));
        assert!(!s.begin(&k), "one load at a time");
        assert!(s.finish(k.clone(), GraphEditorContext::default()));
        assert!(s.begin(&k));
        assert!(!s.finish(k.clone(), with_graph("g")));
    }

    #[test]
    fn other_servers_stay_cached() {
        let mut s = GraphContextState::default();
        let (a, b, other) = (key(1, "a"), key(1, "b"), key(2, "a"));
        for k in [&a, &b, &other] {
            assert!(s.begin(k));
            s.finish(k.clone(), GraphEditorContext::default());
        }
        s.invalidate_server(uuid::Uuid::from_u128(1));
        assert!(s.begin(&a));
        assert!(s.begin(&b));
        assert!(!s.begin(&other));
    }
}
