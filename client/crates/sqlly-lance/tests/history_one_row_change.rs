//! The Studio demo's Time Machine story on a small temporary copy: a good version, then a bad
//! version where exactly one chunk moved from region US to CA.

use std::sync::Arc;

use arrow_array::{RecordBatch, RecordBatchIterator, StringArray};
use sqlly_lance::history::*;
use sqlly_lance::*;
use tempfile::TempDir;

const ROWS: usize = 1_500;
const CHANGED_KEY: &str = "chunk-00042";

struct Demo {
    _temp: TempDir,
    adapter: LanceAdapter,
    good: u64,
    bad: u64,
}

fn chunks() -> RecordBatch {
    let ids = (0..ROWS).map(|index| format!("chunk-{index:05}"));
    let regions = (0..ROWS).map(|index| ["US", "CA", "EU"][index % 3]);
    let texts = (0..ROWS).map(|index| format!("support note {index}"));
    let schema = Arc::new(Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("text", DataType::Utf8, false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(ids)),
            Arc::new(StringArray::from_iter_values(regions)),
            Arc::new(StringArray::from_iter_values(texts)),
        ],
    )
    .unwrap()
}

/// Builds the demo like `generate-studio-demo` does: create, then a one-row update.
async fn demo() -> Demo {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_str().unwrap().to_owned();
    let connection = lancedb::connect(&root).execute().await.unwrap();
    let batch = chunks();
    let schema = batch.schema();
    let table = connection
        .create_table(
            "chunks",
            Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema))
                as Box<dyn arrow_array::RecordBatchReader + Send>,
        )
        .execute()
        .await
        .unwrap();
    let good = table.version().await.unwrap();
    let update = table
        .update()
        .only_if(format!("chunk_id = '{CHANGED_KEY}'"))
        .column("region", "'CA'")
        .execute()
        .await
        .unwrap();
    assert_eq!(update.rows_updated, 1);
    let bad = table.version().await.unwrap();
    let adapter = LanceAdapter::open_writable_raw(&temp.path().join("chunks.lance"), true)
        .await
        .unwrap();
    Demo {
        _temp: temp,
        adapter,
        good,
        bad,
    }
}

/// The options the Time Machine panel sends for its default "Keyed exact (full)" scope.
fn panel_options() -> HistoryCompareOptions {
    HistoryCompareOptions {
        mode: HistoryCompareMode::Full,
        row_budget: DEFAULT_HISTORY_ROW_BUDGET,
        diff_limit: DEFAULT_HISTORY_DIFF_LIMIT,
        filter: None,
        include_unchanged: false,
    }
}

fn region(record: &HistoryRecord) -> String {
    record.values["region"].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_row_compare_lists_only_that_row_with_both_sides() {
    let demo = demo().await;
    let mut request =
        HistoryCompareRequest::new("chunks", demo.bad, demo.good, vec!["chunk_id".to_owned()]);
    request.options = panel_options();
    let comparison = compare_versions(&demo.adapter, request, CancellationToken::new())
        .await
        .unwrap();
    assert!(comparison.is_complete());
    assert_eq!(
        comparison.counts,
        HistoryDiffCounts {
            added: 0,
            removed: 0,
            changed: 1,
            unchanged: ROWS as u64 - 1,
        }
    );
    assert!(!comparison.records_truncated, "one difference fits easily");
    assert_eq!(
        comparison.records.len(),
        1,
        "only real differences are listed"
    );
    let record = &comparison.records[0];
    assert_eq!(record.change, HistoryChange::Changed);
    assert_eq!(record.key.values[0].to_string(), CHANGED_KEY);
    let before = record
        .before
        .as_ref()
        .expect("the bad version holds the row");
    let after = record
        .after
        .as_ref()
        .expect("the good version holds the row");
    assert_eq!(region(before), "CA");
    assert_eq!(region(after), "US");
    assert_eq!(
        record
            .fields
            .iter()
            .map(|field| field.column.as_str())
            .collect::<Vec<_>>(),
        ["region"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_rows_beyond_the_output_limit_never_hide_the_change() {
    let demo = demo().await;
    let mut request =
        HistoryCompareRequest::new("chunks", demo.bad, demo.good, vec!["chunk_id".to_owned()]);
    request.options = panel_options();
    request.options.diff_limit = 10;
    let comparison = compare_versions(&demo.adapter, request, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(comparison.records.len(), 1);
    assert!(!comparison.records_truncated);
    assert_eq!(comparison.counts.changed, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_rehearsal_reports_the_one_row_change_set() {
    let demo = demo().await;
    let mut request = RestoreRehearsalRequest::new("chunks", demo.good, vec!["chunk_id".into()]);
    request.compare = HistoryCompareOptions::full(DEFAULT_HISTORY_ROW_BUDGET);
    request.allow_without_pre_restore_ref = true;
    let rehearsal = prepare_restore_rehearsal(&demo.adapter, request, CancellationToken::new())
        .await
        .unwrap();
    let delta = &rehearsal.preview_delta;
    assert_eq!(
        (delta.before_version, delta.after_version),
        (demo.bad, demo.good)
    );
    assert!(delta.is_complete());
    assert_eq!(
        (
            delta.counts.added,
            delta.counts.removed,
            delta.counts.changed
        ),
        (0, 0, 1)
    );
    assert_eq!(delta.records.len(), 1);
    let record = &delta.records[0];
    assert_eq!(region(record.before.as_ref().unwrap()), "CA");
    assert_eq!(region(record.after.as_ref().unwrap()), "US");
    // The mutation preview's row count is the size of the restored version, not a change count.
    assert_eq!(rehearsal.mutation_preview.affected_rows, ROWS as u64);
    assert_eq!(rehearsal.observed_head_version(), demo.bad);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_and_branches_need_only_a_writable_connection() {
    let demo = demo().await;
    let token = CancellationToken::new();
    let tag = demo
        .adapter
        .create_tag(
            "chunks",
            "good-release",
            RefSelector::Version(demo.good),
            &token,
        )
        .await
        .unwrap();
    assert_eq!(tag.version, demo.good);
    let branch = demo
        .adapter
        .create_experiment_branch("chunks", "fix-region", demo.bad, &token)
        .await
        .unwrap();
    assert!(matches!(branch, ExperimentTarget::Branch(ref info) if info.name == "fix-region"));
    let refs = demo.adapter.list_refs("chunks", &token).await.unwrap();
    assert!(refs.tags.iter().any(|tag| tag.name == "good-release"));
    assert!(
        refs.branches
            .iter()
            .any(|branch| branch.name == "fix-region")
    );
    let versions = demo.adapter.versions("chunks", &token).await.unwrap();
    assert_eq!(versions.resolved_version, demo.bad, "refs never move main");
}
