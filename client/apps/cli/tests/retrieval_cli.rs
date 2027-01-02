mod own_audit_folder;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use sqlly_retrieval::{
    DatasetId, DatasetRef, DatasetSelector, EvaluationSuite, JudgedQuery, Judgment, QueryId,
    RecordId, RegressionAssertion, ReplayBundle, RequiredDocument, ResolvedDataset, RunId,
    RunProvenance, SearchHit, SearchInput, SearchIntent, SearchOutcome, SearchRun, SuiteId,
};

fn run(hits: Vec<SearchHit>) -> SearchRun {
    let dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(1),
    );
    SearchRun::new(
        RunId::from("candidate"),
        QueryId::from("query"),
        SearchIntent::full_text(dataset, "error code", 2),
        ResolvedDataset::new(DatasetId::from("dataset"), 1),
        RunProvenance::FixtureDeclared {
            fixture_id: "cli-process-test".into(),
        },
        None,
        SearchOutcome::succeeded(hits),
        Vec::new(),
    )
    .unwrap()
}

fn bundle(hits: Vec<SearchHit>) -> ReplayBundle {
    let mut query = JudgedQuery::new(
        QueryId::from("query"),
        DatasetId::from("dataset"),
        SearchInput::Text("error code".into()),
        2,
    );
    query
        .judgments
        .insert(RecordId::from("A"), Judgment::fixture_declared(1));
    query
        .judgments
        .insert(RecordId::from("B"), Judgment::fixture_declared(0));
    query.required.push(RequiredDocument {
        record_id: RecordId::from("A"),
        top_k: 2,
    });
    let mut suite = EvaluationSuite::new(
        SuiteId::from("cli-process-suite"),
        "CLI process replay",
        vec![query],
    );
    suite.assertions.push(RegressionAssertion::NoErrors);
    ReplayBundle::new(
        suite,
        BTreeMap::from([(QueryId::from("query"), run(hits))]),
        BTreeMap::new(),
    )
    .unwrap()
}

fn write_bundle(directory: &Path, bundle: &ReplayBundle) -> std::path::PathBuf {
    let path = directory.join("suite.json");
    std::fs::write(&path, bundle.to_json_pretty().unwrap()).unwrap();
    path
}

#[test]
fn replay_command_emits_evaluation_json() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = bundle(vec![SearchHit::unranked_score(RecordId::from("A"))]);
    let path = write_bundle(temp.path(), &bundle);
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "replay"])
        .arg(&path)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suite_id"], "cli-process-suite");
}

#[test]
fn replay_command_writes_junit_and_fails_the_gate() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = bundle(vec![SearchHit::unranked_score(RecordId::from("B"))]);
    let path = write_bundle(temp.path(), &bundle);
    let report_path = temp.path().join("report.xml");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "replay"])
        .arg(&path)
        .args(["--format", "junit", "--output"])
        .arg(&report_path)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let report = std::fs::read_to_string(&report_path)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(report.contains("failures=\"1\" errors=\"0\""), "{report}");
    assert!(report.contains("<failure"), "{report}");
}

fn project_dir(bundle: ReplayBundle) -> tempfile::TempDir {
    use sqlly_retrieval::project::{
        ParameterKind, ProjectDataset, ProjectManifest, ProjectParameter, ProjectSuite,
    };
    let temp = tempfile::tempdir().unwrap();
    let mut manifest = ProjectManifest::new("cli-project".into(), "CLI project");
    manifest.parameters.insert(
        "kb".into(),
        ProjectParameter {
            description: "local connection".into(),
            kind: ParameterKind::Connection,
        },
    );
    manifest.datasets.insert(
        "kb".into(),
        ProjectDataset {
            dataset_id: DatasetId::from("dataset"),
            connection: "kb".into(),
            table: "chunks".into(),
            namespace: None,
            branch: None,
            pin: DatasetSelector::Version(1),
            schema_fingerprint: None,
            format_version: None,
        },
    );
    manifest.suites.insert(
        "gate".into(),
        ProjectSuite {
            dataset: "kb".into(),
            suite: bundle.suite.clone(),
            replay: Some(bundle),
        },
    );
    std::fs::write(
        temp.path().join(sqlly_retrieval::PROJECT_MANIFEST_FILE),
        manifest.to_canonical_json().unwrap(),
    )
    .unwrap();
    temp
}

fn validate(directory: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "project-validate"])
        .arg(directory)
        .output()
        .unwrap()
}

#[test]
fn project_validate_replays_stored_suites_and_scans_artifacts() {
    let passing = project_dir(bundle(vec![SearchHit::unranked_score(RecordId::from("A"))]));
    let output = validate(passing.path());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suites"]["gate"]["gate_passed"], true);
    assert_eq!(report["bind_at_open"][0]["name"], "kb");

    let failing = project_dir(bundle(vec![SearchHit::unranked_score(RecordId::from("B"))]));
    assert_eq!(validate(failing.path()).status.code(), Some(4));

    std::fs::write(passing.path().join("dump.csv"), "id,secret\n1,2\n").unwrap();
    let output = validate(passing.path());
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["artifact_scan"]["findings"][0]["kind"],
        "undeclared_file"
    );
}

#[test]
fn trace_inspect_names_the_stage_that_dropped_the_answer_chunk() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/lance-studio/traces/context-budget-drop.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "trace-inspect"])
        .arg(&fixture)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let first = &report["traces"][0];
    assert_eq!(first["repro"]["failing_stage"], "context");
    assert_eq!(first["analysis"]["stages"]["context"]["state"], "recorded");
}

#[test]
fn import_qrels_merges_trec_judgments_into_a_replay_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = bundle(vec![SearchHit::unranked_score(RecordId::from("A"))]);
    let path = write_bundle(temp.path(), &bundle);
    let qrels = temp.path().join("judged.qrels");
    std::fs::write(&qrels, "# judged\nquery 0 C 3\n").unwrap();
    let merged = temp.path().join("merged.json");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "import-qrels", "--format", "trec"])
        .arg(&qrels)
        .arg("--into")
        .arg(&path)
        .arg("--output")
        .arg(&merged)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let merged = ReplayBundle::from_json(&std::fs::read_to_string(&merged).unwrap()).unwrap();
    assert_eq!(
        merged.suite.queries[0].judgments[&RecordId::from("C")].grade,
        3
    );
    // The input bundle is untouched.
    assert_eq!(
        ReplayBundle::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap(),
        bundle
    );

    // Replacing an existing judgment is refused with a nonzero exit.
    std::fs::write(&qrels, "query 0 A 0\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "import-qrels", "--format", "trec"])
        .arg(&qrels)
        .arg("--into")
        .arg(&path)
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// What Search Lab's "Export replay" writes for a finished run (the same
/// `ExperimentResult::replay_bundle` call) is a bundle `retrieval replay`
/// evaluates in CI, including a lab whose candidate searched another
/// dataset version.
#[test]
fn search_lab_replay_export_replays_in_the_cli() {
    use sqlly_retrieval::lab::{
        ExecutionPolicy, ExperimentLane, ExperimentSpec, LabRunRequest, LabRunner,
        execute_experiment,
    };

    struct Fixture;
    impl LabRunner for Fixture {
        fn run(&mut self, request: LabRunRequest<'_>) -> sqlly_retrieval::Result<SearchRun> {
            let hits = match request.lane_id {
                "baseline" => vec![SearchHit::new(RecordId::from("A"), Some(2.0))],
                _ => vec![
                    SearchHit::new(RecordId::from("B"), Some(2.0)),
                    SearchHit::new(RecordId::from("A"), Some(1.0)),
                ],
            };
            SearchRun::new(
                RunId::from(format!("{}:{}", request.lane_id, request.query.id)),
                request.query.id.clone(),
                request.config.clone(),
                request.resolved_dataset.clone(),
                RunProvenance::FixtureDeclared {
                    fixture_id: "search-lab-export".into(),
                },
                None,
                SearchOutcome::succeeded(hits),
                Vec::new(),
            )
        }
    }

    let mut query = JudgedQuery::new(
        QueryId::from("q-refund"),
        DatasetId::from("dataset"),
        SearchInput::Text("refund policy".into()),
        2,
    );
    query
        .judgments
        .insert(RecordId::from("A"), Judgment::human(3));
    let suite = EvaluationSuite::new(SuiteId::from("lab-suite"), "Search Lab", vec![query]);
    let dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(7),
    );
    let mut template = SearchIntent::full_text(dataset, "refund policy", 2);
    template.fts_fields = vec!["body".into()];
    let lane = |id: &str| {
        ExperimentLane::for_suite(id, template.clone(), &suite, ExecutionPolicy::fixture())
    };
    let spec = ExperimentSpec::new(
        "release check",
        ResolvedDataset::new(DatasetId::from("dataset"), 7),
        suite.clone(),
        vec![
            lane("baseline"),
            lane("candidate-1")
                .with_resolved_dataset(Some(ResolvedDataset::new(DatasetId::from("dataset"), 5))),
        ],
        "baseline",
    )
    .unwrap();
    let result = execute_experiment(&spec, &mut Fixture).unwrap();
    let bundle = result.replay_bundle("candidate-1").unwrap();

    let temp = tempfile::tempdir().unwrap();
    let path = write_bundle(temp.path(), &bundle);
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "replay"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suite_id"], "lab-suite");
    assert_eq!(
        report["per_query"]["q-refund"]["status"], "succeeded",
        "{report}"
    );
}

#[test]
fn import_qrels_supports_atomic_in_place_overwrite_and_json_errors() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = bundle(vec![SearchHit::unranked_score(RecordId::from("A"))]);
    let path = write_bundle(temp.path(), &bundle);
    let qrels = temp.path().join("judged.qrels");
    std::fs::write(&qrels, "query 0 C 2\n").unwrap();

    // Reading and writing the exact same path succeeds atomically.
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["retrieval", "import-qrels", "--format", "trec"])
        .arg(&qrels)
        .arg("--into")
        .arg(&path)
        .arg("--output")
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let merged = ReplayBundle::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        merged.suite.queries[0].judgments[&RecordId::from("C")].grade,
        2
    );

    // Passing --json on a retrieval error emits a JSON error envelope on stdout.
    let missing = temp.path().join("does-not-exist.json");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "replay"])
        .arg(&missing)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("does-not-exist.json"),
        "{envelope}"
    );
}

#[test]
fn retrieval_commands_honor_global_json_envelope_on_success_gate_failure_and_usage_error() {
    let temp = tempfile::tempdir().unwrap();
    let passing = bundle(vec![SearchHit::unranked_score(RecordId::from("A"))]);
    let passing_path = write_bundle(temp.path(), &passing);

    // --json on passing replay wraps the evaluation in the standard envelope.
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "replay"])
        .arg(&passing_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], true, "{envelope}");
    assert_eq!(
        envelope["data"]["suite_id"], "cli-process-suite",
        "{envelope}"
    );
    assert!(envelope.get("error").is_none(), "{envelope}");

    // --json on failing gate preserves exit code 4 and reports ok: false with data + error.
    let failing = bundle(vec![SearchHit::unranked_score(RecordId::from("B"))]);
    let failing_path = temp.path().join("failing.json");
    std::fs::write(&failing_path, failing.to_json_pretty().unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "replay"])
        .arg(&failing_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["error"]["code"], "gate_failed", "{envelope}");
    assert_eq!(
        envelope["data"]["suite_id"], "cli-process-suite",
        "{envelope}"
    );

    // --json combined with --format junit is rejected as a usage error (exit 2).
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "replay", "--format", "junit"])
        .arg(&passing_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");

    // --json with --output writes the raw report to the file and emits an envelope on stdout.
    let out_file = temp.path().join("out.json");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "replay"])
        .arg(&passing_path)
        .arg("--output")
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], true, "{envelope}");
    assert_eq!(
        envelope["data"]["output"].as_str().map(Path::new),
        Some(out_file.as_path()),
        "{envelope}"
    );
    let written: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&out_file)
            .unwrap()
            .replace("\r\n", "\n"),
    )
    .unwrap();
    assert_eq!(written["suite_id"], "cli-process-suite");
}

#[test]
fn trace_inspect_and_import_qrels_reject_non_regular_files() {
    let temp = tempfile::tempdir().unwrap();

    // Passing a directory to trace-inspect fails cleanly with an IO error envelope.
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "trace-inspect"])
        .arg(temp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["error"]["code"], "io", "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("not a regular file"),
        "{envelope}"
    );

    // Passing a directory to import-qrels also fails cleanly before streaming.
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["--json", "retrieval", "import-qrels", "--format", "trec"])
        .arg(temp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["error"]["code"], "io", "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("not a regular file"),
        "{envelope}"
    );
}
