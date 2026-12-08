//! The editor's dbt behavior: `ref('…')` / `source('…')` completions and
//! the plain-SQL view its analyzers read for a model file.

use super::*;
use std::sync::Arc;

fn dbt_editor_context(rel: &str) -> (tempfile::TempDir, Arc<crate::dbt_support::DbtEditorContext>) {
    let (dir, root) = crate::dbt_support::tests::fixture();
    let ctx = crate::dbt_support::tests::context(&root, rel);
    (dir, Arc::new(ctx))
}

#[gpui::test]
fn dbt_model_offers_project_models_inside_ref(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    let (_dir, ctx) = dbt_editor_context("models/orders.sql");
    let sql = "select * from {{ ref('stg";
    view.update(cx, |editor, cx| {
        editor.set_text(sql, cx);
        editor.cursor = sql.len();
        editor.set_dbt_context(Some(ctx), cx);
        editor.trigger_completions_manual(cx);
        let labels: Vec<&str> = editor
            .completions
            .iter()
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(labels, vec!["stg_orders"]);
        assert!(editor.completion_visible);
        assert_eq!(editor.completion_replace_start, sql.len() - 3);
    });
}

#[gpui::test]
fn dbt_source_table_completion_lists_only_that_sources_tables(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    let (_dir, ctx) = dbt_editor_context("models/orders.sql");
    let sql = "select * from {{ source('raw', '";
    view.update(cx, |editor, cx| {
        editor.set_text(sql, cx);
        editor.cursor = sql.len();
        editor.set_dbt_context(Some(ctx), cx);
        editor.trigger_completions_manual(cx);
        let labels: Vec<&str> = editor
            .completions
            .iter()
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(labels, vec!["customers", "order_items", "orders"]);
    });
}

#[gpui::test]
fn automatic_trigger_with_no_matching_model_stays_quiet(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    let (_dir, ctx) = dbt_editor_context("models/orders.sql");
    let sql = "select * from {{ ref('zzz";
    view.update(cx, |editor, cx| {
        editor.set_text(sql, cx);
        editor.cursor = sql.len();
        editor.set_dbt_context(Some(ctx), cx);
        editor.trigger_completions_with(false, cx);
        assert!(editor.completions.is_empty());
        assert!(!editor.completion_visible);
    });
}

#[gpui::test]
fn plain_editor_never_offers_dbt_completions(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    let sql = "select * from {{ ref('stg";
    view.update(cx, |editor, cx| {
        editor.set_text(sql, cx);
        editor.cursor = sql.len();
        editor.trigger_completions_manual(cx);
        assert!(editor.completions.iter().all(|i| i.label != "stg_orders"));
        // No dbt context: the analyzers read the buffer as-is.
        assert_eq!(editor.analysis_text().as_ref(), sql);
    });
}

#[gpui::test]
fn dbt_model_analyzers_read_a_same_length_plain_sql_view(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    let (_dir, ctx) = dbt_editor_context("models/orders.sql");
    let sql = "{{ config(materialized='table') }}\nselect o.id\nfrom {{ ref('stg_orders') }} o\n{% if is_incremental() %}where o.id > 0{% endif %}";
    view.update(cx, |editor, cx| {
        editor.set_text(sql, cx);
        editor.set_dbt_context(Some(ctx), cx);
        let text = editor.analysis_text();
        assert_eq!(text.len(), sql.len());
        assert!(text.contains("from analytics.stg_orders"));
        assert!(!text.contains("{{") && !text.contains("{%"));
        // The editor's own buffer is untouched.
        assert_eq!(editor.text(), sql);
        // Clearing the context restores the raw view.
        editor.set_dbt_context(None, cx);
        assert_eq!(editor.analysis_text().as_ref(), sql);
    });
}
