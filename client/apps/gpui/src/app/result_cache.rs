use super::*;

impl AppView {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn cache_run_results_snapshot(
        &mut self,
        tab_idx: usize,
        run: &crate::results::CompletedRun,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        if tab.snapshot_only || tab.is_tool_tab() {
            return;
        }
        let sets = std::sync::Arc::clone(&run.sets);
        let engine = run.source.only_engine();
        let engine = engine.map_or("", |db| db.display_name()).to_string();
        let engines = run.source.engines().into_iter();
        let engines = engines.map(|db| db.display_name().to_string()).collect();
        let query = run.source.sql().unwrap_or_default().to_string();
        let completed_unix_ms = chrono::Utc::now().timestamp_millis();
        let existing_key = tab.result_cache_key.clone();
        if sets.is_empty() {
            if let Some(key) = existing_key {
                let store = crate::result_cache::ResultCache::default_store();
                let async_cx = cx.to_async();
                cx.spawn(async move |_this, _cx| {
                    if let Err(error) = async_cx
                        .background_executor()
                        .spawn(async move { store.remove(&key) })
                        .await
                    {
                        tracing::warn!(%error, "failed to remove empty result cache");
                    }
                })
                .detach();
            }
            return;
        }

        let mint_key = existing_key.is_none();
        let key = existing_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if mint_key {
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.result_cache_key = Some(key.clone());
            }
            self.schedule_session_autosave(cx);
        }

        let prefs = self.result_cache_prefs;
        let max_rows = prefs.max_rows();
        let max_bytes = prefs.max_bytes();
        let store = crate::result_cache::ResultCache::default_store();
        let input = crate::result_cache::CacheInput {
            engine,
            engines,
            query,
            completed_unix_ms,
            connections: run.source.connections(),
        };
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let result = async_cx
                .background_executor()
                .spawn(async move { store.store(&key, input, &sets, max_rows, max_bytes) })
                .await;
            if let Err(error) = result {
                tracing::warn!(%error, "failed to cache tab results");
            }
        })
        .detach();
    }

    /// List the columns masked in the results shown with the tab's saved copy,
    /// so they are masked when the tab is restored.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn keep_masks_in_result_cache(
        &self,
        results: &Entity<ResultsView>,
        cx: &mut Context<Self>,
    ) {
        let mut tabs = self.tabs.iter();
        let Some(key) = tabs
            .find(|tab| tab.results == *results)
            .and_then(|tab| tab.result_cache_key.clone())
        else {
            return;
        };
        let masks = results.read(cx).masks_of_shown_results();
        let store = crate::result_cache::ResultCache::default_store();
        cx.background_spawn(async move {
            if let Err(error) = store.add_masks(&key, &masks) {
                tracing::warn!(%error, "failed to keep the masks of cached tab results");
            }
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn remove_cached_results_for_tab(&mut self, tab_idx: usize) {
        let Some(key) = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.result_cache_key.clone())
        else {
            return;
        };
        let store = crate::result_cache::ResultCache::default_store();
        if let Err(error) = store.remove(&key) {
            tracing::warn!(%error, "failed to remove cached results for tab");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn restore_cached_result_sets(&mut self, cx: &mut Context<Self>) {
        if !self.result_cache_prefs.enabled {
            return;
        }
        let loads: Vec<(String, String)> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                tab.result_cache_key
                    .clone()
                    .map(|key| (tab.id.clone(), key))
            })
            .collect();
        for (tab_id, key) in loads {
            let store = crate::result_cache::ResultCache::default_store();
            let weak_self = cx.weak_entity();
            let mut async_cx = cx.to_async();
            cx.spawn(async move |_this, _cx| {
                let loaded = async_cx
                    .background_executor()
                    .spawn(async move { store.load(&key) })
                    .await;
                let Ok(Some((meta, sets))) = loaded else {
                    if let Err(error) = loaded {
                        tracing::warn!(%error, "failed to load cached tab results");
                    }
                    return;
                };
                weak_self
                    .update(&mut async_cx, |this, cx| {
                        let Some(tab_idx) = this.tab_index_by_id(&tab_id) else {
                            return;
                        };
                        let banner = crate::localization::format(
                            "shell.results.cached_banner",
                            &[(
                                "timestamp",
                                &crate::history_panel::HistoryPanelView::format_time(
                                    meta.completed_unix_ms,
                                ),
                            )],
                        );
                        if let Some(tab) = this.tabs.get(tab_idx) {
                            // The engines the cached results ran on, as the
                            // cache recorded them (the tab may be connected
                            // elsewhere now); unknown when unrecorded.
                            let engines = meta.ran_on();
                            let origin = crate::results::ResultOrigin {
                                sql: meta.statement(),
                                connections: meta.connections,
                            };
                            tab.results.update(cx, |r, cx| {
                                r.set_results_engines(engines);
                                r.set_historical_results(banner, sets, origin, cx);
                            });
                        }
                    })
                    .ok();
            })
            .detach();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn purge_orphaned_result_caches(&self) {
        let mut keys = std::collections::HashSet::new();
        for tab in &self.tabs {
            if let Some(key) = &tab.result_cache_key {
                keys.insert(key.clone());
            }
        }
        let session =
            crate::workspace_session::load_session(&crate::workspace_session::session_file());
        for tab in session.tabs {
            if let Some(key) = tab.result_cache_key {
                keys.insert(key);
            }
        }
        let workspace_store = crate::workspace_session::NamedWorkspaceStore::at_default();
        let store_index = workspace_store.load_index();
        for workspace in store_index.workspaces {
            if let Some(session) = workspace_store.load(&workspace.id) {
                for tab in session.tabs {
                    if let Some(key) = tab.result_cache_key {
                        keys.insert(key);
                    }
                }
            }
        }
        let live: Vec<String> = keys.into_iter().collect();
        let cache = crate::result_cache::ResultCache::default_store();
        if let Err(error) = cache.retain_keys(&live) {
            tracing::warn!(%error, "failed to purge orphaned result caches");
        }
    }
}
