#![cfg(not(target_arch = "wasm32"))]

use sqlly_lance::{DistanceMetric, SearchMode};
use sqlly_services::retrieval_lab::saved_search::{
    SAVED_SEARCH_FORMAT, SavedFilterStage, SavedSearch, SavedSearchConfig, SavedSearchError,
    SavedSearchInputs, SavedSearchMode, SavedSearchStore, default_directory,
};

fn config() -> SavedSearchConfig {
    SavedSearchConfig {
        mode: SavedSearchMode::FilteredVector,
        top_k: 5,
        vector_column: Some("embedding".into()),
        metric: Some(DistanceMetric::Cosine),
        execution: Some(SearchMode::Approximate),
        text_column: None,
        filter: Some("region = 'US'".into()),
        filter_stage: Some(SavedFilterStage::PreFilter),
        rrf_rank_constant: None,
        linear_vector_weight: None,
        reranker: None,
    }
}

fn inputs() -> SavedSearchInputs {
    SavedSearchInputs {
        vector: Some(vec![0.25, 0.5, 1.0]),
        text: Some("refund policy".into()),
    }
}

fn search(name: &str, store_inputs: bool) -> SavedSearch {
    SavedSearch::new(
        name,
        "conn-1",
        "chunks",
        Some(7),
        config(),
        inputs(),
        store_inputs,
    )
    .unwrap()
}

#[test]
fn save_list_load_round_trip_keeps_config_version_and_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path());
    let saved = search("US refunds", true);
    let path = store.save(&saved).unwrap();
    assert_eq!(path, directory.path().join(format!("{}.json", saved.id)));
    let loaded = store.load(&saved.id).unwrap();
    assert_eq!(loaded, saved);
    assert_eq!(loaded.pinned_version, Some(7));
    assert_eq!(loaded.format, SAVED_SEARCH_FORMAT);
    assert_eq!(loaded.inputs.unwrap().vector, Some(vec![0.25, 0.5, 1.0]));
    assert_eq!(store.list_for("conn-1", "chunks").unwrap().len(), 1);
    assert!(store.list_for("conn-1", "other").unwrap().is_empty());
    assert!(store.list_for("conn-2", "chunks").unwrap().is_empty());
}

#[test]
fn privacy_toggle_never_writes_query_text_or_vector() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path());
    let saved = search("private", false);
    assert!(!saved.inputs_stored());
    let path = store.save(&saved).unwrap();
    let body = std::fs::read_to_string(path).unwrap();
    assert!(!body.contains("refund policy"));
    assert!(!body.contains("0.25"));
    assert!(!body.contains("\"inputs\""));
    assert!(store.load(&saved.id).unwrap().inputs.is_none());
}

#[test]
fn names_are_validated_and_unique_per_table_ignoring_case() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path());
    store.save(&search("Refunds", true)).unwrap();
    assert!(matches!(
        store.save(&search("refunds", true)),
        Err(SavedSearchError::DuplicateName(_))
    ));
    let other_table =
        SavedSearch::new("refunds", "conn-1", "docs", None, config(), inputs(), true).unwrap();
    store.save(&other_table).unwrap();
    for bad in ["", "   ", "tab\there", &"x".repeat(121)] {
        assert!(matches!(
            SavedSearch::new(bad, "c", "t", None, config(), inputs(), true),
            Err(SavedSearchError::InvalidName)
        ));
    }
}

#[test]
fn rename_and_delete_by_id() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path());
    let first = search("first", true);
    let second = search("second", true);
    store.save(&first).unwrap();
    store.save(&second).unwrap();
    assert!(matches!(
        store.rename(&first.id, "SECOND"),
        Err(SavedSearchError::DuplicateName(_))
    ));
    let renamed = store.rename(&first.id, "  renamed  ").unwrap();
    assert_eq!(renamed.name, "renamed");
    assert!(renamed.updated_at >= renamed.created_at);
    assert_eq!(store.load(&first.id).unwrap().name, "renamed");
    // Renaming to its own name (any case) is not a clash.
    store.rename(&first.id, "RENAMED").unwrap();
    store.delete(&first.id).unwrap();
    assert!(matches!(
        store.load(&first.id),
        Err(SavedSearchError::NotFound(_))
    ));
    assert!(matches!(
        store.delete(&first.id),
        Err(SavedSearchError::NotFound(_))
    ));
    // IDs never escape the directory.
    assert!(matches!(
        store.delete("../evil"),
        Err(SavedSearchError::NotFound(_))
    ));
    let names: Vec<_> = store
        .list()
        .unwrap()
        .0
        .into_iter()
        .map(|search| search.name)
        .collect();
    assert_eq!(names, ["second"]);
}

#[test]
fn bad_files_are_reported_without_hiding_good_ones() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path());
    store.save(&search("good", true)).unwrap();
    std::fs::write(directory.path().join("broken.json"), "{not json").unwrap();
    let mut future = serde_json::to_value(search("future", true)).unwrap();
    future["format"] = serde_json::json!(SAVED_SEARCH_FORMAT + 1);
    std::fs::write(
        directory.path().join("future.json"),
        serde_json::to_string(&future).unwrap(),
    )
    .unwrap();
    std::fs::write(directory.path().join("notes.txt"), "ignored").unwrap();
    let (searches, failures) = store.list().unwrap();
    assert_eq!(searches.len(), 1);
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .any(|error| matches!(error, SavedSearchError::UnsupportedFormat { .. }))
    );
}

#[test]
fn missing_directory_lists_nothing_and_default_sits_beside_presets() {
    let directory = tempfile::tempdir().unwrap();
    let store = SavedSearchStore::new(directory.path().join("absent"));
    let (searches, failures) = store.list().unwrap();
    assert!(searches.is_empty() && failures.is_empty());
    let default = default_directory();
    assert!(default.ends_with("SQLLY/saved-searches"));
}
