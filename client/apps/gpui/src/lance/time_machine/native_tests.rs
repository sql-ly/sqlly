//! The Studio demo's Time Machine story through the panel's own backends, on a
//! temporary LanceDB: a good version, then a bad one where one chunk moved
//! from region US to CA.

use std::collections::BTreeMap;

use futures::StreamExt as _;
use sqlly_core::DatabaseType;
use sqlly_lance::history::DEFAULT_HISTORY_ROW_BUDGET;
use sqlly_lance::{
    ApprovedCatalogAction, CatalogIntent, ColumnSpec, ColumnTypeSpec, LanceAdapter, RecordBatch,
    RefSelector, SqlRequest,
};

use super::refs_backend::{LanceRefsBackend as _, NativeRefsBackend};
use super::refs_model::ref_write_gate;
use super::scope_model::CompareScope;
use super::*;
use crate::lance::management_backend::open_writable_adapter;

const ROWS: usize = 1_200;
const TABLE: &str = "chunks";

struct Demo {
    _root: tempfile::TempDir,
    profile: ConnectionProfile,
    good: u64,
    bad: u64,
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    crate::ensure_test_tokio_runtime();
    crate::tokio_handle().block_on(future)
}

/// More rows than the display limit, so unchanged rows could crowd the one
/// change out if they were listed.
async fn chunk_rows(adapter: &LanceAdapter) -> Vec<RecordBatch> {
    let values = (0..ROWS)
        .map(|index| format!("('chunk-{index:05}', '{}')", ["US", "CA", "EU"][index % 3]))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT arrow_cast(column1, 'Utf8') AS chunk_id, arrow_cast(column2, 'Utf8') AS region \
         FROM (VALUES {values})"
    );
    let result = adapter
        .execute_sql(SqlRequest::new(sql, Vec::new()), CancellationToken::new())
        .await
        .unwrap();
    result
        .stream
        .map(|batch| batch.unwrap())
        .collect::<Vec<_>>()
        .await
}

async fn commit(adapter: &LanceAdapter, intent: MutationIntent) -> u64 {
    let token = CancellationToken::new();
    let preview = adapter
        .preview_mutation(intent.clone(), &token)
        .await
        .unwrap();
    let approval = adapter.approve_mutation(&preview).unwrap();
    adapter
        .commit_mutation(approval, intent, &token)
        .await
        .unwrap()
        .new_version
}

fn demo() -> Demo {
    let root = tempfile::tempdir().unwrap();
    let mut profile = ConnectionProfile::lance_local(
        "studio copy",
        root.path().to_str().unwrap(),
        DatabaseType::LanceDb,
    )
    .unwrap();
    profile.block_all_but_select = false;
    profile.enforce_read_only = false;
    let (good, bad) = block_on(async {
        let token = CancellationToken::new();
        let adapter = open_writable_adapter(&profile, &token).await.unwrap();
        let preview = adapter
            .preview_catalog_action(
                CatalogIntent::CreateTable {
                    table: TABLE.into(),
                    columns: vec![
                        ColumnSpec::new("chunk_id", ColumnTypeSpec::Utf8, true),
                        ColumnSpec::new("region", ColumnTypeSpec::Utf8, true),
                    ],
                    table_metadata: BTreeMap::new(),
                },
                &token,
            )
            .await
            .unwrap();
        adapter
            .commit_catalog_action(
                ApprovedCatalogAction {
                    preview_id: preview.preview_id,
                    operation_hash: preview.operation_hash,
                },
                &token,
            )
            .await
            .unwrap();
        let rows = chunk_rows(&adapter).await;
        let good = commit(&adapter, MutationIntent::append(TABLE, rows)).await;
        let bad = commit(
            &adapter,
            MutationIntent::update(
                TABLE,
                "chunk_id = 'chunk-00042'",
                BTreeMap::from([("region".to_owned(), "'CA'".to_owned())]),
                1,
            ),
        )
        .await;
        (good, bad)
    });
    Demo {
        _root: root,
        profile,
        good,
        bad,
    }
}

fn scoped(demo: &Demo) -> ScopedCompareRequest {
    ScopedCompareRequest {
        table: TABLE.into(),
        base_version: demo.bad,
        target_version: demo.good,
        key_column: "chunk_id".into(),
        scope: CompareScope::default(),
    }
}

fn assert_one_changed_row(comparison: &VersionComparison) {
    assert_eq!(comparison.counts.changed, 1);
    assert_eq!(comparison.counts.unchanged, ROWS as u64 - 1);
    assert_eq!((comparison.counts.added, comparison.counts.removed), (0, 0));
    assert!(!comparison.cost.display_rows_truncated);
    assert_eq!(
        comparison.rows.len(),
        1,
        "only the real difference is listed"
    );
    let row = &comparison.rows[0];
    assert_eq!(row.key, "chunk-00042");
    assert_eq!(row.kind, RowChangeKind::Changed);
    let region = comparison
        .columns
        .iter()
        .position(|column| column == "region")
        .unwrap();
    let value = |values: &Option<Vec<Option<CellValue>>>| {
        values.as_ref().expect("the row exists on both sides")[region].clone()
    };
    assert_eq!(value(&row.before), Some(CellValue::String("CA".into())));
    assert_eq!(value(&row.after), Some(CellValue::String("US".into())));
    assert_eq!(row.changed_columns, [region]);
}

#[test]
fn compare_lists_only_the_changed_row_with_both_sides() {
    let demo = demo();
    let backend = NativeCompareBackend::new(demo.profile.clone());
    let comparison =
        block_on(backend.compare_scoped(scoped(&demo), CancellationToken::new())).unwrap();
    assert_eq!(comparison.completeness, ComparisonCompleteness::Complete);
    assert_one_changed_row(&comparison);
    assert_eq!(comparison.cost.rows_examined, 2 * ROWS as u64);
    assert_eq!(
        comparison.cost.cells_examined,
        2 * 2 * ROWS as u64,
        "both columns of every row on both sides were read"
    );
}

#[test]
fn restore_rehearsal_reports_the_one_row_change_set() {
    let demo = demo();
    let backend = NativeLanceMutationBackend::new(demo.profile.clone());
    let rehearsal = block_on(backend.preview_restore(
        RestorePreviewRequest {
            table: TABLE.into(),
            base_version: demo.bad,
            target_version: demo.good,
            key_columns: vec!["chunk_id".into()],
            row_budget: DEFAULT_HISTORY_ROW_BUDGET,
            sample_limit: RESTORE_SAMPLE_LIMIT,
            pre_restore_tag: None,
        },
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(rehearsal.preview.observed_head_version, demo.bad);
    assert_eq!(
        rehearsal.preview.affected_rows, ROWS as u64,
        "the restored version's size, not a change count"
    );
    let delta = scoped_comparison(&scoped(&demo), rehearsal.delta).unwrap();
    assert_one_changed_row(&delta);
}

#[test]
fn tags_and_branches_need_a_writable_connection_not_the_restore_opt_in() {
    let demo = demo();
    let guard = ReviewGuard::new(WritePermission::from_profile(&demo.profile, None));
    assert!(!guard.panel_write_enabled());
    assert_eq!(guard.preview_gate(), Err(PreviewGate::PanelWriteLocked));
    assert_eq!(ref_write_gate(guard.permission()), Ok(()));

    let backend = NativeRefsBackend::new(demo.profile.clone());
    let token = CancellationToken::new();
    let tag = block_on(backend.create_tag(
        TABLE,
        "good-release",
        RefSelector::Version(demo.good),
        token.clone(),
    ))
    .unwrap();
    assert_eq!(tag.version, demo.good);
    block_on(backend.create_experiment_branch(TABLE, "fix-region", demo.bad, token.clone()))
        .unwrap();
    let refs = block_on(backend.list_refs(TABLE, token)).unwrap();
    assert!(refs.tags.iter().any(|tag| tag.name == "good-release"));
    assert!(
        refs.branches
            .iter()
            .any(|branch| branch.name == "fix-region")
    );
    assert_eq!(refs.current.head_version, demo.bad, "refs never move main");
}
