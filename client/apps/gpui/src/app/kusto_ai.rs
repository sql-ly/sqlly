//! AI commands for KQL tabs: explain the query under the cursor, or make it
//! cheaper using SQLLY's own checks and what the cluster reported about it.

use super::*;
use crate::ai_history_prompt::AiPrompt;
use sqlly_core::ServerStatistics;
use sqlly_kusto::assistant::{CostFacts, cheaper_prompt, explain_prompt};

/// The figures worth showing a model; one the cluster left out is absent.
fn reported(stats: &ServerStatistics) -> Vec<(String, String)> {
    let of = |part: Option<u64>, whole: Option<u64>| match (part, whole) {
        (Some(part), Some(whole)) => Some(format!("{part} of {whole}")),
        (Some(part), None) => Some(part.to_string()),
        _ => None,
    };
    let ms = |value: Option<f64>| value.map(|value| format!("{value:.0} ms"));
    let bytes = |value: Option<u64>| value.map(|value| format!("{value} bytes"));
    [
        ("Server time", ms(stats.server_duration_ms)),
        ("CPU time", ms(stats.total_cpu_ms)),
        ("Peak memory per node", bytes(stats.peak_memory_bytes)),
        (
            "Extents scanned",
            of(stats.extents_scanned, stats.extents_total),
        ),
        ("Rows scanned", of(stats.rows_scanned, stats.rows_total)),
        ("Hot cache misses", bytes(stats.shards_hot_miss_bytes)),
        ("Cold storage misses", bytes(stats.shards_cold_miss_bytes)),
        (
            "Result rows",
            stats.result_rows.map(|rows| rows.to_string()),
        ),
        ("Result size", bytes(stats.result_bytes)),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_string(), value?)))
    .collect()
}

/// The selection, or the query around the cursor.
fn query_in_scope(selection: Option<String>, text: &str, cursor: usize) -> Option<String> {
    selection
        .or_else(|| {
            sqlly_intel::kql::query_ranges(text)
                .into_iter()
                .find(|(start, end)| *start <= cursor && cursor <= *end)
                .and_then(|(start, end)| text.get(start..end))
                .map(str::to_string)
        })
        .map(|kql| kql.trim().to_string())
        .filter(|kql| !kql.is_empty())
}

impl AppView {
    fn kql_in_scope(&self, cx: &App) -> Option<String> {
        let editor = self.tabs.get(self.active_tab)?.editor.read(cx);
        if !editor.database_type().is_kql() {
            return None;
        }
        query_in_scope(
            editor
                .selected_text()
                .filter(|text| !text.trim().is_empty()),
            editor.text(),
            editor.cursor(),
        )
    }

    /// `kql` of the active tab without the keys that were followed in it.
    fn kql_for_ai(&self, kql: &str) -> String {
        let editor = self.tabs.get(self.active_tab).map(|tab| &tab.editor);
        super::fk_follow::without_followed_keys(editor.map(|own| own.entity_id()), kql)
    }

    fn ask_about_kql(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.sync_ai_panel_context(cx);
        // The query belongs to the active tab, so the panel must answer for,
        // and run on, that tab's connection.
        let target = self
            .active_profile
            .clone()
            .map(|profile| (self.services_for_profile(&profile), profile));
        self.ai_panel.update(cx, |panel, cx| {
            if let Some((services, profile)) = target {
                panel.set_services(services, cx);
                panel.retarget_profile(profile, cx);
            }
            panel.open_ask_with_prompt(AiPrompt::about_selection(prompt), cx);
        });
        self.ai_visible = true;
        cx.notify();
    }

    fn say_no_kql(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("kusto_studio.recipes.ai_needs_query"),
        );
        cx.notify();
    }

    pub(super) fn handle_explain_kql_with_ai(&mut self, cx: &mut Context<Self>) {
        match self.kql_in_scope(cx) {
            Some(kql) => self.ask_about_kql(explain_prompt(&self.kql_for_ai(&kql)), cx),
            None => self.say_no_kql(cx),
        }
    }

    pub(super) fn handle_make_kql_cheaper_with_ai(&mut self, cx: &mut Context<Self>) {
        let Some(kql) = self.kql_in_scope(cx) else {
            self.say_no_kql(cx);
            return;
        };
        let asked = self.kql_for_ai(&kql);
        let database = self
            .active_profile
            .as_ref()
            .and_then(|profile| profile.database.as_deref());
        let dialect = self
            .active_profile
            .as_ref()
            .map(|profile| sqlly_core::kusto_monitor::dialect_for_server(&profile.server))
            .unwrap_or_default();
        let schema =
            super::kql_intellisense::kql_schema_for(&self.completion_snapshot, database, dialect);
        let findings = if schema.is_empty() {
            Vec::new()
        } else {
            sqlly_intel::kql::diagnostics(&asked, &schema)
                .into_iter()
                .map(|finding| finding.message)
                .collect()
        };
        // Figures belong to the text that produced them, and to nothing else.
        let app: &App = cx;
        let statistics = self
            .tabs
            .get(self.active_tab)
            .map(|tab| tab.results.read(app))
            .filter(|results| {
                results
                    .query_sql()
                    .is_some_and(|ran| ran.trim() == kql.as_str())
            })
            .and_then(|results| results.kusto_run_statistics())
            .map(reported)
            .unwrap_or_default();
        let facts = CostFacts {
            findings,
            statistics,
        };
        self.ask_about_kql(cheaper_prompt(&asked, &facts), cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{ServerStatistics, query_in_scope, reported};

    #[test]
    fn the_query_around_the_cursor_is_used_without_a_selection() {
        let text = "Orders | take 1\n\nReturns\n| take 2\n";
        assert_eq!(
            query_in_scope(None, text, 20).as_deref(),
            Some("Returns\n| take 2")
        );
        assert_eq!(
            query_in_scope(Some(" Orders ".into()), text, 20).as_deref(),
            Some("Orders")
        );
        assert_eq!(query_in_scope(None, "", 0), None);
    }

    #[test]
    fn a_figure_the_cluster_left_out_is_not_mentioned() {
        assert!(reported(&ServerStatistics::default()).is_empty());
        let stats = ServerStatistics {
            extents_scanned: Some(3),
            extents_total: Some(9),
            ..Default::default()
        };
        assert_eq!(
            reported(&stats),
            [("Extents scanned".to_string(), "3 of 9".to_string())]
        );
    }
}
