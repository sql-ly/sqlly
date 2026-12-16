use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlly_retrieval::project::{
    BundleFile, DatasetAvailability, DatasetResolver, MissingDependency, ParameterKind,
    ProjectBindings, ProjectDataset, ProjectManifest, ProjectParameter, ProjectSearch,
    ProjectSuite, SampleBundle, ScanFindingKind, bundle_file_sha256, open_project,
    portable_dataset_ref, scan_project_artifacts, scan_project_artifacts_with_manifest,
    scan_project_readers,
};
use sqlly_retrieval::{
    ConnectionId, DatasetId, DatasetRef, DatasetSelector, EvaluationSuite, JudgedQuery, Judgment,
    PROJECT_MANIFEST_FILE, ProjectId, QueryId, RecordId, SearchInput, SearchIntent, SuiteId,
};

fn manifest() -> ProjectManifest {
    let mut manifest = ProjectManifest::new(ProjectId::from("acme-retrieval"), "Acme retrieval");
    manifest.parameters.insert(
        "kb".into(),
        ProjectParameter {
            description: "Local connection to the Acme support knowledge base".into(),
            kind: ParameterKind::Connection,
        },
    );
    manifest.parameters.insert(
        "chunk_table".into(),
        ProjectParameter {
            description: "Chunk table name".into(),
            kind: ParameterKind::Text,
        },
    );
    manifest.environments.insert(
        "staging".into(),
        BTreeMap::from([("chunk_table".into(), "chunks".into())]),
    );
    manifest.datasets.insert(
        "kb".into(),
        ProjectDataset {
            dataset_id: DatasetId::from("acme-support-kb"),
            connection: "kb".into(),
            table: "${chunk_table}".into(),
            namespace: None,
            branch: None,
            pin: DatasetSelector::Version(14),
            schema_fingerprint: Some("schema-v3".into()),
            format_version: None,
        },
    );
    let local = DatasetRef::new(
        DatasetId::from("acme-support-kb"),
        ConnectionId::from("4f6c1a2e-local-machine-id"),
        "chunks",
        DatasetSelector::Version(14),
    );
    manifest.saved_searches.insert(
        "e417-full-text".into(),
        ProjectSearch {
            dataset: "kb".into(),
            config: SearchIntent::full_text(portable_dataset_ref(&local, "kb"), "error E-417", 5),
        },
    );
    let mut query = JudgedQuery::new(
        QueryId::from("q-e417"),
        DatasetId::from("acme-support-kb"),
        SearchInput::Text("error E-417".into()),
        5,
    );
    query
        .judgments
        .insert(RecordId::from("chunk-00042"), Judgment::human(2));
    manifest.suites.insert(
        "release-gate".into(),
        ProjectSuite {
            dataset: "kb".into(),
            suite: EvaluationSuite::new(SuiteId::from("gate"), "Release gate", vec![query]),
            replay: None,
        },
    );
    manifest.notes.insert(
        "E-417".into(),
        "The broken release moved the chunk to CA.".into(),
    );
    manifest
}

struct Resolver(BTreeMap<(String, String), DatasetAvailability>);

impl DatasetResolver for Resolver {
    fn resolve(
        &self,
        connection_id: &ConnectionId,
        table: &str,
        _dataset: &ProjectDataset,
    ) -> DatasetAvailability {
        self.0
            .get(&(connection_id.to_string(), table.to_owned()))
            .cloned()
            .unwrap_or(DatasetAvailability::TableMissing)
    }
}

fn bindings(connection: &str) -> ProjectBindings {
    ProjectBindings {
        environment: Some("staging".into()),
        values: BTreeMap::from([("kb".into(), connection.into())]),
    }
}

#[test]
fn canonical_json_is_deterministic_and_round_trips() {
    let manifest = manifest();
    let json = manifest.to_canonical_json().unwrap();
    assert!(json.ends_with("}\n"));
    assert!(!json.contains('\r'));
    assert!(
        !json.contains("local-machine-id"),
        "connection IDs stay local"
    );
    let restored = ProjectManifest::from_json(&json).unwrap();
    assert_eq!(restored, manifest);
    assert_eq!(restored.to_canonical_json().unwrap(), json);
    assert!(ProjectManifest::from_json(&json.replace('\n', "\r\n")).is_ok());
}

#[test]
fn validation_rejects_unpinned_and_machine_specific_references() {
    let mut head = manifest();
    head.datasets.get_mut("kb").unwrap().pin = DatasetSelector::Head;
    assert!(
        head.validate()
            .unwrap_err()
            .to_string()
            .contains("not pinned")
    );

    let mut local = manifest();
    local
        .saved_searches
        .get_mut("e417-full-text")
        .unwrap()
        .config
        .dataset
        .connection_id = ConnectionId::from("4f6c1a2e-local-machine-id");
    assert!(
        local
            .validate()
            .unwrap_err()
            .to_string()
            .contains("machine-specific")
    );

    let mut connection_in_environment = manifest();
    connection_in_environment
        .environments
        .get_mut("staging")
        .unwrap()
        .insert("kb".into(), "some-connection".into());
    assert!(connection_in_environment.validate().is_err());

    let mut escaping = manifest();
    escaping.sample_bundle = Some(SampleBundle {
        files: vec![BundleFile {
            path: "../outside.json".into(),
            sha256: "0".repeat(64),
            bytes: 0,
            content: "nothing".into(),
        }],
    });
    assert!(escaping.validate().is_err());
}

#[test]
fn opening_binds_pinned_versions_and_reports_missing_dependencies() {
    let manifest = manifest();
    let resolver = Resolver(BTreeMap::from([(
        ("local-kb".into(), "chunks".into()),
        DatasetAvailability::Available {
            version: 14,
            schema_fingerprint: Some("schema-v3".into()),
        },
    )]));
    let report = open_project(&manifest, &bindings("local-kb"), &resolver).unwrap();
    assert!(report.is_ready(), "{:?}", report.missing);
    let bound = &report.bound["kb"];
    assert_eq!(bound.dataset.connection_id.as_str(), "local-kb");
    assert_eq!(bound.dataset.selector, DatasetSelector::Version(14));
    let search = report.bind_search(&manifest, "e417-full-text").unwrap();
    assert_eq!(search.dataset.connection_id.as_str(), "local-kb");
    assert_eq!(search.dataset.table, "chunks");

    let unbound = open_project(&manifest, &ProjectBindings::default(), &resolver).unwrap();
    assert!(
        unbound
            .missing
            .contains(&MissingDependency::UnboundParameter {
                parameter: "kb".into()
            })
    );
    assert!(unbound.bound.is_empty());
    assert!(unbound.bind_search(&manifest, "e417-full-text").is_err());
}

#[test]
fn a_missing_pinned_version_is_never_replaced_by_head() {
    let manifest = manifest();
    for availability in [
        DatasetAvailability::PinnedVersionMissing {
            head_version: Some(20),
        },
        // A resolver that answers with a different version is not trusted.
        DatasetAvailability::Available {
            version: 20,
            schema_fingerprint: Some("schema-v3".into()),
        },
    ] {
        let resolver = Resolver(BTreeMap::from([(
            ("local-kb".into(), "chunks".into()),
            availability,
        )]));
        let report = open_project(&manifest, &bindings("local-kb"), &resolver).unwrap();
        assert!(report.bound.is_empty());
        assert!(matches!(
            &report.missing[0],
            MissingDependency::Dataset {
                availability: DatasetAvailability::PinnedVersionMissing {
                    head_version: Some(20)
                },
                ..
            }
        ));
    }

    let changed = Resolver(BTreeMap::from([(
        ("local-kb".into(), "chunks".into()),
        DatasetAvailability::Available {
            version: 14,
            schema_fingerprint: Some("schema-v4".into()),
        },
    )]));
    let report = open_project(&manifest, &bindings("local-kb"), &changed).unwrap();
    assert!(matches!(
        report.missing[0],
        MissingDependency::SchemaChanged { .. }
    ));
}

#[test]
fn artifact_scan_rejects_secrets_paths_and_undeclared_data() {
    let mut manifest = manifest();
    let sample = b"{\"chunk_id\":\"chunk-00042\",\"text\":\"synthetic\"}\n".to_vec();
    manifest.sample_bundle = Some(SampleBundle {
        files: vec![BundleFile {
            path: "samples/chunks.jsonl".into(),
            sha256: bundle_file_sha256(&sample),
            bytes: sample.len() as u64,
            content: "one synthetic chunk".into(),
        }],
    });
    let manifest_file = (
        PROJECT_MANIFEST_FILE.to_owned(),
        manifest.to_canonical_json().unwrap().into_bytes(),
    );
    let clean = scan_project_artifacts(&[
        manifest_file.clone(),
        ("samples/chunks.jsonl".into(), sample.clone()),
    ]);
    assert!(clean.passed(), "{:#?}", clean.findings);

    let kinds = |files: &[(String, Vec<u8>)]| {
        scan_project_artifacts(files)
            .findings
            .into_iter()
            .map(|finding| finding.kind)
            .collect::<Vec<_>>()
    };
    assert!(
        kinds(&[
            manifest_file.clone(),
            ("samples/chunks.jsonl".into(), sample.clone()),
            ("notes.txt".into(), b"extra".to_vec()),
        ])
        .contains(&ScanFindingKind::UndeclaredFile)
    );
    assert!(
        kinds(&[
            manifest_file.clone(),
            ("samples/chunks.jsonl".into(), b"tampered".to_vec()),
        ])
        .contains(&ScanFindingKind::ChecksumMismatch)
    );
    assert!(
        kinds(std::slice::from_ref(&manifest_file)).contains(&ScanFindingKind::MissingBundleFile)
    );

    let leaky = manifest.to_canonical_json().unwrap().replace(
        "The broken release moved the chunk to CA.",
        "see /Users/alice/kb and postgres://admin:hunter2@db/kb",
    );
    let found = kinds(&[
        (PROJECT_MANIFEST_FILE.to_owned(), leaky.into_bytes()),
        ("samples/chunks.jsonl".into(), sample),
    ]);
    assert!(found.contains(&ScanFindingKind::LocalPath), "{found:?}");
    assert!(
        found.contains(&ScanFindingKind::PossibleSecret),
        "{found:?}"
    );

    let secret_file = b"{\"api_key\": \"sk-live-123\"}".to_vec();
    assert!(
        kinds(&[
            manifest_file.clone(),
            ("samples/chunks.jsonl".into(), secret_file)
        ])
        .contains(&ScanFindingKind::PossibleSecret)
    );

    // RET-C1: benign first match must not mask a later real secret.
    let shadowed_password =
        b"{\"password\": \"\", \"nested\": {\"password\": \"real-secret\"}}".to_vec();
    assert!(
        kinds(&[
            manifest_file.clone(),
            ("samples/chunks.jsonl".into(), shadowed_password)
        ])
        .contains(&ScanFindingKind::PossibleSecret)
    );
    let shadowed_akia = concat!("note: akian text followed by AKIA", "IOSFODNN7EXAMPLE")
        .as_bytes()
        .to_vec();
    assert!(
        kinds(&[
            manifest_file.clone(),
            ("samples/chunks.jsonl".into(), shadowed_akia)
        ])
        .contains(&ScanFindingKind::PossibleSecret)
    );

    // RET-C1 / M8: Windows paths across drive letters and escaping styles.
    for win_path in [
        b"path=C:\\Users\\alice\\kb".as_slice(),
        b"path=D:\\Users\\bob\\kb".as_slice(),
        b"{\"path\":\"C:\\\\Users\\\\alice\\\\kb\"}".as_slice(),
        b"path=D:/Users/bob/kb".as_slice(),
    ] {
        assert!(
            kinds(&[
                manifest_file.clone(),
                ("samples/chunks.jsonl".into(), win_path.to_vec())
            ])
            .contains(&ScanFindingKind::LocalPath),
            "missed Windows path: {}",
            String::from_utf8_lossy(win_path)
        );
    }

    // RET-C1: CSV/delimited URLs without embedded credentials must not false-positive.
    let csv_with_url = b"'https://example.com',foo:bar@baz\n".to_vec();
    let mut csv_manifest = manifest.clone();
    csv_manifest.sample_bundle = Some(SampleBundle {
        files: vec![BundleFile {
            path: "samples/urls.csv".into(),
            sha256: bundle_file_sha256(&csv_with_url),
            bytes: csv_with_url.len() as u64,
            content: "synthetic csv".into(),
        }],
    });
    let csv_manifest_file = (
        PROJECT_MANIFEST_FILE.to_owned(),
        csv_manifest.to_canonical_json().unwrap().into_bytes(),
    );
    let (csv_report, parsed_manifest) = scan_project_artifacts_with_manifest(&[
        csv_manifest_file.clone(),
        ("samples/urls.csv".into(), csv_with_url.clone()),
    ]);
    assert!(csv_report.passed(), "{:#?}", csv_report.findings);
    assert_eq!(parsed_manifest.unwrap().unwrap(), csv_manifest);

    // Streaming reader scan matches slice scan and catches chunk-boundary secrets.
    let mut boundary_bytes = vec![b'a'; 64 * 1024 - 6];
    boundary_bytes.extend_from_slice(concat!("AKIA", "IOSFODNN7EXAMPLE").as_bytes());
    let mut boundary_manifest = manifest;
    boundary_manifest.sample_bundle = Some(SampleBundle {
        files: vec![BundleFile {
            path: "samples/large.txt".into(),
            sha256: bundle_file_sha256(&boundary_bytes),
            bytes: boundary_bytes.len() as u64,
            content: "large file".into(),
        }],
    });
    let boundary_manifest_bytes = boundary_manifest.to_canonical_json().unwrap().into_bytes();
    let files_map = BTreeMap::from([
        (PROJECT_MANIFEST_FILE.to_owned(), boundary_manifest_bytes),
        ("samples/large.txt".to_owned(), boundary_bytes),
    ]);
    let paths: Vec<String> = files_map.keys().cloned().collect();
    let (stream_report, stream_manifest) =
        scan_project_readers(&paths, |path| Ok(Cursor::new(files_map[path].as_slice()))).unwrap();
    assert_eq!(stream_manifest.unwrap().unwrap(), boundary_manifest);
    assert!(
        stream_report
            .findings
            .iter()
            .any(|f| f.kind == ScanFindingKind::PossibleSecret),
        "{:#?}",
        stream_report.findings
    );
}

#[test]
fn opening_filters_whitespace_bindings_before_calling_resolver() {
    struct CountingResolver(AtomicUsize);
    impl DatasetResolver for CountingResolver {
        fn resolve(
            &self,
            _connection_id: &ConnectionId,
            _table: &str,
            _dataset: &ProjectDataset,
        ) -> DatasetAvailability {
            self.0.fetch_add(1, Ordering::SeqCst);
            DatasetAvailability::TableMissing
        }
    }

    let manifest = manifest();
    let resolver = CountingResolver(AtomicUsize::new(0));
    let report = open_project(
        &manifest,
        &ProjectBindings {
            environment: Some("staging".into()),
            values: BTreeMap::from([
                ("kb".into(), "   ".into()),
                ("chunk_table".into(), " \t ".into()),
            ]),
        },
        &resolver,
    )
    .unwrap();
    assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
    assert!(
        report
            .missing
            .contains(&MissingDependency::UnboundParameter {
                parameter: "kb".into()
            })
    );
    assert!(
        report
            .missing
            .contains(&MissingDependency::UnboundParameter {
                parameter: "chunk_table".into()
            })
    );
}
