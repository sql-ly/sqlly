use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use sqlly_core::connection::{AuthenticationType, ConnectionProfile};
use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

use super::host::HostExit;
use super::service::redact;
use super::*;

const PASSWORD: &str = "hunter2-Secret";

/// Answers with fixed lines and remembers what it was asked.
#[derive(Default)]
struct FakeHost {
    lines: Vec<String>,
    exit: HostExit,
    requests: Mutex<Vec<Value>>,
    graces: Mutex<Vec<Duration>>,
}

impl FakeHost {
    fn answering(events: &[Value]) -> Arc<Self> {
        Arc::new(Self {
            lines: events.iter().map(Value::to_string).collect(),
            ..Self::default()
        })
    }

    fn request(&self) -> Value {
        let requests = self.requests.lock().expect("lock");
        assert_eq!(requests.len(), 1);
        requests[0].clone()
    }
}

#[async_trait]
impl DacHost for FakeHost {
    async fn run(
        &self,
        request: &str,
        _cancel: &CancelFlag,
        grace: Duration,
        on_line: &mut (dyn FnMut(String) + Send),
    ) -> Result<HostExit, DacpacError> {
        self.requests
            .lock()
            .expect("lock")
            .push(serde_json::from_str(request).expect("one JSON request"));
        self.graces.lock().expect("lock").push(grace);
        self.lines.iter().cloned().for_each(on_line);
        Ok(self.exit.clone())
    }
}

fn service(host: &Arc<FakeHost>) -> DacpacService {
    DacpacService::with_host(host.clone())
}

fn profile() -> ConnectionProfile {
    ConnectionProfile::sql_login(
        "test",
        "db.example.com",
        "app",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: PASSWORD.into(),
        },
    )
}

fn shop(profile: &ConnectionProfile) -> DatabaseRef<'_> {
    DatabaseRef {
        profile,
        database: "Shop",
    }
}

struct Files {
    folder: tempfile::TempDir,
}

impl Files {
    fn new() -> Self {
        Self {
            folder: tempfile::tempdir().expect("tempdir"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// The fake host never opens it; it only has to exist.
    fn package(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, "x").expect("write");
        path
    }
}

fn plan_json(risks: Value) -> Value {
    json!({
        "script": "PRINT 1",
        "operations": [{"action": "Alter", "type": "Table", "name": "[dbo].[A]"}],
        "risks": risks,
        "fingerprint": "abc",
        "runsCustomScripts": false,
    })
}

fn plan(risks: Value) -> PlanResult {
    serde_json::from_value(plan_json(risks)).expect("plan")
}

fn data_loss() -> Value {
    json!([{"kind": "data_loss", "type": "Table", "name": "[dbo].[Old]"}])
}

fn result(value: Value) -> Value {
    json!({"event": "result", "result": value})
}

fn error(kind: &str, message: &str) -> Value {
    json!({"event": "error", "kind": kind, "message": message, "details": [], "changesStarted": false})
}

fn ignore() -> impl FnMut(DacpacProgress) + Send {
    |_| {}
}

fn no_cancel() -> CancelFlag {
    CancelFlag::default()
}

#[tokio::test]
async fn inspect_reads_the_package_description() {
    let files = Files::new();
    let host = FakeHost::answering(&[result(json!({
        "name": "Shop", "version": "2.1.0.0", "targetPlatform": "SQL Server 2022",
        "sizeBytes": 12, "checksumVerified": true, "containsTableData": false,
        "hasPreDeployScript": true, "hasPostDeployScript": false, "variables": ["Env"],
        "objects": [{"type": "Table", "name": "[dbo].[A]"}],
    }))]);
    let info = service(&host)
        .inspect(&files.package("a.dacpac"), &no_cancel())
        .await
        .expect("inspects");
    assert_eq!(info.version, "2.1.0.0");
    assert_eq!(info.variables, ["Env"]);
    assert_eq!(info.objects[0].object_type, "Table");
    assert!(info.has_pre_deploy_script);
    assert_eq!(host.request()["operation"], "inspect");
}

#[tokio::test]
async fn a_missing_package_never_starts_the_helper() {
    let files = Files::new();
    let host = FakeHost::answering(&[]);
    let error = service(&host)
        .inspect(&files.path("none.dacpac"), &no_cancel())
        .await
        .expect_err("missing");
    assert_eq!(error.kind, DacpacErrorKind::FileNotFound);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn extract_sends_the_saved_connection_and_the_options() {
    let files = Files::new();
    let output = files.path("shop.dacpac");
    let host = FakeHost::answering(&[result(json!({
        "output": output,
        "package": {
            "name": "Shop", "version": "1.0.0.0", "targetPlatform": "SQL Server 2022",
            "sizeBytes": 1, "checksumVerified": true, "containsTableData": false,
            "hasPreDeployScript": false, "hasPostDeployScript": false,
            "variables": [], "objects": [],
        },
    }))]);
    let mut profile = profile();
    profile.trust_server_certificate = true;
    let done = service(&host)
        .extract(
            shop(&profile),
            &ExtractOptions::to_file(output.clone()),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("extracts");
    assert_eq!(done.output, output);

    let request = host.request();
    let database = &request["database"];
    assert_eq!(database["host"], "db.example.com");
    assert_eq!(database["database"], "Shop");
    assert_eq!(database["user"], "app");
    assert_eq!(database["password"], PASSWORD);
    assert_eq!(database["encrypt"], true);
    assert_eq!(database["trustServerCertificate"], true);
    assert!(database.get("hostNameInCertificate").is_none());
    assert!(database.get("accessToken").is_none());
    let extract = &request["extract"];
    assert_eq!(extract["overwrite"], false);
    assert_eq!(extract["ignorePermissions"], true);
    let working = PathBuf::from(extract["workingFile"].as_str().expect("path"));
    assert_eq!(working.parent(), output.parent());
    assert_ne!(working, output);
    // No rows unless asked.
    assert_eq!(extract["allTableData"], false);
    assert_eq!(extract["tables"], json!([]));
}

#[tokio::test]
async fn strict_encryption_is_sent_and_never_trusts_the_certificate() {
    for strict in [false, true] {
        let files = Files::new();
        let host = FakeHost::answering(&[result(json!({}))]);
        let mut profile = profile();
        profile.encrypt = true;
        profile.trust_server_certificate = true;
        profile.tls_direct = strict;
        // Only the request matters here.
        let _ = service(&host)
            .extract(
                shop(&profile),
                &ExtractOptions::to_file(files.path("shop.dacpac")),
                &no_cancel(),
                &mut ignore(),
            )
            .await;
        let request = host.request();
        assert_eq!(request["database"]["strict"], strict);
        assert_eq!(request["database"]["trustServerCertificate"], !strict);
    }
}

#[tokio::test]
async fn extract_sends_the_tables_whose_rows_it_keeps() {
    let files = Files::new();
    let output = files.path("shop.dacpac");
    let answer = || {
        result(json!({
            "output": output,
            "package": {
                "name": "Shop", "version": "1.0.0.0", "targetPlatform": "SQL Server 2022",
                "sizeBytes": 1, "checksumVerified": true, "containsTableData": true,
                "hasPreDeployScript": false, "hasPostDeployScript": false,
                "variables": [], "objects": [],
            },
        }))
    };
    let profile = profile();
    for (rows, all, tables) in [
        (
            TableRows::Only(vec![" [dbo].[Codes] ".into(), " ".into()]),
            false,
            json!(["[dbo].[Codes]"]),
        ),
        (TableRows::All, true, json!([])),
    ] {
        let host = FakeHost::answering(&[answer()]);
        let mut options = ExtractOptions::to_file(output.clone());
        options.table_rows = rows;
        service(&host)
            .extract(shop(&profile), &options, &no_cancel(), &mut ignore())
            .await
            .expect("extracts");
        let request = host.request();
        assert_eq!(request["extract"]["allTableData"], all);
        assert_eq!(request["extract"]["tables"], tables);
    }
}

#[tokio::test]
async fn extract_refuses_to_replace_a_file_unasked() {
    let files = Files::new();
    let output = files.package("shop.dacpac");
    let host = FakeHost::answering(&[]);
    let profile = profile();
    let error = service(&host)
        .extract(
            shop(&profile),
            &ExtractOptions::to_file(output),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("exists");
    assert_eq!(error.kind, DacpacErrorKind::OutputExists);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn extract_checks_the_destination_and_version_first() {
    let files = Files::new();
    let profile = profile();
    let host = FakeHost::answering(&[]);
    let attempt = async |change: &dyn Fn(&mut ExtractOptions)| {
        let mut options = ExtractOptions::to_file(files.path("a.dacpac"));
        change(&mut options);
        service(&host)
            .extract(shop(&profile), &options, &no_cancel(), &mut ignore())
            .await
            .expect_err("refused")
            .kind
    };
    assert_eq!(
        attempt(&|o| o.output = files.path("a.zip")).await,
        DacpacErrorKind::InvalidRequest
    );
    assert_eq!(
        attempt(&|o| o.output = files.path("no/such/a.dacpac")).await,
        DacpacErrorKind::Io
    );
    for version in ["", "1", "1.x", "1.2.3.4.5", "1.-2"] {
        assert_eq!(
            attempt(&|o| o.application_version = version.into()).await,
            DacpacErrorKind::InvalidRequest,
            "{version}"
        );
    }
    assert!(host.requests.lock().expect("lock").is_empty());
}

/// A killed helper cannot clean up after itself.
#[tokio::test]
async fn a_killed_extract_leaves_no_partial_file() {
    struct Killed;
    #[async_trait]
    impl DacHost for Killed {
        async fn run(
            &self,
            request: &str,
            _cancel: &CancelFlag,
            _grace: Duration,
            _on_line: &mut (dyn FnMut(String) + Send),
        ) -> Result<HostExit, DacpacError> {
            let request: Value = serde_json::from_str(request).expect("JSON");
            let working = request["extract"]["workingFile"].as_str().expect("path");
            std::fs::write(working, "half").expect("write");
            Ok(HostExit {
                killed: true,
                ..HostExit::default()
            })
        }
    }
    let files = Files::new();
    let profile = profile();
    let error = DacpacService::with_host(Arc::new(Killed))
        .extract(
            shop(&profile),
            &ExtractOptions::to_file(files.path("a.dacpac")),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("killed");
    assert!(error.is_cancelled());
    assert!(!error.changes_started);
    assert_eq!(
        std::fs::read_dir(files.folder.path())
            .expect("list")
            .count(),
        0
    );
}

#[tokio::test]
async fn compare_reads_differences_from_a_database_and_a_package() {
    let files = Files::new();
    let answer = result(json!({"equal": false, "differences": [{
        "key": "Delete|Table|[dbo].[Old]",
        "action": "delete", "type": "Table", "name": "[dbo].[Old]",
        "targetScript": "CREATE TABLE ...",
        "details": [{"action": "delete", "type": "Column", "name": "[dbo].[Old].[Id]"}],
    }]}));
    let source = files.package("a.dacpac");
    let other = files.package("b.dacpac");
    let profile = profile();

    let host = FakeHost::answering(std::slice::from_ref(&answer));
    let found = service(&host)
        .compare(
            &source,
            ComparisonTarget::Database(shop(&profile)),
            &DeployOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("compares");
    assert_eq!(found.differences[0].action, DifferenceAction::Delete);
    assert_eq!(found.differences[0].source_script, None);
    assert_eq!(found.differences[0].details.len(), 1);
    assert!(host.request().get("targetPackage").is_none());

    let host = FakeHost::answering(&[answer]);
    service(&host)
        .compare(
            &source,
            ComparisonTarget::Package(&other),
            &DeployOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("compares");
    let request = host.request();
    assert_eq!(request["targetPackage"], json!(other));
    assert!(request.get("database").is_none());
}

#[tokio::test]
async fn plan_sends_cautious_defaults_and_reads_the_risks() {
    let files = Files::new();
    let host = FakeHost::answering(&[result(plan_json(data_loss()))]);
    let profile = profile();
    let plan = service(&host)
        .plan(
            &files.package("a.dacpac"),
            shop(&profile),
            TargetMode::UpdateExisting,
            &DeployOptions::default(),
            None,
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("plans");
    assert!(plan.is_destructive());
    assert_eq!(plan.destructive_risks().count(), 1);
    let request = host.request();
    assert_eq!(request["createDatabase"], false);
    assert_eq!(request["deploy"]["blockOnPossibleDataLoss"], true);
    assert_eq!(request["deploy"]["dropObjectsNotInSource"], false);
    assert_eq!(request["deploy"]["includeTransactionalScripts"], true);
}

#[test]
fn rebuilds_and_warnings_alone_are_not_destructive() {
    assert!(
        !plan(json!([
            {"kind": "rebuild", "type": "Table", "name": "[dbo].[A]"},
            {"kind": "warning", "type": "", "name": "", "detail": "x"},
        ]))
        .is_destructive()
    );
    assert!(plan(json!([{"kind": "drop", "type": "View", "name": "v"}])).is_destructive());
}

async fn publish(
    host: &Arc<FakeHost>,
    mode: TargetMode,
    reviewed: Option<&PlanResult>,
    destructive_confirmed: bool,
) -> Result<PublishResult, DacpacError> {
    let files = Files::new();
    let profile = profile();
    service(host)
        .publish(
            PublishRequest {
                package: &files.package("a.dacpac"),
                target: shop(&profile),
                mode,
                options: &DeployOptions::default(),
                excluded: None,
                reviewed,
                destructive_confirmed,
            },
            &no_cancel(),
            &mut ignore(),
        )
        .await
}

#[tokio::test]
async fn an_existing_database_is_never_changed_without_a_reviewed_plan() {
    let host = FakeHost::answering(&[]);
    let error = publish(&host, TargetMode::UpdateExisting, None, true)
        .await
        .expect_err("no plan");
    assert_eq!(error.kind, DacpacErrorKind::PlanChanged);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_destructive_plan_is_never_run_unconfirmed() {
    let host = FakeHost::answering(&[]);
    let error = publish(
        &host,
        TargetMode::UpdateExisting,
        Some(&plan(data_loss())),
        false,
    )
    .await
    .expect_err("unconfirmed");
    assert_eq!(error.kind, DacpacErrorKind::DestructiveNotConfirmed);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_confirmed_publish_carries_the_reviewed_fingerprint() {
    let answer = result(json!({"createdDatabase": false, "plan": plan_json(data_loss())}));
    let host = FakeHost::answering(&[answer]);
    publish(
        &host,
        TargetMode::UpdateExisting,
        Some(&plan(data_loss())),
        true,
    )
    .await
    .expect("publishes");
    let request = host.request();
    assert_eq!(request["reviewedFingerprint"], "abc");
    assert_eq!(request["allowDestructive"], true);
    assert_eq!(request["createDatabase"], false);
    // Rolling back a transaction takes longer than stopping a read.
    assert!(host.graces.lock().expect("lock")[0] >= Duration::from_secs(60));
}

#[tokio::test]
async fn a_new_database_needs_no_reviewed_plan() {
    let answer = result(json!({"createdDatabase": true, "plan": plan_json(json!([]))}));
    let host = FakeHost::answering(&[answer]);
    let done = publish(&host, TargetMode::CreateNew, None, false)
        .await
        .expect("publishes");
    assert!(done.created_database);
    assert_eq!(host.request()["createDatabase"], true);
}

#[tokio::test]
async fn a_publish_that_dies_says_the_target_may_have_changed() {
    let host = Arc::new(FakeHost {
        exit: HostExit {
            stderr: format!("Unhandled exception with {PASSWORD}\n at X"),
            killed: false,
        },
        ..FakeHost::default()
    });
    let error = publish(&host, TargetMode::CreateNew, None, false)
        .await
        .expect_err("crashed");
    assert_eq!(error.kind, DacpacErrorKind::ComponentFailed);
    assert!(error.changes_started);
    assert!(!error.to_string().contains(PASSWORD));
}

#[tokio::test]
async fn a_dotnet_that_cannot_start_says_why() {
    let host = Arc::new(FakeHost {
        exit: HostExit {
            stderr: "Process terminated.\nCouldn't find a valid ICU package.\n   at X".into(),
            killed: false,
        },
        ..FakeHost::default()
    });
    let error = publish(&host, TargetMode::CreateNew, None, false)
        .await
        .expect_err("crashed");
    assert!(error.to_string().contains("valid ICU package"), "{error}");
}

#[tokio::test]
async fn secrets_are_removed_from_everything_shown() {
    let files = Files::new();
    let host = FakeHost::answering(&[
        json!({"event": "progress", "status": "running", "message": format!("p {PASSWORD}")}),
        json!({"event": "message", "severity": "warning", "text": format!("m {PASSWORD}")}),
        json!({"event": "error", "kind": "login", "message": format!("e {PASSWORD}"),
               "details": [format!("d {PASSWORD}")], "changesStarted": false}),
    ]);
    let profile = profile();
    let mut seen = Vec::new();
    let error = service(&host)
        .plan(
            &files.package("a.dacpac"),
            shop(&profile),
            TargetMode::UpdateExisting,
            &DeployOptions::default(),
            None,
            &no_cancel(),
            &mut |step| seen.push(format!("{step:?}")),
        )
        .await
        .expect_err("login");
    assert_eq!(error.kind, DacpacErrorKind::Login);
    assert_eq!(seen.len(), 2);
    let everything = format!("{seen:?} {error:?} {error}");
    assert!(!everything.contains(PASSWORD), "{everything}");
    assert!(everything.contains("••••"));
}

#[test]
fn redaction_hides_the_longer_secret_first() {
    let secrets = ["abc".to_string(), "abcdef".to_string()];
    assert_eq!(redact("x abcdef y abc", &secrets), "x •••• y ••••");
}

#[tokio::test]
async fn every_reported_kind_has_words_for_the_user() {
    let files = Files::new();
    let package = files.package("a.dacpac");
    for kind in [
        "invalid_request",
        "file_not_found",
        "invalid_package",
        "output_exists",
        "io",
        "connection",
        "login",
        "permission",
        "database_not_found",
        "database_exists",
        "table_not_found",
        "incompatible_objects",
        "incompatible_platform",
        "data_loss_blocked",
        "plan_changed",
        "destructive_not_confirmed",
        "cancelled",
        "failed",
    ] {
        let host = FakeHost::answering(&[error(kind, "server said so")]);
        let error = service(&host)
            .inspect(&package, &no_cancel())
            .await
            .expect_err(kind);
        assert_ne!(error.kind, DacpacErrorKind::ComponentFailed, "{kind}");
        assert!(!error.message.fallback().is_empty(), "{kind}");
    }
}

#[tokio::test]
async fn unreadable_output_is_a_component_failure() {
    let files = Files::new();
    let host = Arc::new(FakeHost {
        lines: vec!["Segmentation fault".into()],
        ..FakeHost::default()
    });
    let error = service(&host)
        .inspect(&files.package("a.dacpac"), &no_cancel())
        .await
        .expect_err("garbage");
    assert_eq!(error.kind, DacpacErrorKind::ComponentFailed);
}

#[tokio::test]
async fn cancelled_before_it_starts_means_it_never_starts() {
    let files = Files::new();
    let host = FakeHost::answering(&[]);
    let cancel = CancelFlag::new(AtomicBool::new(false));
    cancel.store(true, Ordering::Relaxed);
    let error = service(&host)
        .inspect(&files.package("a.dacpac"), &cancel)
        .await
        .expect_err("cancelled");
    assert!(error.is_cancelled());
    assert!(host.requests.lock().expect("lock").is_empty());
}

async fn connection_error(profile: &ConnectionProfile) -> DacpacErrorKind {
    let files = Files::new();
    let host = FakeHost::answering(&[]);
    let error = service(&host)
        .compare(
            &files.package("a.dacpac"),
            ComparisonTarget::Database(shop(profile)),
            &DeployOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("refused");
    assert!(host.requests.lock().expect("lock").is_empty());
    error.kind
}

#[tokio::test]
async fn connections_that_cannot_work_are_refused_up_front() {
    let mut postgres = profile();
    postgres.database_type = DatabaseType::Postgres;
    assert_eq!(
        connection_error(&postgres).await,
        DacpacErrorKind::UnsupportedConnection
    );
    let mut integrated = profile();
    integrated.authentication = AuthenticationType::Integrated;
    assert_eq!(
        connection_error(&integrated).await,
        DacpacErrorKind::UnsupportedConnection
    );
    let mut entra = profile();
    entra.authentication = AuthenticationType::EntraBrowser;
    assert_eq!(connection_error(&entra).await, DacpacErrorKind::Login);
}

#[tokio::test]
async fn an_entra_sign_in_sends_the_token_and_no_password() {
    let files = Files::new();
    let host = FakeHost::answering(&[result(json!({"equal": true, "differences": []}))]);
    let mut profile = profile();
    profile.authentication = AuthenticationType::EntraBrowser;
    profile.runtime_entra_access_token = Some("token-1".into());
    service(&host)
        .compare(
            &files.package("a.dacpac"),
            ComparisonTarget::Database(shop(&profile)),
            &DeployOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("compares");
    let database = host.request()["database"].clone();
    assert_eq!(database["accessToken"], "token-1");
    assert!(database.get("password").is_none());
    assert!(database.get("user").is_none());
}

#[test]
fn database_names_are_checked() {
    for good in ["Shop", "My Shop 2", "ventas_ñ", "a-b.c"] {
        assert!(validate_database_name(good).is_ok(), "{good}");
    }
    let long = "x".repeat(129);
    for bad in ["", "  ", "a]b", "a'b", "$(x)", "a\nb", "a/b", long.as_str()] {
        assert!(validate_database_name(bad).is_err(), "{bad}");
    }
}

/// The helper and the app must agree on the version and the event names.
#[test]
fn the_protocol_version_matches_the_helper_source() {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/dacfx-host/src/Protocol.cs");
    let source = std::fs::read_to_string(source).expect("helper source");
    assert!(source.contains(&format!("const int Version = {};", protocol::VERSION)));
}

// ---- Chosen changes ----

#[tokio::test]
async fn a_plan_for_chosen_changes_sends_the_left_out_keys() {
    let files = Files::new();
    let mut answer = plan_json(json!([]));
    answer["partial"] = json!(true);
    answer["conflicts"] =
        json!([{"key": "Delete|Table|[dbo].[A]", "neededBy": ["Add|View|[dbo].[V]"]}]);
    answer["script"] = json!("");
    let host = FakeHost::answering(&[result(answer)]);
    let profile = profile();
    let excluded = vec!["Delete|Table|[dbo].[A]".to_string()];
    let plan = service(&host)
        .plan(
            &files.package("a.dacpac"),
            shop(&profile),
            TargetMode::UpdateExisting,
            &DeployOptions::default(),
            Some(&excluded),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("plans");
    assert!(plan.partial && plan.is_blocked());
    assert_eq!(plan.conflicts[0].needed_by, ["Add|View|[dbo].[V]"]);
    assert_eq!(host.request()["excluded"], json!(excluded));
}

#[tokio::test]
async fn a_whole_plan_sends_no_selection() {
    let files = Files::new();
    let host = FakeHost::answering(&[result(plan_json(json!([])))]);
    let profile = profile();
    service(&host)
        .plan(
            &files.package("a.dacpac"),
            shop(&profile),
            TargetMode::UpdateExisting,
            &DeployOptions::default(),
            None,
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("plans");
    assert!(host.request().get("excluded").is_none());
}

#[tokio::test]
async fn a_new_database_cannot_have_chosen_changes() {
    let files = Files::new();
    let host = FakeHost::answering(&[]);
    let profile = profile();
    let error = service(&host)
        .plan(
            &files.package("a.dacpac"),
            shop(&profile),
            TargetMode::CreateNew,
            &DeployOptions::default(),
            Some(&[]),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("refused");
    assert_eq!(error.kind, DacpacErrorKind::InvalidRequest);
    assert!(host.requests.lock().expect("lock").is_empty());
}

async fn publish_chosen(
    host: &Arc<FakeHost>,
    reviewed: &PlanResult,
    excluded: Option<&[String]>,
) -> Result<PublishResult, DacpacError> {
    let files = Files::new();
    let profile = profile();
    service(host)
        .publish(
            PublishRequest {
                package: &files.package("a.dacpac"),
                target: shop(&profile),
                mode: TargetMode::UpdateExisting,
                options: &DeployOptions::default(),
                excluded,
                reviewed: Some(reviewed),
                destructive_confirmed: false,
            },
            &no_cancel(),
            &mut ignore(),
        )
        .await
}

#[tokio::test]
async fn a_publish_must_match_how_its_plan_was_made() {
    let excluded = vec!["Add|View|[dbo].[V]".to_string()];
    let mut chosen = plan(json!([]));
    chosen.partial = true;
    let whole = plan(json!([]));
    // A whole plan published as chosen changes, and the other way round.
    for (reviewed, excluded) in [(&whole, Some(excluded.as_slice())), (&chosen, None)] {
        let host = FakeHost::answering(&[]);
        let error = publish_chosen(&host, reviewed, excluded)
            .await
            .expect_err("mismatch");
        assert_eq!(error.kind, DacpacErrorKind::PlanChanged);
        assert!(host.requests.lock().expect("lock").is_empty());
    }
    // A plan with conflicts has no script to publish.
    let mut blocked = chosen.clone();
    blocked.conflicts = vec![SelectionConflict {
        key: "x".into(),
        needed_by: vec!["y".into()],
    }];
    let host = FakeHost::answering(&[]);
    assert_eq!(
        publish_chosen(&host, &blocked, Some(&excluded))
            .await
            .expect_err("blocked")
            .kind,
        DacpacErrorKind::PlanChanged
    );

    let answer = result(json!({"createdDatabase": false, "plan": plan_json(json!([]))}));
    let host = FakeHost::answering(&[answer]);
    publish_chosen(&host, &chosen, Some(&excluded))
        .await
        .expect("publishes");
    assert_eq!(host.request()["excluded"], json!(excluded));
}

#[test]
fn differences_carry_their_key() {
    let difference: Difference = serde_json::from_value(json!({
        "key": "Change|Table|[dbo].[T]",
        "action": "change",
        "type": "Table",
        "name": "[dbo].[T]",
        "details": [],
    }))
    .expect("difference");
    assert_eq!(difference.key, "Change|Table|[dbo].[T]");
}

// ---- BACPAC ----

fn bacpac_package() -> Value {
    json!({
        "kind": "bacpac", "name": "Shop", "version": "1.0.0.0", "description": "",
        "targetPlatform": "Sql160", "collation": "SQL_Latin1_General_CP1_CI_AS",
        "sizeBytes": 2048, "checksumVerified": true, "containsTableData": true, "rowCount": 300000,
        "hasPreDeployScript": false, "hasPostDeployScript": false,
        "variables": [], "references": [], "objects": [],
        "data": [{"name": "[dbo].[Big]", "bytes": 1234}],
    })
}

#[tokio::test]
async fn export_writes_beside_the_output_and_sends_the_tables() {
    let files = Files::new();
    let output = files.path("shop.bacpac");
    let host = FakeHost::answering(&[result(
        json!({"output": output, "package": bacpac_package()}),
    )]);
    let profile = profile();
    let options = BacpacExportOptions {
        tables: vec![" dbo.Big ".into(), "".into()],
        ..BacpacExportOptions::to_file(output.clone())
    };
    let done = service(&host)
        .export_bacpac(shop(&profile), &options, &no_cancel(), &mut ignore())
        .await
        .expect("exports");
    assert_eq!(done.package.kind, PackageKind::Bacpac);
    assert_eq!(done.package.row_count, Some(300_000));
    assert_eq!(done.package.data[0].name, "[dbo].[Big]");
    let request = host.request();
    assert_eq!(request["operation"], "export_bacpac");
    assert_eq!(request["export"]["tables"], json!(["dbo.Big"]));
    assert_eq!(request["export"]["verify"], true);
    assert_eq!(request["export"]["overwrite"], false);
    for key in ["workingFile", "workingFolder"] {
        let path = PathBuf::from(request["export"][key].as_str().expect(key));
        assert_eq!(path.parent(), output.parent(), "{key}");
    }
    // A read: stopping it needs no rollback.
    assert!(host.graces.lock().expect("lock")[0] < Duration::from_secs(60));
}

#[tokio::test]
async fn export_checks_the_file_name_and_never_replaces_unasked() {
    let files = Files::new();
    let profile = profile();
    let host = FakeHost::answering(&[]);
    let wrong = BacpacExportOptions::to_file(files.path("shop.dacpac"));
    let error = service(&host)
        .export_bacpac(shop(&profile), &wrong, &no_cancel(), &mut ignore())
        .await
        .expect_err("extension");
    assert_eq!(error.kind, DacpacErrorKind::InvalidRequest);
    assert!(error.message.fallback().contains(".bacpac"));
    let existing = BacpacExportOptions::to_file(files.package("old.bacpac"));
    let error = service(&host)
        .export_bacpac(shop(&profile), &existing, &no_cancel(), &mut ignore())
        .await
        .expect_err("exists");
    assert_eq!(error.kind, DacpacErrorKind::OutputExists);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_killed_export_leaves_no_partial_file_or_rows() {
    struct Killed;
    #[async_trait]
    impl DacHost for Killed {
        async fn run(
            &self,
            request: &str,
            _cancel: &CancelFlag,
            _grace: Duration,
            _on_line: &mut (dyn FnMut(String) + Send),
        ) -> Result<HostExit, DacpacError> {
            let request: Value = serde_json::from_str(request).expect("json");
            let file = request["export"]["workingFile"].as_str().expect("file");
            let folder = request["export"]["workingFolder"].as_str().expect("folder");
            std::fs::write(file, "half").expect("write");
            std::fs::create_dir_all(Path::new(folder).join("Data")).expect("mkdir");
            std::fs::write(Path::new(folder).join("Data").join("rows.bcp"), "rows").expect("write");
            Ok(HostExit {
                killed: true,
                ..HostExit::default()
            })
        }
    }
    let files = Files::new();
    let profile = profile();
    let options = BacpacExportOptions::to_file(files.path("shop.bacpac"));
    let error = DacpacService::with_host(Arc::new(Killed))
        .export_bacpac(shop(&profile), &options, &no_cancel(), &mut ignore())
        .await
        .expect_err("killed");
    assert!(error.is_cancelled());
    assert!(!error.changes_started, "an export only reads the server");
    let left: Vec<_> = std::fs::read_dir(files.folder.path())
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn import_creates_a_new_database_and_may_have_changed_it_when_killed() {
    let files = Files::new();
    let profile = profile();
    let host = FakeHost::answering(&[result(
        json!({"database": "Shop", "tables": [{"name": "[dbo].[Big]", "bytes": 1}]}),
    )]);
    let done = service(&host)
        .import_bacpac(
            &files.package("shop.bacpac"),
            shop(&profile),
            &BacpacImportOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect("imports");
    assert_eq!(done.tables.len(), 1);
    let request = host.request();
    assert_eq!(request["operation"], "import_bacpac");
    assert_eq!(request["createDatabase"], true);
    assert_eq!(request["import"]["disableIndexesWhileLoading"], true);
    assert!(host.graces.lock().expect("lock")[0] >= Duration::from_secs(60));

    let killed = Arc::new(FakeHost {
        exit: HostExit {
            killed: true,
            ..HostExit::default()
        },
        ..FakeHost::default()
    });
    let error = service(&killed)
        .import_bacpac(
            &files.package("other.bacpac"),
            shop(&profile),
            &BacpacImportOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("killed");
    assert!(error.changes_started);
}

#[tokio::test]
async fn a_select_only_connection_takes_no_package() {
    let files = Files::new();
    let mut profile = profile();
    profile.block_all_but_select = true;
    let host = FakeHost::answering(&[]);
    let imported = service(&host)
        .import_bacpac(
            &files.package("a.bacpac"),
            shop(&profile),
            &BacpacImportOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .map(|_| ());
    let published = service(&host)
        .publish(
            PublishRequest {
                package: &files.package("a.dacpac"),
                target: shop(&profile),
                mode: TargetMode::CreateNew,
                options: &DeployOptions::default(),
                excluded: None,
                reviewed: None,
                destructive_confirmed: false,
            },
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .map(|_| ());
    for done in [imported, published] {
        assert_eq!(done.expect_err("refused").kind, DacpacErrorKind::Permission);
    }
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn import_checks_the_name_and_the_file_before_starting() {
    let files = Files::new();
    let profile = profile();
    let host = FakeHost::answering(&[]);
    let bad = DatabaseRef {
        profile: &profile,
        database: "  ",
    };
    assert!(
        service(&host)
            .import_bacpac(
                &files.package("a.bacpac"),
                bad,
                &BacpacImportOptions::default(),
                &no_cancel(),
                &mut ignore(),
            )
            .await
            .is_err()
    );
    let error = service(&host)
        .import_bacpac(
            &files.path("missing.bacpac"),
            shop(&profile),
            &BacpacImportOptions::default(),
            &no_cancel(),
            &mut ignore(),
        )
        .await
        .expect_err("missing");
    assert_eq!(error.kind, DacpacErrorKind::FileNotFound);
    assert!(host.requests.lock().expect("lock").is_empty());
}

#[test]
fn an_old_helper_package_reads_as_a_dacpac() {
    let mut package = bacpac_package();
    let object = package.as_object_mut().expect("object");
    for key in ["kind", "rowCount", "data"] {
        object.remove(key);
    }
    let info: PackageInfo = serde_json::from_value(package).expect("package");
    assert_eq!(info.kind, PackageKind::Dacpac);
    assert!(info.data.is_empty() && info.row_count.is_none());
}
