//! Copies, imports and deployments the way the CLI and the app run them:
//! stage, then plan, then apply. Against the mock report server, which is not
//! a real one.

use std::sync::Arc;

use sqlly_ssrs::deploy::{
    ApplyOptions, ExportOptions, ExportReport, Outcome, Staged, TargetJob, TargetResult, deploy,
    export, plan_all, stage,
};
use sqlly_ssrs::folder::FolderLibrary;
use sqlly_ssrs::library::{Library, Login, ReportServer};
use sqlly_ssrs::mock::{
    Binding, MockOptions, MockServer, OldLogins, StoredSubscription, connect, seed_demo,
};
use sqlly_ssrs::plan::{
    Action, OverwritePolicy, Plan, RetryItem, SourceKey, SourceMapping, TargetMapping,
    TransferOptions,
};
use sqlly_ssrs::record::RunFile;
use sqlly_ssrs::secret::Secret;
use sqlly_ssrs::{CredentialRetrieval, DataSourceDefinition, ItemKind, SsrsError, Subscription};
use tokio_util::sync::CancellationToken;

const TYPED: &str = "Data Source=sql-prod-01;Initial Catalog=Sales;User ID=report;Password=hunter2";
const STRIPPED: &str = "Data Source=sql-prod-01;Initial Catalog=Sales;User ID=report";
const OWN: &str = "/Sales/Own Source";
const SHARED: &str = "/Data Sources/Typed";

fn rdl(description: &str, sql: &str) -> String {
    format!(
        "<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\"><Description>{description}</Description><DataSources><DataSource Name=\"Own\"><ConnectionProperties><DataProvider>SQL</DataProvider><ConnectString>Data Source=design</ConnectString></ConnectionProperties></DataSource></DataSources><DataSets><DataSet Name=\"D\"><Query><DataSourceName>Own</DataSourceName><CommandText>{sql}</CommandText></Query></DataSet></DataSets></Report>"
    )
}

struct Place {
    mock: MockServer,
    dir: tempfile::TempDir,
}

impl Place {
    async fn new() -> Self {
        Self {
            mock: MockServer::start(0, MockOptions::default()).await.unwrap(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    async fn seeded() -> Self {
        let place = Self::new().await;
        seed_demo(&mut place.mock.lock());
        place
    }

    /// A new client each time, as every run of the CLI has.
    fn client(&self) -> Arc<dyn ReportServer> {
        Arc::new(connect(&self.mock, &MockOptions::default(), "mock"))
    }

    /// A report with its own data source, bound to `connect_string`.
    fn own_source(&self, description: &str, definition: DataSourceDefinition) {
        let mut state = self.mock.lock();
        let item = state.put(
            OWN,
            ItemKind::Report,
            rdl(description, "SELECT Id FROM dbo.T"),
        );
        item.bindings[0].1 = Binding::Embedded(definition, None);
    }

    fn own_connect(&self) -> String {
        match &self.mock.lock().get(OWN).unwrap().bindings[0].1 {
            Binding::Embedded(d, _) => d.connect_string.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn shared_connect(&self) -> String {
        let state = self.mock.lock();
        let source = state.get(SHARED).unwrap().source.clone();
        source.unwrap().connect_string
    }

    fn put_shared(&self, connect_string: &str) {
        self.mock
            .lock()
            .put(SHARED, ItemKind::DataSource, "")
            .source = Some(typed(connect_string));
    }
}

fn typed(connect_string: &str) -> DataSourceDefinition {
    DataSourceDefinition {
        connect_string: connect_string.into(),
        credentials: CredentialRetrieval::None,
        ..DataSourceDefinition::default()
    }
}

fn overwrite() -> TransferOptions {
    TransferOptions {
        policy: OverwritePolicy::Overwrite,
        overwrite_data_sources: true,
        ..TransferOptions::default()
    }
}

fn only(path: &str, options: TransferOptions) -> TransferOptions {
    TransferOptions {
        scope: vec![path.into()],
        ..options
    }
}

async fn transfer(
    source: &dyn Library,
    target: &Place,
    options: &TransferOptions,
    mapping: &TargetMapping,
) -> (Plan, TargetResult) {
    let ready = get_ready(source, target, options, mapping).await;
    let result = ready.write(&ready.options).await;
    (ready.plan, result)
}

/// Staged and planned, and nothing written yet.
struct Ready {
    staged: Staged,
    options: TransferOptions,
    plan: Plan,
    server: Arc<dyn ReportServer>,
    mapping: TargetMapping,
    backup_root: std::path::PathBuf,
}

impl Ready {
    async fn write(&self, options: &TransferOptions) -> TargetResult {
        let jobs = [TargetJob {
            server: self.server.clone(),
            plan: self.plan.clone(),
            mapping: self.mapping.clone(),
            how: ApplyOptions {
                backup_root: self.backup_root.clone(),
                stop_on_error: false,
                production: false,
                production_confirmed: false,
            },
        }];
        let source = self.staged.library.as_ref();
        let cancel = CancellationToken::new();
        deploy(source, &jobs, options, &cancel, &|_, _, _, _| {})
            .await
            .remove(0)
    }
}

async fn get_ready(
    source: &dyn Library,
    target: &Place,
    options: &TransferOptions,
    mapping: &TargetMapping,
) -> Ready {
    let cancel = CancellationToken::new();
    let staged = stage(source, target.dir.path(), options, &cancel, &|_, _, _| {})
        .await
        .unwrap();
    let options = staged.options(options).await.unwrap().unwrap();
    let targets = [(target.client(), mapping.clone())];
    let plan = plan_all(
        staged.library.as_ref(),
        &targets,
        &options,
        &cancel,
        &|_, _, _| {},
    )
    .await
    .remove(0)
    .unwrap();
    let [(server, mapping)] = targets;
    Ready {
        staged,
        options,
        plan,
        server,
        mapping,
        backup_root: target.dir.path().join("backups"),
    }
}

/// What `--retry` reads back from the file of the first run.
fn retry_of(result: &TargetResult, options: &TransferOptions) -> TransferOptions {
    let result = serde_json::to_string(result).unwrap();
    let options = serde_json::to_string(options).unwrap();
    assert!(!result.contains("hunter2") && !options.contains("hunter2"));
    let result: TargetResult = serde_json::from_str(&result).unwrap();
    let options: TransferOptions = serde_json::from_str(&options).unwrap();
    result.retry_options(&options).unwrap()
}

async fn copy(from: &Place, to: &Place, options: &TransferOptions) -> (Plan, TargetResult) {
    transfer(
        from.client().as_ref(),
        to,
        options,
        &TargetMapping::default(),
    )
    .await
}

async fn export_to(from: &Place, options: &ExportOptions) -> (FolderLibrary, ExportReport) {
    let folder = from.dir.path().join("export");
    let report = export(
        from.client().as_ref(),
        &folder,
        options,
        &CancellationToken::new(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    (FolderLibrary::open(&folder).unwrap(), report)
}

fn outcome(result: &TargetResult, path: &str) -> (Outcome, String) {
    let item = result.items.iter().find(|i| i.path == path).unwrap();
    let said: Vec<_> = item.messages.iter().map(ToString::to_string).collect();
    (item.outcome, said.join("; "))
}

fn notes(plan: &Plan, path: &str) -> (Action, String) {
    let item = plan.items.iter().find(|i| i.path == path).unwrap();
    let said: Vec<_> = item.notes.iter().map(ToString::to_string).collect();
    (item.action, said.join("; "))
}

fn files(folder: &std::path::Path) -> String {
    let mut out = String::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.push_str(&files(&path));
        } else {
            out.push_str(&String::from_utf8_lossy(&std::fs::read(path).unwrap()));
        }
    }
    out
}

// 1. Passwords in connection strings.

#[tokio::test]
async fn a_copy_keeps_passwords_in_connection_strings() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.put_shared(TYPED);
    from.own_source("new", typed(TYPED));
    let (plan, result) = copy(&from, &to, &TransferOptions::default()).await;
    assert!(result.is_clean(), "{result:#?}");
    assert_eq!(to.shared_connect(), TYPED);
    assert_eq!(to.own_connect(), TYPED);
    let printed = format!(
        "{plan:?}{result:?}{}{}",
        serde_json::to_string(&plan).unwrap(),
        serde_json::to_string(&result).unwrap()
    );
    assert!(!printed.contains("hunter2"));
    assert!(!files(to.dir.path()).contains("hunter2"));
}

#[tokio::test]
async fn replacing_only_the_definition_keeps_the_targets_password() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.own_source("new", typed(TYPED));
    to.own_source("old", typed(TYPED));
    let (_, result) = copy(&from, &to, &overwrite()).await;
    assert_eq!(outcome(&result, OWN).0, Outcome::Updated, "{result:#?}");
    assert_eq!(to.own_connect(), TYPED);
    assert!(!files(result.backup.as_ref().unwrap()).contains("hunter2"));
    let said = serde_json::to_string(&result).unwrap();
    assert!(
        said.contains(&format!("\"path\":\"{OWN}\",\"name\":\"Own\"")),
        "the backup lacks a password and nobody is told: {said}"
    );
}

#[tokio::test]
async fn an_import_never_puts_a_stripped_string_over_a_working_one() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.put_shared(TYPED);
    from.own_source("new", typed(TYPED));
    let (folder, report) = export_to(&from, &ExportOptions::default()).await;
    assert!(!files(&from.dir.path().join("export")).contains("hunter2"));
    assert_eq!(report.missing_logins.len(), 2, "both are listed");

    // On a new server they arrive without it, and the plan says so.
    let (plan, result) = transfer(&folder, &to, &overwrite(), &TargetMapping::default()).await;
    assert_eq!(plan.missing_logins.len(), 2);
    assert_eq!(result.missing_logins.len(), 2);
    assert_eq!(to.shared_connect(), STRIPPED);

    // Someone enters them. The next import must not take them away.
    to.put_shared(TYPED);
    to.own_source("old", typed(TYPED));
    let (_, result) = transfer(&folder, &to, &overwrite(), &TargetMapping::default()).await;
    assert_eq!(outcome(&result, OWN).0, Outcome::Updated, "{result:#?}");
    assert_eq!(to.own_connect(), TYPED);
    assert_eq!(to.shared_connect(), TYPED);

    // Nor when the rest of the string differs.
    let other = "Data Source=sql-test;User ID=report;Password=other";
    to.put_shared(other);
    to.own_source("old", typed(other));
    let (plan, result) = transfer(&folder, &to, &overwrite(), &TargetMapping::default()).await;
    assert_eq!(notes(&plan, SHARED).0, Action::Conflict);
    assert!(notes(&plan, OWN).1.contains("password"), "{plan:#?}");
    assert_eq!(outcome(&result, OWN).0, Outcome::Partial, "{result:#?}");
    assert_eq!(to.own_connect(), other);
    assert_eq!(to.shared_connect(), other);
}

// 2. Lost connections.

#[tokio::test]
async fn an_item_that_was_created_before_the_server_was_lost_is_finished_later() {
    let (from, whole) = (Place::seeded().await, Place::new().await);
    let path = "/Sales/Daily Orders";
    let options = TransferOptions::default();
    let setup = |place: &Place| {
        let state = place.mock.lock();
        let item = state.get(path).unwrap();
        let (bindings, references) = (&item.bindings, &item.references);
        format!("{bindings:?} {references:?} {:?}", item.parameters)
    };
    copy(&from, &whole, &options).await;
    for operation in [
        "SetItemDataSources",
        "SetItemReferences",
        "SetItemParameters",
    ] {
        let to = Place::new().await;
        to.mock.lock().drop_on = Some(format!("{operation} {path}"));
        let (_, result) = copy(&from, &to, &options).await;
        assert_eq!(
            outcome(&result, path).0,
            Outcome::Partial,
            "{operation}: {result:#?}"
        );
        to.mock.lock().drop_on = None;
        let retry = result.retry_options(&options).unwrap();
        let (_, second) = copy(&from, &to, &retry).await;
        assert!(second.is_clean(), "{operation}: {second:#?}");
        assert_eq!(setup(&to), setup(&whole), "{operation}");
    }
}

/// The server did the work and the answer never came.
#[tokio::test]
async fn an_unanswered_create_is_checked_and_finished() {
    let from = Place::seeded().await;
    let options = TransferOptions::default();
    let path = "/Sales/West/Daily Orders West";
    from.mock
        .lock()
        .items
        .get_mut("/sales/west/daily orders west")
        .unwrap()
        .parameters[0]
        .prompt = Some("Since".into());
    let to = Place::new().await;
    to.mock.lock().drop_after = Some(format!("CreateLinkedItem {path}"));
    let (_, result) = copy(&from, &to, &options).await;
    let (what, said) = outcome(&result, path);
    assert!(what.can_retry() && what != Outcome::Failed, "{result:#?}");
    assert!(said.contains("may"), "{said}");
    to.mock.lock().drop_after = None;

    // Through the saved result, as --retry reads it.
    let saved: TargetResult =
        serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
    let retry = saved.retry_options(&options).unwrap();
    let (_, second) = copy(&from, &to, &retry).await;
    assert!(second.is_clean(), "{second:#?}");
    let prompt = to.mock.lock().get(path).unwrap().parameters[0]
        .prompt
        .clone();
    assert_eq!(prompt.as_deref(), Some("Since"));
}

#[tokio::test]
async fn a_retry_leaves_alone_what_someone_else_put_there() {
    let from = Place::seeded().await;
    let path = "/Sales/Top Customers";
    let theirs = rdl("theirs", "SELECT 1 AS One");
    for policy in [TransferOptions::default(), overwrite()] {
        for (dropped, after) in [
            ("CreateCatalogItem", false),
            ("CreateCatalogItem", true),
            ("SetItemDataSources", false),
        ] {
            let to = Place::new().await;
            let planned = Some(format!("{dropped} {path}"));
            if after {
                to.mock.lock().drop_after = planned;
            } else {
                to.mock.lock().drop_on = planned;
            }
            let (_, result) = copy(&from, &to, &policy).await;
            to.mock.lock().drop_on = None;
            to.mock.lock().drop_after = None;
            to.mock.lock().put(path, ItemKind::Report, theirs.clone());
            let retry = result.retry_options(&policy).unwrap();
            let (plan, second) = copy(&from, &to, &retry).await;
            assert_eq!(
                notes(&plan, path).0,
                Action::Conflict,
                "{dropped}: {plan:#?}"
            );
            assert!(!second.is_clean());
            assert_eq!(
                to.mock.lock().get(path).unwrap().content,
                theirs.as_bytes(),
                "{dropped} {after}"
            );
        }
    }
}

#[tokio::test]
async fn a_retry_that_finds_the_server_still_gone_forgets_nothing() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let path = "/Sales/Daily Orders";
    let options = TransferOptions::default();
    to.mock.lock().drop_on = Some(format!("SetItemDataSources {path}"));
    let (_, first) = copy(&from, &to, &options).await;
    let retry = first.retry_options(&options).unwrap();
    // The second run loses the server on the item before.
    to.mock.lock().drop_on = Some("CreateCatalogItem".into());
    let (_, second) = copy(&from, &to, &retry).await;
    assert!(!second.is_clean());
    to.mock.lock().drop_on = None;
    let again = second.retry_options(&retry).unwrap();
    let (_, third) = copy(&from, &to, &again).await;
    assert!(third.is_clean(), "{third:#?}");
    let state = to.mock.lock();
    let Binding::Shared(Some(bound)) = &state.get(path).unwrap().bindings[0].1 else {
        panic!("not bound");
    };
    assert_eq!(bound, "/Data Sources/Sales");
}

/// Created, and the server lost before it could be turned off: it would mail.
#[tokio::test]
async fn a_subscription_left_running_by_a_lost_connection_is_turned_off_later() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = TransferOptions {
        subscriptions: true,
        ..TransferOptions::default()
    };
    to.mock.lock().drop_on = Some("DisableSubscription|DeleteSubscription".into());
    let (_, result) = copy(&from, &to, &options).await;
    assert_eq!(
        outcome(&result, "/Sales/Daily Orders").0,
        Outcome::Partial,
        "{result:#?}"
    );
    assert!(to.mock.lock().subscriptions[0].enabled);
    to.mock.lock().drop_on = None;
    let retry = result.retry_options(&options).unwrap();
    let (_, second) = copy(&from, &to, &retry).await;
    assert!(second.is_clean(), "{second:#?}");
    let state = to.mock.lock();
    assert_eq!(state.subscriptions.len(), 1);
    assert!(!state.subscriptions[0].enabled);
}

const DAILY: &str = "/Sales/Daily Orders";

fn with_subscriptions(options: TransferOptions) -> TransferOptions {
    TransferOptions {
        subscriptions: true,
        ..options
    }
}

#[tokio::test]
async fn a_retry_never_turns_off_what_ran_before_the_first_run() {
    let (from, to) = (Place::seeded().await, Place::seeded().await);
    // The same mail already goes out there, from an older version.
    to.mock
        .lock()
        .items
        .get_mut("/sales/daily orders")
        .unwrap()
        .content = rdl("old", "SELECT 1 AS One").into_bytes();
    let options = with_subscriptions(overwrite());
    to.mock.lock().drop_on = Some(format!("SetItemDataSources {DAILY}"));
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, DAILY).0, Outcome::Partial, "{first:#?}");
    to.mock.lock().drop_on = None;
    let (_, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert!(second.is_clean(), "{second:#?}");
    let state = to.mock.lock();
    assert_eq!(state.subscriptions.len(), 1);
    assert!(state.subscriptions[0].enabled, "it ran before");
    assert!(!state.log.iter().any(|l| l.starts_with("DisableSub")));
}

/// Created, and the id lost with the answer: it could be anybody's.
#[tokio::test]
async fn a_subscription_nobody_can_place_is_left_alone_and_mentioned() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = with_subscriptions(TransferOptions::default());
    to.mock.lock().drop_after = Some("CreateSubscription".into());
    let (_, first) = copy(&from, &to, &options).await;
    to.mock.lock().drop_after = None;
    let retry = retry_of(&first, &options);
    let (plan, second) = copy(&from, &to, &retry).await;
    assert!(to.mock.lock().subscriptions[0].enabled, "{second:#?}");
    for said in [notes(&plan, DAILY).1, outcome(&second, DAILY).1] {
        assert!(said.contains("Morning mail to sales"), "{said}");
    }
    assert!(!second.is_clean(), "{second:#?}");

    // Once a person has decided, there is nothing left to do.
    to.mock.lock().subscriptions[0].enabled = false;
    let (_, third) = copy(&from, &to, &retry_of(&second, &retry)).await;
    assert!(third.is_clean(), "{third:#?}");
    assert_eq!(to.mock.lock().subscriptions.len(), 1);
}

#[tokio::test]
async fn a_retry_writes_only_what_the_first_plan_had() {
    let (from, whole, to) = (
        Place::seeded().await,
        Place::new().await,
        Place::new().await,
    );
    let options = only("/Sales/Top Customers", TransferOptions::default());
    copy(&from, &whole, &options).await;
    // The folder above it is part of the plan, and is what goes wrong.
    to.mock.lock().drop_on = Some("CreateFolder /Sales".into());
    let (_, first) = copy(&from, &to, &options).await;
    to.mock.lock().drop_on = None;
    from.mock.lock().put(
        "/Sales/New",
        ItemKind::Report,
        rdl("new", "SELECT 1 AS One"),
    );
    let (plan, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert!(second.is_clean(), "{second:#?}");
    assert!(plan.items.iter().all(|i| i.path != "/Sales/New"));
    let (there, wanted) = (to.mock.lock(), whole.mock.lock());
    assert_eq!(there.paths(), wanted.paths());
}

/// Whatever plan it is handed.
#[tokio::test]
async fn applying_a_retry_refuses_an_item_that_is_not_in_its_list() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = TransferOptions::default();
    let what = format!("CreateCatalogItem {DAILY}");
    to.mock.lock().faults.insert(what, "rsInternalError".into());
    let (_, first) = copy(&from, &to, &options).await;
    to.mock.lock().faults.clear();
    let outside = "/Sales/Top Customers";
    to.mock.lock().items.remove("/sales/top customers");
    let source = from.client();
    let ready = get_ready(source.as_ref(), &to, &options, &TargetMapping::default()).await;
    assert_eq!(notes(&ready.plan, outside).0, Action::Create);
    let result = ready.write(&retry_of(&first, &options)).await;
    assert_eq!(outcome(&result, DAILY).0, Outcome::Created, "{result:#?}");
    assert_eq!(outcome(&result, outside).0, Outcome::Conflict);
    assert!(to.mock.lock().get(outside).is_none());
}

#[tokio::test]
async fn an_item_deleted_at_the_source_does_not_hold_up_a_retry() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = TransferOptions::default();
    let (gone, other) = ("/Sales/Top Customers", "/Finance/Open Invoices");
    for path in [gone, other] {
        let what = format!("CreateCatalogItem {path}");
        let mut state = to.mock.lock();
        state.faults.insert(what, "rsInternalError".into());
    }
    let (_, first) = copy(&from, &to, &options).await;
    to.mock.lock().faults.clear();
    from.mock.lock().items.remove("/sales/top customers");
    let (plan, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert_eq!(outcome(&second, other).0, Outcome::Created, "{second:#?}");
    assert_eq!(outcome(&second, gone).0, Outcome::Conflict);
    assert!(notes(&plan, gone).1.contains("source"), "{plan:#?}");
}

#[tokio::test]
async fn a_saved_result_does_not_help_to_guess_a_password() {
    let mut saved = Vec::new();
    for password in ["hunter2", "other88"] {
        let (from, to) = (Place::new().await, Place::new().await);
        from.own_source("new", typed(STRIPPED));
        to.own_source("old", typed(&TYPED.replace("hunter2", password)));
        // Also typed into the definition itself.
        {
            let mut state = to.mock.lock();
            let item = state.items.get_mut("/sales/own source").unwrap();
            let text = String::from_utf8(item.content.clone()).unwrap();
            let with = format!("Data Source=design;Password={password}<");
            item.content = text.replace("Data Source=design<", &with).into();
        }
        let (_, result) = copy(&from, &to, &overwrite()).await;
        let item = result.items.iter().find(|i| i.path == OWN).unwrap();
        saved.push(item.before.clone().expect("it was replaced"));
    }
    assert_eq!(saved[0], saved[1], "the hash depends on the password");
}

#[tokio::test]
async fn a_password_changed_after_the_plan_is_not_overwritten() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.own_source("new", typed(TYPED));
    to.own_source("old", typed(TYPED));
    let source = from.client();
    let none = TargetMapping::default();
    let ready = get_ready(source.as_ref(), &to, &overwrite(), &none).await;
    let changed = TYPED.replace("hunter2", "changed");
    to.own_source("old", typed(&changed));
    let result = ready.write(&ready.options).await;
    assert_eq!(outcome(&result, OWN).0, Outcome::Conflict, "{result:#?}");
    assert_eq!(to.own_connect(), changed);
}

/// Real servers may lay out the XML again. That is nobody's change.
#[tokio::test]
async fn a_definition_that_only_looks_different_is_no_conflict() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = TransferOptions::default();
    let set = |place: &Place, prompt: &str| {
        let mut state = place.mock.lock();
        let item = state.items.get_mut("/sales/daily orders").unwrap();
        item.parameters[0].prompt = Some(prompt.into());
    };
    set(&from, "Since");
    to.mock.lock().reformats_definitions = true;
    to.mock.lock().drop_on = Some(format!("SetItemDataSources {DAILY}"));
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, DAILY).0, Outcome::Partial, "{first:#?}");
    to.mock.lock().drop_on = None;
    set(&to, "Typed by hand");
    let (plan, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert!(second.is_clean(), "{second:#?}");
    let said = notes(&plan, DAILY).1;
    assert!(said.contains("changed them by hand"), "{said}");
    // And a real change still is one.
    to.mock
        .lock()
        .put(DAILY, ItemKind::Report, rdl("theirs", "SELECT 2 AS Two"));
    let (plan, _) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert_eq!(notes(&plan, DAILY).0, Action::Conflict);
}

// 4 and 9. Subscriptions.

#[tokio::test]
async fn schedule_names_that_differ_in_case_are_the_same() {
    let (from, to) = (Place::seeded().await, Place::seeded().await);
    to.mock.lock().schedules[0].name = "EVERY WEEKDAY 07:00".into();
    let options = with_subscriptions(overwrite());
    let (plan, result) = copy(&from, &to, &options).await;
    assert_eq!(notes(&plan, DAILY).0, Action::Unchanged, "{plan:#?}");
    assert!(result.is_clean(), "{result:#?}");
    assert_eq!(to.mock.lock().subscriptions.len(), 1);

    // A new subscription uses the schedule that is there.
    to.mock.lock().subscriptions.clear();
    let (plan, result) = copy(&from, &to, &options).await;
    assert!(
        plan.schedules.is_empty() && result.is_clean(),
        "{result:#?}"
    );
    let state = to.mock.lock();
    assert_eq!((state.schedules.len(), state.subscriptions.len()), (1, 1));
}

fn enable() -> TransferOptions {
    TransferOptions {
        subscriptions: true,
        enable_subscriptions: true,
        ..TransferOptions::default()
    }
}

#[tokio::test]
async fn subscriptions_that_are_off_at_the_source_stay_off() {
    for reason in ["turned off", "broken", "paused schedule", "none"] {
        let (from, to) = (Place::seeded().await, Place::new().await);
        {
            let mut state = from.mock.lock();
            let schedule = state.schedules[0].id.clone();
            match reason {
                "turned off" => state.subscriptions[0].enabled = false,
                "broken" => state.subscriptions[0].broken = true,
                "paused schedule" => state.paused_schedules.push(schedule),
                _ => {}
            }
        }
        let (plan, result) = copy(&from, &to, &enable()).await;
        assert!(result.is_clean(), "{result:#?}");
        let on = reason == "none";
        assert_eq!(to.mock.lock().subscriptions[0].enabled, on, "{reason}");
        let said = notes(&plan, "/Sales/Daily Orders").1;
        assert_eq!(
            said.contains("Morning mail to sales"),
            !on,
            "{reason}: {said}"
        );

        // The same by way of a folder.
        let to = Place::new().await;
        let export = ExportOptions {
            transfer: enable(),
            ..ExportOptions::default()
        };
        let (folder, _) = export_to(&from, &export).await;
        transfer(&folder, &to, &enable(), &TargetMapping::default()).await;
        assert_eq!(
            to.mock.lock().subscriptions[0].enabled,
            on,
            "{reason}, imported"
        );
    }
}

#[tokio::test]
async fn subscriptions_with_another_schedule_are_not_the_same() {
    let schedule = |time: &str| {
        format!(
            "<ScheduleDefinition><StartDateTime>{time}</StartDateTime><DailyRecurrence><DaysInterval>1</DaysInterval></DailyRecurrence></ScheduleDefinition>"
        )
    };
    let give = |place: &Place, match_data: String| {
        let mut state = place.mock.lock();
        state.subscriptions = vec![StoredSubscription {
            enabled: true,
            broken: false,
            subscription: Subscription {
                id: "s1".into(),
                report: "/Sales/Daily Orders".into(),
                description: Some("Mail".into()),
                delivery_extension: "Report Server Email".into(),
                event_type: "TimedSubscription".into(),
                match_data,
                ..Subscription::default()
            },
        }];
    };
    let (from, to) = (Place::seeded().await, Place::seeded().await);
    let path = "/Sales/Daily Orders";
    let options = only(
        path,
        TransferOptions {
            subscriptions: true,
            ..overwrite()
        },
    );
    give(&from, schedule("2026-01-05T07:00:00.000+01:00"));

    // Written differently by the other server, and still the same.
    give(&to, "<ScheduleDefinition xmlns=\"http://schemas.microsoft.com/sqlserver/2006/03/15/reporting/reportingservices\">\n <DailyRecurrence>\n  <DaysInterval>1</DaysInterval>\n </DailyRecurrence><StartDateTime>2026-01-05T06:00:00Z</StartDateTime></ScheduleDefinition>".into());
    let (plan, _) = copy(&from, &to, &options).await;
    assert_eq!(notes(&plan, path).0, Action::Unchanged, "{plan:#?}");

    give(&to, schedule("2026-01-05T19:00:00.000+01:00"));
    let (plan, result) = copy(&from, &to, &options).await;
    assert_eq!(notes(&plan, path).0, Action::Update, "{plan:#?}");
    assert!(result.is_clean(), "{result:#?}");
    assert_eq!(to.mock.lock().subscriptions.len(), 2);
}

// 7. The web portal comes and goes.

#[tokio::test]
async fn a_portal_that_fails_for_a_moment_is_not_a_portal_without_rest() {
    let from = Place::seeded().await;
    from.mock
        .lock()
        .put("/BI/Sales", ItemKind::PowerBiReport, "PK bi");
    let all = ExportOptions {
        remove_missing: true,
        ..ExportOptions::default()
    };
    let (_, first) = export_to(&from, &all).await;
    assert!(first.failed.is_empty());
    let file = from.dir.path().join("export/BI/Sales.pbix");
    assert!(file.is_file());

    let folder = from.dir.path().join("export");
    let cancel = CancellationToken::new();
    // A moment's trouble, an account without rights, a page instead of an answer.
    for status in [503, 403, 200] {
        from.mock.lock().rest_failures = vec![("GET System".into(), 1, status)];
        let client = from.client();
        let report = export(client.as_ref(), &folder, &all, &cancel, &|_, _, _| {}).await;
        let report = report.expect("the other items need no portal");
        assert!(file.is_file(), "the item is still on the server");
        assert!(report.written > 5 && report.not_removed.is_some());
        let said = serde_json::to_string(&report).unwrap();
        assert!(said.contains("portalUnread"), "{status}: {said}");
        // And the same client gets over it.
        let list = client.list().await.unwrap();
        assert!(list.iter().any(|i| i.path == "/BI/Sales"));
    }
}

#[tokio::test]
async fn reports_are_copied_to_a_server_whose_portal_refuses() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    from.mock
        .lock()
        .put("/BI/Sales", ItemKind::PowerBiReport, "PK bi");
    to.mock.lock().rest_failures = vec![("GET System".into(), usize::MAX, 403)];
    let (plan, result) = copy(&from, &to, &TransferOptions::default()).await;
    assert_eq!(outcome(&result, DAILY).0, Outcome::Created, "{result:#?}");
    assert_eq!(outcome(&result, "/BI/Sales").0, Outcome::Conflict);
    assert!(notes(&plan, "/BI/Sales").1.contains("web portal"));
    assert!(!result.is_clean());
}

#[tokio::test]
async fn pruning_keeps_portal_items_when_the_portal_has_no_rest() {
    let from = Place::seeded().await;
    from.mock
        .lock()
        .put("/BI/Sales", ItemKind::PowerBiReport, "PK bi");
    let all = ExportOptions {
        remove_missing: true,
        ..ExportOptions::default()
    };
    export_to(&from, &all).await;
    // Such as after somebody typed another portal address.
    from.mock.lock().rest_failures = vec![("GET System".into(), 1, 404)];
    export_to(&from, &all).await;
    assert!(from.dir.path().join("export/BI/Sales.pbix").is_file());
}

// 8. Mapped connection strings.

#[tokio::test]
async fn a_mapped_string_without_a_login_is_not_reported_as_written() {
    let (from, to) = (Place::new().await, Place::new().await);
    let stored = |server: &str| DataSourceDefinition {
        connect_string: format!("Data Source={server}"),
        credentials: CredentialRetrieval::Store,
        user_name: Some("svc".into()),
        ..DataSourceDefinition::default()
    };
    from.own_source("same", stored("prod"));
    to.own_source("same", stored("old-test"));
    let mapping = TargetMapping {
        sources: vec![SourceMapping {
            key: SourceKey::embedded(OWN, "Own"),
            connect_string: Some("Data Source=test".into()),
            login: None,
        }],
        ..TargetMapping::default()
    };
    let (plan, result) = transfer(from.client().as_ref(), &to, &overwrite(), &mapping).await;
    assert!(notes(&plan, OWN).1.contains("Own"), "{plan:#?}");
    let (what, said) = outcome(&result, OWN);
    assert_eq!(what, Outcome::Partial, "{result:#?}");
    assert!(said.contains("Own"), "{said}");
}

// Updates through the REST API.

#[tokio::test]
async fn an_update_the_portal_only_pretends_to_do_is_noticed() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.mock
        .lock()
        .put("/BI/Sales", ItemKind::PowerBiReport, "PK new");
    to.mock
        .lock()
        .put("/BI/Sales", ItemKind::PowerBiReport, "PK old");
    to.mock.lock().patch_ignores_content = true;
    let (_, result) = copy(&from, &to, &overwrite()).await;
    let arrived = to.mock.lock().get("/BI/Sales").unwrap().content == b"PK new";
    assert!(arrived || !result.is_clean(), "{result:#?}");
    assert!(arrived, "PUT, as in Microsoft's script, does it");
}

#[tokio::test]
async fn an_update_is_compared_with_what_was_sent() {
    for (altered, arrives) in [(false, true), (true, false)] {
        let (from, to) = (Place::new().await, Place::new().await);
        from.mock
            .lock()
            .put("/BI/Sales", ItemKind::PowerBiReport, "PK new")
            .description = "New words".into();
        to.mock
            .lock()
            .put("/BI/Sales", ItemKind::PowerBiReport, "PK old")
            .hidden = true;
        to.mock.lock().patch_ignores_details = true;
        to.mock.lock().updates_alter_content = altered;
        let (_, result) = copy(&from, &to, &overwrite()).await;
        assert_eq!(result.is_clean(), arrives, "{result:#?}");
        let state = to.mock.lock();
        let item = state.get("/BI/Sales").unwrap();
        if arrives {
            assert_eq!(
                (item.description.as_str(), item.hidden),
                ("New words", false)
            );
        } else {
            assert_eq!(outcome(&result, "/BI/Sales").0, Outcome::Partial);
        }
    }
}

// 8. What a retry cannot read back.

/// The definition is there and the login never arrived. Whatever the server
/// did with the old login, only sending the new one again makes sure.
#[tokio::test]
async fn a_login_that_was_not_confirmed_is_sent_again() {
    let stored = || DataSourceDefinition {
        connect_string: STRIPPED.into(),
        credentials: CredentialRetrieval::Store,
        user_name: Some("svc_reports".into()),
        ..DataSourceDefinition::default()
    };
    let mapping = TargetMapping {
        sources: vec![SourceMapping {
            key: SourceKey::embedded(OWN, "Own"),
            connect_string: None,
            login: Some(Login {
                user_name: "svc_reports".into(),
                password: Secret::new("the new one"),
                windows: false,
            }),
        }],
        ..TargetMapping::default()
    };
    let step = format!("SetItemDataSources {OWN}");
    for old_logins in [
        OldLogins::Dropped,
        OldLogins::Kept,
        OldLogins::KeptWithoutPassword,
    ] {
        for refused in [true, false] {
            let what = format!("{old_logins:?}, refused: {refused}");
            let (from, to) = (Place::new().await, Place::new().await);
            from.own_source("new", stored());
            to.own_source("old", stored());
            {
                let mut state = to.mock.lock();
                state.old_logins = old_logins;
                let item = state.items.get_mut("/sales/own source").unwrap();
                item.bindings[0].1 = Binding::Embedded(stored(), Some("the old one".into()));
                if refused {
                    state.faults.insert(step.clone(), "rsAccessDenied".into());
                } else {
                    state.drop_on = Some(step.clone());
                }
            }
            let source = from.client();
            let (_, first) = transfer(source.as_ref(), &to, &overwrite(), &mapping).await;
            assert_eq!(outcome(&first, OWN).0, Outcome::Partial, "{what}");
            let retry = retry_of(&first, &overwrite());
            {
                let mut state = to.mock.lock();
                state.faults.clear();
                state.drop_on = None;
            }
            let (_, second) = transfer(source.as_ref(), &to, &retry, &mapping).await;
            assert!(second.is_clean(), "{what}: {second:#?}");
            let state = to.mock.lock();
            match &state.get(OWN).unwrap().bindings[0].1 {
                Binding::Embedded(_, password) => {
                    assert_eq!(password.as_deref(), Some("the new one"), "{what}");
                }
                other => panic!("{what}: {other:?}"),
            }
        }
    }
}

/// Without a login to send, nobody may believe that there is one.
#[tokio::test]
async fn a_retry_names_a_login_it_does_not_have() {
    let (from, to) = (Place::new().await, Place::new().await);
    let stored = DataSourceDefinition {
        connect_string: STRIPPED.into(),
        credentials: CredentialRetrieval::Store,
        user_name: Some("svc_reports".into()),
        ..DataSourceDefinition::default()
    };
    from.own_source("new", stored);
    let step = format!("SetItemDataSources {OWN}");
    to.mock.lock().drop_after = Some(step);
    let options = TransferOptions::default();
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, OWN).0, Outcome::Partial);
    to.mock.lock().drop_after = None;
    let (_, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    let missing: Vec<_> = second
        .missing_logins
        .iter()
        .map(|m| &m.target_path)
        .collect();
    assert_eq!(missing, [OWN], "{second:#?}");
}

/// Only the permissions were refused. By the time of the retry somebody has
/// entered the password, which writing the data source again would remove.
#[tokio::test]
async fn finishing_a_shared_data_source_keeps_a_password_entered_since() {
    let (from, to) = (Place::new().await, Place::new().await);
    from.put_shared(STRIPPED);
    {
        let mut state = from.mock.lock();
        let item = state.items.get_mut("/data sources/typed").unwrap();
        item.source.as_mut().unwrap().credentials = CredentialRetrieval::Store;
        item.source.as_mut().unwrap().user_name = Some("svc_reports".into());
        item.policies = Some(only_admins());
    }
    let options = TransferOptions {
        security: true,
        ..TransferOptions::default()
    };
    let step = format!("SetPolicies {SHARED}");
    to.mock.lock().faults.insert(step, "rsAccessDenied".into());
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, SHARED).0, Outcome::Partial);
    {
        let mut state = to.mock.lock();
        state.faults.clear();
        let item = state.items.get_mut("/data sources/typed").unwrap();
        item.password = Some("entered by hand".into());
    }
    let (_, second) = copy(&from, &to, &retry_of(&first, &options)).await;
    assert_eq!(outcome(&second, SHARED).0, Outcome::Updated, "{second:#?}");
    let state = to.mock.lock();
    let item = state.get(SHARED).unwrap();
    assert_eq!(item.password.as_deref(), Some("entered by hand"));
    assert_eq!(item.policies, Some(only_admins()));
}

fn only_admins() -> Vec<sqlly_ssrs::Policy> {
    vec![sqlly_ssrs::Policy {
        account: "CORP\\Finance Admins".into(),
        roles: vec!["Browser".into()],
    }]
}

/// Seen on a real SSRS 2019: without a language in the request, dates are in
/// that of the server's Windows, and `3/4/2021` is another day there.
#[tokio::test]
async fn a_date_stays_the_same_day_on_a_server_in_another_language() {
    let (from, to) = (Place::new().await, Place::new().await);
    let definition = rdl("dated", "SELECT Id FROM dbo.T").replace(
        "</Report>",
        "<ReportParameters><ReportParameter Name=\"Day\"><DataType>DateTime</DataType><DefaultValue><Values><Value>2021-03-04</Value></Values></DefaultValue><Prompt>Day</Prompt></ReportParameter></ReportParameters></Report>",
    );
    from.mock
        .lock()
        .put(OWN, ItemKind::Report, definition.as_str());
    to.mock.lock().german = true;
    let (_, result) = copy(&from, &to, &TransferOptions::default()).await;
    assert!(result.is_clean(), "{result:#?}");
    let day = to.mock.lock().get(OWN).unwrap().parameters[0]
        .defaults
        .clone();
    let day = day.unwrap()[0].clone().unwrap();
    assert!(day.starts_with("2021-03-04"), "{day}");
    let (plan, _) = copy(&from, &to, &TransferOptions::default()).await;
    assert_eq!(notes(&plan, OWN).0, Action::Unchanged, "{plan:#?}");
}

/// Seen on a real SSRS 2019: a data source set without a prompt gets one, and
/// every report with its own data source looked changed right after its copy.
#[tokio::test]
async fn a_copied_report_with_its_own_data_source_is_unchanged() {
    let (from, to) = (Place::new().await, Place::new().await);
    let definition = rdl("asks", "SELECT Id FROM dbo.T");
    from.mock
        .lock()
        .put(OWN, ItemKind::Report, definition.as_str());
    let source = |place: &Place| match &place.mock.lock().get(OWN).unwrap().bindings[0].1 {
        Binding::Embedded(definition, _) => definition.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(source(&from).credentials, CredentialRetrieval::Prompt);
    let (_, result) = copy(&from, &to, &TransferOptions::default()).await;
    assert!(result.is_clean(), "{result:#?}");
    assert_eq!(source(&to).prompt, None);
    let (plan, _) = copy(&from, &to, &TransferOptions::default()).await;
    assert_eq!(notes(&plan, OWN).0, Action::Unchanged, "{plan:#?}");
}

fn current(retry: TransferOptions) -> TransferOptions {
    TransferOptions {
        current_source: true,
        ..retry
    }
}

/// The first run left the item alone, and still a retry must know which
/// version that run would have taken.
#[tokio::test]
async fn an_item_refused_by_one_server_does_not_get_a_newer_version_later() {
    let (from, to) = (Place::new().await, Place::new().await);
    let put = |place: &Place, text: &str| {
        let report = rdl(text, "SELECT 1 AS One");
        place
            .mock
            .lock()
            .put(OWN, ItemKind::Report, report.as_str());
    };
    put(&from, "first");
    to.mock
        .lock()
        .put(OWN, ItemKind::DataSet, "<SharedDataSet/>");
    let options = TransferOptions::default();
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, OWN).0, Outcome::Conflict, "{first:#?}");
    let retry = retry_of(&first, &options);

    to.mock.lock().items.remove(&OWN.to_lowercase());
    put(&from, "second");
    let (plan, second) = copy(&from, &to, &retry).await;
    let (action, said) = notes(&plan, OWN);
    assert_eq!(action, Action::Conflict, "{plan:#?}");
    assert!(said.contains("changed at the source"), "{said}");
    assert!(!second.is_clean() && to.mock.lock().get(OWN).is_none());

    // A record that does not say which version it was.
    let mut silent = retry.clone();
    for item in silent.retry.iter_mut().flatten() {
        item.source_digest = None;
    }
    let (plan, _) = copy(&from, &to, &silent).await;
    let (action, said) = notes(&plan, OWN);
    assert_eq!(action, Action::Conflict, "{plan:#?}");
    assert!(said.contains("did not note which version"), "{said}");

    let (_, done) = copy(&from, &to, &current(retry)).await;
    assert!(done.is_clean(), "{done:#?}");
    assert!(outcome(&done, OWN).1.contains("current version"));
}

/// The first run was killed before it created anything, and a colleague was
/// faster.
#[tokio::test]
async fn the_current_source_replaces_only_what_the_earlier_run_wrote() {
    for theirs in [true, false] {
        let (from, to) = (Place::new().await, Place::new().await);
        let put = |place: &Place, text: &str| {
            let report = rdl(text, "SELECT 1 AS One");
            place
                .mock
                .lock()
                .put(OWN, ItemKind::Report, report.as_str());
        };
        put(&from, "first");
        let options = TransferOptions::default();
        let ready = get_ready(
            from.client().as_ref(),
            &to,
            &options,
            &TargetMapping::default(),
        )
        .await;
        // As it was saved before the first write.
        let retry = retry_of(&TargetResult::unreported(&ready.plan), &options);
        put(&to, if theirs { "theirs" } else { "first" });
        put(&from, "second");
        let (plan, result) = copy(&from, &to, &current(retry)).await;
        let now = String::from_utf8(to.mock.lock().get(OWN).unwrap().content.clone()).unwrap();
        if theirs {
            assert_eq!(notes(&plan, OWN).0, Action::Conflict, "{plan:#?}");
            assert!(now.contains("theirs") && !result.is_clean(), "{result:#?}");
        } else {
            assert!(now.contains("second") && result.is_clean(), "{result:#?}");
        }
    }
}

/// It means nothing for a stored login, so it is not listed as a difference.
#[tokio::test]
async fn a_prompt_that_is_not_compared_is_not_replaced() {
    let (from, to) = (Place::new().await, Place::new().await);
    let shared = |connect: &str, prompt: Option<&str>| DataSourceDefinition {
        connect_string: connect.into(),
        credentials: CredentialRetrieval::Integrated,
        prompt: prompt.map(Into::into),
        ..DataSourceDefinition::default()
    };
    for (place, connect, prompt) in [
        (&from, "Data Source=new", None),
        (&to, "Data Source=old", Some("Ask Ada")),
    ] {
        place.own_source(connect, shared(connect, prompt));
        let mut state = place.mock.lock();
        state.put(SHARED, ItemKind::DataSource, "").source = Some(shared(connect, prompt));
    }
    let (_, result) = copy(&from, &to, &overwrite()).await;
    assert!(result.is_clean(), "{result:#?}");
    let state = to.mock.lock();
    let own = match &state.get(OWN).unwrap().bindings[0].1 {
        Binding::Embedded(definition, _) => definition.clone(),
        other => panic!("{other:?}"),
    };
    let source = state.get(SHARED).unwrap().source.clone().unwrap();
    for now in [own, source] {
        assert_eq!(now.connect_string, "Data Source=new");
        assert_eq!(now.prompt.as_deref(), Some("Ask Ada"));
    }
}

/// A server does not give away the language of a subscription.
#[tokio::test]
async fn the_language_of_copied_subscriptions_is_mentioned() {
    let (from, to) = (Place::seeded().await, Place::new().await);
    let options = with_subscriptions(TransferOptions::default());
    let (plan, result) = copy(&from, &to, &options).await;
    let before: String = plan.not_carried.iter().map(ToString::to_string).collect();
    assert!(before.contains("The language of subscriptions"), "{before}");
    assert!(!to.mock.lock().subscriptions.is_empty());
    let after = outcome(&result, DAILY).1;
    assert!(after.contains("asked for US English"), "{after}");
    let (_, again) = copy(&from, &to, &options).await;
    assert!(!outcome(&again, DAILY).1.contains("US English"));
}

/// Who waits for the lock has the file open already. With a new file in its
/// place, two runs would have a lock each.
#[test]
fn removing_a_record_leaves_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("run.json");
    let first = RunFile::open(&file).unwrap();
    first.save().unwrap();
    let waiting = std::fs::File::open(dir.path().join("run.json.lock")).unwrap();
    first.remove().unwrap();
    waiting.try_lock().unwrap();
    assert!(!file.exists());
    assert!(RunFile::open(&file).is_err(), "somebody else has it");
}

fn never_read(path: &str) -> TransferOptions {
    let first = TargetResult {
        not_read: vec![path.into()],
        ..TargetResult::default()
    };
    let options = TransferOptions {
        scope: vec![path.into()],
        ..TransferOptions::default()
    };
    retry_of(&first, &options)
}

fn entry(options: &TransferOptions) -> &RetryItem {
    let mut list = options.retry.iter().flatten();
    list.find(|r| r.path == OWN).unwrap()
}

/// Not at the source for a while is not gone for good.
#[tokio::test]
async fn an_item_that_was_never_read_does_not_get_stuck() {
    let (from, to) = (Place::new().await, Place::new().await);
    let options = never_read(OWN);
    let (_, first) = copy(&from, &to, &options).await;
    assert_eq!(outcome(&first, OWN).0, Outcome::Conflict, "{first:#?}");
    let retry = retry_of(&first, &options);
    assert_eq!(entry(&retry).kind, None);

    let report = rdl("back", "SELECT 1 AS One");
    from.mock.lock().put(OWN, ItemKind::Report, report.as_str());
    let (_, second) = copy(&from, &to, &retry).await;
    assert!(second.is_clean(), "{second:#?}");
    assert!(to.mock.lock().get(OWN).is_some());
}

/// The first run could not read the item, the second did but could not write
/// it: the third goes on with the version of the second.
#[tokio::test]
async fn the_version_counts_from_when_an_item_was_first_read() {
    for lost in [false, true] {
        let (from, to) = (Place::new().await, Place::new().await);
        let put = |text: &str| {
            let report = rdl(text, "SELECT 1 AS One");
            from.mock.lock().put(OWN, ItemKind::Report, report.as_str());
        };
        put("first");
        let options = never_read(OWN);
        let result = if lost {
            let dir = tempfile::tempdir().unwrap();
            let cancel = CancellationToken::new();
            let source = from.client();
            let staged = stage(
                source.as_ref(),
                dir.path(),
                &options,
                &cancel,
                &|_, _, _| {},
            )
            .await
            .unwrap();
            let why = SsrsError::Cancelled.text();
            let lost = staged.not_reached("target".into(), &options, why);
            lost.await.unwrap()
        } else {
            to.mock
                .lock()
                .put(OWN, ItemKind::DataSet, "<SharedDataSet/>");
            copy(&from, &to, &options).await.1
        };
        to.mock.lock().items.remove(&OWN.to_lowercase());
        let retry = retry_of(&result, &options);
        let item = entry(&retry);
        assert_eq!(item.kind, Some(ItemKind::Report), "{lost}");
        assert!(item.source_digest.is_some(), "{lost}");

        put("second");
        let (plan, result) = copy(&from, &to, &retry).await;
        let (action, said) = notes(&plan, OWN);
        assert_eq!(action, Action::Conflict, "{plan:#?}");
        assert!(said.contains("changed at the source"), "{said}");

        // A known kind without a version stays without one.
        let mut silent = retry.clone();
        for item in silent.retry.iter_mut().flatten() {
            item.source_digest = None;
        }
        let again = retry_of(&result, &silent);
        assert_eq!(entry(&again).source_digest, None);
    }
}

/// Nothing could be read, so no plan ever looked at the target folder.
#[tokio::test]
async fn an_item_read_for_the_first_time_brings_new_target_folders() {
    const DEEP: &str = "/Team/New/Deep";
    for already in [&[][..], &["/Team"], &["/Team", "/Team/New"]] {
        let (from, to) = (Place::new().await, Place::new().await);
        from.own_source("late", typed(STRIPPED));
        for path in already {
            to.mock.lock().put(path, ItemKind::Folder, "");
        }
        let first = TargetResult {
            not_read: vec![OWN.into()],
            ..TargetResult::default()
        };
        let options = TransferOptions {
            target_folder: DEEP.into(),
            ..only(OWN, TransferOptions::default())
        };
        let mut retry = retry_of(&first, &options);
        // The second run could not read it either.
        retry = retry_of(&first, &retry);
        let (plan, result) = copy(&from, &to, &retry).await;
        for path in ["/Team", "/Team/New", DEEP] {
            let expected = if already.contains(&path) {
                Action::Unchanged
            } else {
                Action::Create
            };
            assert_eq!(notes(&plan, path).0, expected, "{path}: {plan:#?}");
        }
        assert!(result.is_clean(), "{already:?}: {result:#?}");
        assert!(to.mock.lock().get(&format!("{DEEP}{OWN}")).is_some());
    }
}

/// A plan has seen the folder, and somebody has removed it since.
#[tokio::test]
async fn an_unread_item_does_not_bring_back_a_removed_target_folder() {
    const OTHER: &str = "/Sales/Other";
    let (from, to) = (Place::new().await, Place::new().await);
    from.own_source("late", typed(STRIPPED));
    let other = rdl("other", "SELECT 1 AS One");
    from.mock.lock().put(OTHER, ItemKind::Report, other);
    to.mock.lock().put("/Team", ItemKind::Folder, "");
    let options = TransferOptions {
        target_folder: "/Team/New".into(),
        ..only(OTHER, TransferOptions::default())
    };
    let (plan, mut first) = copy(&from, &to, &options).await;
    assert_eq!(notes(&plan, "/Team").0, Action::Unchanged);
    assert!(first.is_clean(), "{first:#?}");
    first.not_read = vec![OWN.into()];
    let mut both = options.clone();
    both.scope.push(OWN.into());
    let once = retry_of(&first, &both);
    // The next run could read nothing, and must not forget what this one saw.
    let nothing = TargetResult {
        not_read: vec![OWN.into()],
        ..TargetResult::default()
    };
    let twice = retry_of(&nothing, &once);

    let mine = |path: &str| path.to_lowercase().starts_with("/team");
    to.mock.lock().items.retain(|path, _| !mine(path));
    for retry in [once, twice] {
        let listed: Vec<_> = retry.retry.iter().flatten().map(|r| &r.path).collect();
        assert_eq!(listed, ["/Team/New/Sales/Own Source"]);
        let (plan, result) = copy(&from, &to, &retry).await;
        for path in ["/Team", "/Team/New"] {
            let (action, said) = notes(&plan, path);
            assert_eq!(action, Action::Conflict, "{plan:#?}");
            assert!(said.contains("removed since the plan"), "{said}");
        }
        assert!(!result.is_clean());
        assert!(!to.mock.lock().items.keys().any(|path| mine(path)));
    }
}
