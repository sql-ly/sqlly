#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod fixtures;

use common::snapshot;
use fixtures::{batch, commit, fixture, read_only, rows, writable};
use sqlly_lance::history::{
    BranchMergeSupport, ExperimentTarget, LineageStep, MAIN_BRANCH, RestoreRehearsalRequest,
    execute_restore_rehearsal, prepare_restore_rehearsal,
};
use sqlly_lance::*;

async fn tags_and_branches(backend: BackendKind) {
    let fixture = fixture().await;
    let adapter = writable(&fixture, backend).await;
    let cancel = CancellationToken::new();
    commit(
        &adapter,
        MutationIntent::append("items", vec![batch(&[4], &["four"])]),
    )
    .await;

    let refs = adapter.list_refs("items", &cancel).await.unwrap();
    assert_eq!(refs.current.branch, None);
    assert_eq!(refs.current.head_version, 2);
    assert!(refs.current.lineage.is_empty());
    assert!(refs.tags.is_empty() && refs.branches.is_empty());
    assert!(matches!(
        refs.branch_merge,
        BranchMergeSupport::Unsupported { .. }
    ));

    let tag = adapter
        .create_tag("items", "good-v1", RefSelector::Version(1), &cancel)
        .await
        .unwrap();
    assert_eq!((tag.name.as_str(), tag.version), ("good-v1", 1));
    assert!(tag.created_at.is_some());
    assert!(
        adapter
            .create_tag("items", "good-v1", RefSelector::Version(2), &cancel)
            .await
            .is_err(),
        "tag names are unique"
    );

    let by_tag = adapter
        .checkout_ref("items", RefSelector::Tag("good-v1".to_owned()), &cancel)
        .await
        .unwrap();
    assert_eq!(by_tag.version, 1);
    assert!(!by_tag.adapter.is_writable());
    assert_eq!(rows(&by_tag.adapter, None).await.len(), 3);
    assert_eq!(rows(&adapter, None).await.len(), 4, "head did not move");
    let denied = by_tag
        .adapter
        .preview_mutation(MutationIntent::delete("items", "id = 1", 1), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        LanceError::MutationPermissionDenied { .. }
    ));

    let branch = adapter
        .create_branch("items", "experiment", RefSelector::Version(1), &cancel)
        .await
        .unwrap();
    assert_eq!(branch.name, "experiment");
    assert_eq!(branch.parent_branch, None);
    assert_eq!(branch.parent_version, 1);
    assert!(
        adapter
            .create_branch("items", MAIN_BRANCH, RefSelector::Version(1), &cancel)
            .await
            .is_err()
    );

    let on_branch = adapter
        .checkout_ref(
            "items",
            RefSelector::Branch("experiment".to_owned()),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(on_branch.branch.as_deref(), Some("experiment"));
    assert_eq!(rows(&on_branch.adapter, None).await.len(), 3);
    let branch_refs = on_branch.adapter.list_refs("items", &cancel).await.unwrap();
    assert_eq!(branch_refs.current.branch.as_deref(), Some("experiment"));
    assert_eq!(
        branch_refs.current.lineage,
        vec![LineageStep {
            branch: None,
            version: 1
        }]
    );

    let refs = adapter.list_refs("items", &cancel).await.unwrap();
    assert_eq!(refs.tags.len(), 1);
    assert_eq!(refs.branches.len(), 1);
    assert_eq!(refs.current.head_version, 2, "branching leaves main alone");

    let stale = adapter
        .delete_tag("items", "good-v1", 2, &cancel)
        .await
        .unwrap_err();
    assert!(matches!(stale, LanceError::StaleHead { .. }));
    adapter
        .delete_tag("items", "good-v1", 1, &cancel)
        .await
        .unwrap();
    adapter
        .delete_branch("items", "experiment", &cancel)
        .await
        .unwrap();
    let refs = adapter.list_refs("items", &cancel).await.unwrap();
    assert!(refs.tags.is_empty() && refs.branches.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_tags_branches_and_checkouts() {
    tags_and_branches(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_table_tags_branches_and_checkouts() {
    tags_and_branches(BackendKind::EmbeddedLanceDb).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_profiles_can_list_and_check_out_but_not_manage_refs() {
    let fixture = fixture().await;
    let before = snapshot(&fixture.root);
    let adapter = read_only(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::RefManagement)
            .unwrap()
            .state,
        CapabilityState::PermissionDenied
    );
    adapter.list_refs("items", &cancel).await.unwrap();
    adapter
        .checkout_ref("items", RefSelector::Version(1), &cancel)
        .await
        .unwrap();
    for error in [
        adapter
            .create_tag("items", "t", RefSelector::Version(1), &cancel)
            .await
            .unwrap_err(),
        adapter
            .create_branch("items", "b", RefSelector::Version(1), &cancel)
            .await
            .map(|_| ())
            .unwrap_err(),
        adapter
            .delete_tag("items", "t", 1, &cancel)
            .await
            .unwrap_err(),
        adapter
            .create_disposable_copy(
                "items",
                RefSelector::Version(1),
                &fixture._temp.path().join("copy.lance"),
                &cancel,
            )
            .await
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, LanceError::MutationPermissionDenied { .. }),
            "{error:?}"
        );
    }
    assert_eq!(
        snapshot(&fixture.root),
        before,
        "read-only refs wrote files"
    );
    let missing = adapter
        .checkout_ref("items", RefSelector::Tag("nope".to_owned()), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(missing, LanceError::Lance { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disposable_copy_is_independent_and_leaves_the_original_untouched() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    commit(
        &adapter,
        MutationIntent::append("items", vec![batch(&[4], &["four"])]),
    )
    .await;
    let rehearsal_dir = fixture._temp.path().join("rehearsal");
    std::fs::create_dir(&rehearsal_dir).unwrap();
    let destination = rehearsal_dir.join("items.lance");
    for bad in [
        std::path::PathBuf::from("relative.lance"),
        fixture._temp.path().join("no-suffix"),
        fixture.dataset.join("inside.lance"),
    ] {
        assert!(
            adapter
                .create_disposable_copy("items", RefSelector::Version(1), &bad, &cancel)
                .await
                .is_err(),
            "{bad:?}"
        );
    }

    let before = snapshot(&fixture.root);
    let copy = adapter
        .create_disposable_copy("items", RefSelector::Version(1), &destination, &cancel)
        .await
        .unwrap();
    assert_eq!(copy.source_version, 1);
    assert_eq!(copy.copy_table, "items");
    assert_eq!(
        snapshot(&fixture.root),
        before,
        "copy wrote into the source"
    );
    assert!(
        adapter
            .create_disposable_copy("items", RefSelector::Version(1), &destination, &cancel)
            .await
            .is_err(),
        "an existing destination is never overwritten"
    );

    let rehearsal = LanceAdapter::open_writable_raw(&copy.path, true)
        .await
        .unwrap();
    assert_eq!(rows(&rehearsal, None).await.len(), 3);
    commit(&rehearsal, MutationIntent::delete("items", "id = 1", 1)).await;
    assert_eq!(rows(&rehearsal, None).await.len(), 2);

    assert_eq!(
        snapshot(&fixture.root),
        before,
        "copy edits reached the source"
    );
    assert_eq!(rows(&adapter, None).await.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn experiment_branch_rehearsal_keeps_main_unchanged() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::RawLance).await;
    let cancel = CancellationToken::new();
    let main_rows = rows(&adapter, None).await;
    let target = adapter
        .create_experiment_branch("items", "fix-labels", 1, &cancel)
        .await
        .unwrap();
    let ExperimentTarget::Branch(branch) = target else {
        panic!("expected a branch");
    };
    assert_eq!(branch.parent_version, 1);
    assert_eq!(rows(&adapter, None).await, main_rows);
    assert_eq!(
        adapter
            .list_refs("items", &cancel)
            .await
            .unwrap()
            .current
            .head_version,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_captures_a_pre_restore_tag_at_the_replaced_head() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    commit(&adapter, MutationIntent::delete("items", "id = 3", 1)).await;
    let mut request = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    request.capture_pre_restore_tag = Some("before-restore".to_owned());
    let rehearsal = prepare_restore_rehearsal(&adapter, request, cancel.clone())
        .await
        .unwrap();
    assert_eq!(rehearsal.pre_restore_tag(), Some("before-restore"));
    assert!(rehearsal.warnings().is_empty());
    let execution = execute_restore_rehearsal(&adapter, rehearsal, cancel.clone())
        .await
        .unwrap();
    assert_eq!(execution.resulting_head_version, 3);

    let refs = adapter.list_refs("items", &cancel).await.unwrap();
    assert_eq!(refs.tags.len(), 1);
    assert_eq!(refs.tags[0].name, "before-restore");
    assert_eq!(refs.tags[0].version, 2);
    let replaced = adapter
        .checkout_ref(
            "items",
            RefSelector::Tag("before-restore".to_owned()),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(rows(&replaced.adapter, None).await.len(), 2);
    assert_eq!(rows(&adapter, None).await.len(), 3);

    let mut duplicate = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    duplicate.capture_pre_restore_tag = Some("before-restore".to_owned());
    assert!(
        prepare_restore_rehearsal(&adapter, duplicate, cancel)
            .await
            .is_err()
    );
}
