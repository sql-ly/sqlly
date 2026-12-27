//! The client and the engine against the mock report server, over real
//! sockets on this machine. Not a check against a real report server.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlly_ssrs::compare::{Side, compare};
use sqlly_ssrs::deploy::{
    ApplyOptions, ExportOptions, Outcome, TargetJob, TargetResult, apply, deploy, export, stage,
};
use sqlly_ssrs::folder::FolderLibrary;
use sqlly_ssrs::library::{Library, Login, ReportServer, Wanted};
use sqlly_ssrs::mock::{Binding, MockAuth, MockOptions, MockServer, connect, seed_demo};
use sqlly_ssrs::plan::{
    Action, OverwritePolicy, Plan, SourceKey, SourceMapping, TargetMapping, TransferOptions, plan,
};
use sqlly_ssrs::report::{InventoryOptions, read_inventory};
use sqlly_ssrs::secret::Secret;
use sqlly_ssrs::server::RemoteServer;
use sqlly_ssrs::{ItemKind, NameValue, Policy, SsrsError};
use tokio_util::sync::CancellationToken;

fn no_cancel() -> CancellationToken {
    CancellationToken::new()
}

async fn server(options: &MockOptions) -> (MockServer, RemoteServer) {
    let mock = MockServer::start(0, options.clone()).await.unwrap();
    let client = connect(&mock, options, "mock");
    (mock, client)
}

async fn seeded() -> (MockServer, RemoteServer) {
    let (mock, client) = server(&MockOptions::default()).await;
    seed_demo(&mut mock.lock());
    (mock, client)
}

async fn empty() -> (MockServer, RemoteServer) {
    server(&MockOptions::default()).await
}

fn how(dir: &tempfile::TempDir) -> ApplyOptions {
    ApplyOptions {
        backup_root: dir.path().join("backups"),
        stop_on_error: false,
        production: false,
        production_confirmed: false,
    }
}

async fn plan_for(
    source: &dyn Library,
    target: &dyn ReportServer,
    options: &TransferOptions,
    mapping: &TargetMapping,
) -> Plan {
    plan(source, target, options, mapping, &no_cancel(), &|_, _| {})
        .await
        .unwrap()
}

async fn run(
    source: &dyn Library,
    target: &dyn ReportServer,
    options: &TransferOptions,
    dir: &tempfile::TempDir,
) -> (Plan, TargetResult) {
    let mapping = TargetMapping::default();
    let made = plan_for(source, target, options, &mapping).await;
    let result = apply(
        source,
        target,
        &made,
        options,
        &mapping,
        &how(dir),
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    (made, result)
}

fn overwrite() -> TransferOptions {
    TransferOptions {
        policy: OverwritePolicy::Overwrite,
        ..TransferOptions::default()
    }
}

#[tokio::test]
async fn every_sign_in_works_and_ntlm_signs_in_once_per_connection() {
    for auth in [
        MockAuth::Anonymous,
        MockAuth::Basic,
        MockAuth::Ntlm,
        MockAuth::Negotiate,
    ] {
        let options = MockOptions {
            auth,
            ..MockOptions::default()
        };
        let (mock, client) = server(&options).await;
        seed_demo(&mut mock.lock());
        for _ in 0..5 {
            assert_eq!(
                client.list().await.unwrap().len(),
                mock.lock().items.len(),
                "{auth:?}"
            );
        }
        if matches!(auth, MockAuth::Ntlm | MockAuth::Negotiate) {
            assert_eq!(mock.lock().handshakes, 1, "{auth:?}");
        }
    }
}

#[tokio::test]
async fn wrong_passwords_and_kerberos_only_servers_are_explained() {
    for auth in [MockAuth::Basic, MockAuth::Ntlm, MockAuth::KerberosOnly] {
        let options = MockOptions {
            auth,
            ..MockOptions::default()
        };
        let mock = MockServer::start(0, options.clone()).await.unwrap();
        let wrong = MockOptions {
            password: "wrong".into(),
            ..options
        };
        let error = connect(&mock, &wrong, "m").list().await.unwrap_err();
        assert!(
            matches!(error, SsrsError::Unauthorized(_)),
            "{auth:?}: {error}"
        );
        assert_eq!(
            error.to_string().contains("Kerberos"),
            auth == MockAuth::KerberosOnly,
            "{error}"
        );
        assert!(!error.to_string().contains("wrong"));
    }
}

#[tokio::test]
async fn export_then_import_gives_the_same_server() {
    let (source_mock, source) = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("export");
    let options = TransferOptions {
        security: true,
        subscriptions: true,
        ..TransferOptions::default()
    };
    let report = export(
        &source,
        &folder,
        &ExportOptions {
            transfer: options.clone(),
            remove_missing: false,
        },
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.missing_logins.len(), 1);
    assert_eq!(
        report.missing_logins[0].key,
        SourceKey::shared("/Data Sources/Sales")
    );
    assert!(folder.join("Sales/Daily Orders.rdl").is_file());

    let library = FolderLibrary::open(&folder).unwrap();
    let (target_mock, target) = empty().await;
    let (made, result) = run(&library, &target, &options, &dir).await;
    assert_eq!(made.count(Action::Create), made.items.len());
    assert!(result.is_clean(), "{result:#?}");
    assert_eq!(result.backup, None, "nothing was replaced");
    assert_eq!(result.missing_logins.len(), 1);
    {
        let (a, b) = (source_mock.lock(), target_mock.lock());
        assert_eq!(a.paths(), b.paths());
        for (key, item) in &a.items {
            assert_eq!(item.content, b.items[key].content, "{key}");
            assert_eq!(item.description, b.items[key].description, "{key}");
            assert_eq!(item.link, b.items[key].link, "{key}");
            assert_eq!(item.mime_type, b.items[key].mime_type, "{key}");
        }
        // The subscription follows the schedule by name and arrives turned off.
        assert_eq!(b.schedules[0].name, a.schedules[0].name);
        assert_eq!(
            b.subscriptions[0].subscription.match_data,
            b.schedules[0].id
        );
        assert!(!b.subscriptions[0].enabled);
    }
    // Doing it again finds nothing to do.
    let (again, _) = run(&library, &target, &overwrite(), &dir).await;
    assert!(!again.has_writes(), "{:#?}", again.items);
}

#[tokio::test]
async fn existing_items_are_kept_by_default() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    target_mock.lock().put(
        "/Sales/Top Customers",
        ItemKind::Report,
        "<Report>theirs</Report>",
    );
    let dir = tempfile::tempdir().unwrap();
    let (made, result) = run(&source, &target, &TransferOptions::default(), &dir).await;
    assert_eq!(made.count(Action::Skip), 1);
    assert_eq!(result.count(Outcome::Skipped), 1);
    let state = target_mock.lock();
    assert_eq!(
        state.get("/Sales/Top Customers").unwrap().content,
        b"<Report>theirs</Report>"
    );
}

#[tokio::test]
async fn overwriting_backs_up_first_and_keeps_data_sources() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let theirs = "<Report>theirs</Report>";
    {
        let mut state = target_mock.lock();
        state.put("/Sales/Top Customers", ItemKind::Report, theirs);
        let own = sqlly_ssrs::DataSourceDefinition {
            connect_string: "Data Source=sql-test".into(),
            ..Default::default()
        };
        state
            .put("/Data Sources/Sales", ItemKind::DataSource, "")
            .source = Some(own);
    }
    let dir = tempfile::tempdir().unwrap();
    let (made, result) = run(&source, &target, &overwrite(), &dir).await;
    assert_eq!(made.count(Action::Update), 1);
    let kept = made
        .items
        .iter()
        .find(|i| i.path == "/Data Sources/Sales")
        .unwrap();
    assert_eq!(kept.action, Action::Skip);
    assert_eq!(result.count(Outcome::Updated), 1, "{result:#?}");

    let backup = FolderLibrary::open(result.backup.as_ref().unwrap()).unwrap();
    let saved = backup.list().await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        &backup.definition(&saved[0]).await.unwrap()[..],
        theirs.as_bytes()
    );

    // The backup puts things back.
    let (_, restored) = run(&backup, &target, &overwrite(), &dir).await;
    assert_eq!(restored.count(Outcome::Updated), 1, "{restored:#?}");
    assert_eq!(
        target_mock
            .lock()
            .get("/Sales/Top Customers")
            .unwrap()
            .content,
        theirs.as_bytes()
    );
}

#[tokio::test]
async fn an_item_changed_since_the_plan_is_a_conflict_not_a_loss() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let path = "/Sales/Top Customers";
    target_mock
        .lock()
        .put(path, ItemKind::Report, "<Report>1</Report>");
    let mapping = TargetMapping::default();
    let made = plan_for(&source, &target, &overwrite(), &mapping).await;
    {
        let mut state = target_mock.lock();
        state.put(path, ItemKind::Report, "<Report>2</Report>");
        // Someone creates one of the planned reports as well.
        state.put(
            "/Finance/Open Invoices",
            ItemKind::Report,
            "<Report>3</Report>",
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let result = apply(
        &source,
        &target,
        &made,
        &overwrite(),
        &mapping,
        &how(&dir),
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    for (path, content) in [
        (path, "<Report>2</Report>"),
        ("/Finance/Open Invoices", "<Report>3</Report>"),
    ] {
        let item = result.items.iter().find(|i| i.path == path).unwrap();
        assert_eq!(item.outcome, Outcome::Conflict, "{item:?}");
        assert_eq!(
            target_mock.lock().get(path).unwrap().content,
            content.as_bytes()
        );
    }
}

#[tokio::test]
async fn nothing_is_replaced_without_a_backup() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    target_mock.lock().put(
        "/Sales/Top Customers",
        ItemKind::Report,
        "<Report>1</Report>",
    );
    let mapping = TargetMapping::default();
    let made = plan_for(&source, &target, &overwrite(), &mapping).await;
    let dir = tempfile::tempdir().unwrap();
    // A file where the backup folder should go.
    std::fs::write(dir.path().join("backups"), "x").unwrap();
    let result = apply(
        &source,
        &target,
        &made,
        &overwrite(),
        &mapping,
        &how(&dir),
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    assert!(result.error.unwrap().to_string().contains("backup failed"));
    assert_eq!(
        target_mock.lock().items.len(),
        2,
        "the folder and the report"
    );
}

#[tokio::test]
async fn one_bad_item_does_not_stop_the_rest_and_can_be_retried() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let bad = "/Finance/Open Invoices";
    target_mock
        .lock()
        .faults
        .insert(format!("CreateCatalogItem {bad}"), "rsInternalError".into());
    target_mock.lock().faults.insert(
        "SetItemParameters /Sales/Daily Orders".into(),
        "rsInternalError".into(),
    );
    let dir = tempfile::tempdir().unwrap();
    let options = TransferOptions::default();
    let (_, result) = run(&source, &target, &options, &dir).await;
    assert_eq!(result.count(Outcome::Failed), 1, "{result:#?}");
    assert_eq!(result.count(Outcome::Partial), 1);
    assert_eq!(result.error, None);

    target_mock.lock().faults.clear();
    let retry = result.retry_options(&options).unwrap();
    let (_, second) = run(&source, &target, &retry, &dir).await;
    assert!(second.is_clean(), "{second:#?}");
    assert!(target_mock.lock().get(bad).is_some());
    let (check, _) = run(&source, &target, &options, &dir).await;
    assert_eq!(
        check.count(Action::Skip) + check.count(Action::Create),
        0,
        "{check:#?}"
    );
}

#[tokio::test]
async fn stop_on_error_leaves_the_rest_alone() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    target_mock
        .lock()
        .faults
        .insert("CreateDataSource".into(), "rsInternalError".into());
    let mapping = TargetMapping::default();
    let options = TransferOptions::default();
    let made = plan_for(&source, &target, &options, &mapping).await;
    let dir = tempfile::tempdir().unwrap();
    let how = ApplyOptions {
        stop_on_error: true,
        ..how(&dir)
    };
    let result = apply(
        &source,
        &target,
        &made,
        &options,
        &mapping,
        &how,
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    assert_eq!(result.count(Outcome::Failed), 1);
    assert!(result.count(Outcome::NotRun) > 5);
    assert!(
        !target_mock
            .lock()
            .log
            .iter()
            .any(|l| l.starts_with("CreateCatalogItem"))
    );
}

#[tokio::test]
async fn a_folder_that_fails_takes_its_contents_with_it() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    target_mock
        .lock()
        .faults
        .insert("CreateFolder /Finance".into(), "rsAccessDenied".into());
    let dir = tempfile::tempdir().unwrap();
    let (_, result) = run(&source, &target, &TransferOptions::default(), &dir).await;
    let below: Vec<_> = result
        .items
        .iter()
        .filter(|i| i.path.starts_with("/Finance/"))
        .collect();
    assert!(below.len() >= 4 && below.iter().all(|i| i.outcome == Outcome::NotRun));
    assert!(target_mock.lock().get("/Sales/Daily Orders").is_some());
}

#[tokio::test]
async fn deploys_to_many_servers_and_a_lost_one_stays_alone() {
    let (_source_mock, source) = seeded().await;
    let dir = tempfile::tempdir().unwrap();
    let options = TransferOptions::default();
    let staged = stage(&source, dir.path(), &options, &no_cancel(), &|_, _, _| {})
        .await
        .unwrap();
    let mut mocks = Vec::new();
    let mut jobs = Vec::new();
    for i in 0..4 {
        let (mock, client) = empty().await;
        let mapping = TargetMapping {
            servers: vec![("sql-prod-01".into(), format!("sql-test-{i}"))],
            ..TargetMapping::default()
        };
        let made = plan_for(staged.library.as_ref(), &client, &options, &mapping).await;
        if i == 1 {
            mock.lock().drop_on = Some("CreateCatalogItem".into());
        }
        jobs.push(TargetJob {
            server: Arc::new(client),
            plan: made,
            mapping,
            how: how(&dir),
        });
        mocks.push(mock);
    }
    let seen = AtomicUsize::new(0);
    let results = deploy(
        staged.library.as_ref(),
        &jobs,
        &options,
        &no_cancel(),
        &|_, _, _, _| {
            seen.fetch_add(1, Ordering::Relaxed);
        },
    )
    .await;
    assert!(seen.load(Ordering::Relaxed) > 0);
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result.error.is_some(), i == 1, "{i}: {result:#?}");
        assert_eq!(result.is_clean(), i != 1);
        let state = mocks[i].lock();
        let source = state
            .get("/Data Sources/Sales")
            .unwrap()
            .source
            .clone()
            .unwrap();
        assert_eq!(
            source.connect_string,
            format!("Data Source=sql-test-{i};Initial Catalog=Sales")
        );
    }
    assert!(results[1].count(Outcome::NotRun) > 0);
    let folder = std::fs::read_dir(dir.path()).unwrap().count();
    drop(staged);
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        folder - 1,
        "staging is removed"
    );
}

#[tokio::test]
async fn production_needs_its_own_yes() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let mapping = TargetMapping::default();
    let options = TransferOptions::default();
    let made = plan_for(&source, &target, &options, &mapping).await;
    let dir = tempfile::tempdir().unwrap();
    let mut how = ApplyOptions {
        production: true,
        ..how(&dir)
    };
    let cancel = no_cancel();
    let refused = apply(
        &source,
        &target,
        &made,
        &options,
        &mapping,
        &how,
        &cancel,
        &|_, _, _| {},
    )
    .await;
    assert!(refused.unwrap_err().to_string().contains("production"));
    assert!(target_mock.lock().items.is_empty());
    how.production_confirmed = true;
    let result = apply(
        &source,
        &target,
        &made,
        &options,
        &mapping,
        &how,
        &cancel,
        &|_, _, _| {},
    )
    .await
    .unwrap();
    assert!(result.is_clean());
}

#[tokio::test]
async fn cancelling_reports_what_was_not_done() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let mapping = TargetMapping::default();
    let options = TransferOptions::default();
    let made = plan_for(&source, &target, &options, &mapping).await;
    let dir = tempfile::tempdir().unwrap();
    let cancel = no_cancel();
    let stop = cancel.clone();
    let result = apply(
        &source,
        &target,
        &made,
        &options,
        &mapping,
        &how(&dir),
        &cancel,
        &move |done, _, _| {
            if done == 3 {
                stop.cancel();
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(result.count(Outcome::Created), 3);
    assert_eq!(result.count(Outcome::NotRun), made.items.len() - 3);
    assert_eq!(target_mock.lock().items.len(), 3);
}

#[tokio::test]
async fn choosing_one_report_brings_what_it_needs_and_can_go_under_a_folder() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let options = TransferOptions {
        scope: vec!["/Sales/West/Daily Orders West".into()],
        target_folder: "/From Prod/Copy".into(),
        ..TransferOptions::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let (_, result) = run(&source, &target, &options, &dir).await;
    assert!(result.is_clean(), "{result:#?}");
    let state = target_mock.lock();
    let link = state
        .get("/From Prod/Copy/Sales/West/Daily Orders West")
        .unwrap();
    assert_eq!(
        link.link.as_deref(),
        Some("/From Prod/Copy/Sales/Daily Orders")
    );
    let report = state.get("/From Prod/Copy/Sales/Daily Orders").unwrap();
    assert!(
        matches!(&report.bindings[0].1, Binding::Shared(Some(p)) if p == "/From Prod/Copy/Data Sources/Sales")
    );
    assert_eq!(
        report.references[0].1.as_deref(),
        Some("/From Prod/Copy/Datasets/Regions")
    );
    assert!(state.get("/From Prod/Copy/Finance").is_none());
}

#[tokio::test]
async fn an_entered_login_reaches_the_server_and_nothing_else() {
    let (_source_mock, source) = seeded().await;
    let (target_mock, target) = empty().await;
    let options = TransferOptions::default();
    let mapping = TargetMapping {
        sources: vec![SourceMapping {
            key: SourceKey::shared("/Data Sources/Sales"),
            connect_string: Some("Data Source=sql-test;Initial Catalog=Sales".into()),
            login: Some(Login {
                user_name: "CONTOSO\\svc_test".into(),
                password: Secret::new("s3cret-value"),
                windows: true,
            }),
        }],
        ..TargetMapping::default()
    };
    let made = plan_for(&source, &target, &options, &mapping).await;
    assert!(made.missing_logins.is_empty());
    let dir = tempfile::tempdir().unwrap();
    let result = apply(
        &source,
        &target,
        &made,
        &options,
        &mapping,
        &how(&dir),
        &no_cancel(),
        &|_, _, _| {},
    )
    .await
    .unwrap();
    let item = target_mock
        .lock()
        .get("/Data Sources/Sales")
        .cloned()
        .unwrap();
    assert_eq!(item.password.as_deref(), Some("s3cret-value"));
    assert_eq!(
        item.source.unwrap().user_name.as_deref(),
        Some("CONTOSO\\svc_test")
    );
    for text in [
        format!("{made:?}"),
        format!("{result:?}"),
        format!("{mapping:?}"),
    ] {
        assert!(!text.contains("s3cret-value"));
    }
}

#[tokio::test]
async fn refused_security_and_subscriptions_are_reported_per_item() {
    let (source_mock, source) = seeded().await;
    {
        let mut state = source_mock.lock();
        let item = state.items.get_mut("/sales/top customers").unwrap();
        item.policies = Some(vec![Policy {
            account: "OLDSERVER\\reports".into(),
            roles: vec!["Browser".into()],
        }]);
        state.subscriptions[0]
            .subscription
            .delivery_settings
            .push(NameValue {
                name: "PASSWORD".into(),
                value: Some("leak".into()),
            });
    }
    let old = MockOptions {
        can_disable_subscriptions: false,
        power_bi: false,
        ..MockOptions::default()
    };
    let (target_mock, target) = server(&old).await;
    let options = TransferOptions {
        security: true,
        subscriptions: true,
        ..TransferOptions::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let (_, result) = run(&source, &target, &options, &dir).await;
    let partial: Vec<_> = result
        .items
        .iter()
        .filter(|i| i.outcome == Outcome::Partial)
        .collect();
    assert_eq!(partial.len(), 2, "{partial:#?}");
    assert!(
        partial
            .iter()
            .any(|i| i.messages[0].to_string().contains("OLDSERVER"))
    );
    assert!(partial.iter().any(|i| {
        i.messages[0]
            .to_string()
            .contains("cannot turn a subscription off")
    }));
    let state = target_mock.lock();
    assert!(
        state.subscriptions.is_empty(),
        "never left running by surprise"
    );
    assert!(!format!("{:?}", state.subscriptions).contains("leak"));
}

#[tokio::test]
async fn power_bi_files_travel_and_older_servers_say_no() {
    let (source_mock, source) = empty().await;
    let small = b"PK small".to_vec();
    let large: Vec<u8> = (0..26 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    {
        let mut state = source_mock.lock();
        state
            .put("/BI/Small", ItemKind::PowerBiReport, small.clone())
            .description = "S".into();
        state.put("/BI/Large", ItemKind::PowerBiReport, large.clone());
        state.put("/BI/Bob's 50%.xlsx", ItemKind::ExcelWorkbook, "PK x");
        state.put("/BI/Kpi", ItemKind::Kpi, r#"{"Values":{"Value":1}}"#);
    }
    let (target_mock, target) = empty().await;
    let dir = tempfile::tempdir().unwrap();
    let (_, result) = run(&source, &target, &TransferOptions::default(), &dir).await;
    assert!(result.is_clean(), "{result:#?}");
    {
        let state = target_mock.lock();
        assert_eq!(state.get("/BI/Small").unwrap().content, small);
        assert_eq!(state.get("/BI/Small").unwrap().description, "S");
        assert!(state.get("/BI/Large").unwrap().content == large);
        assert!(state.get("/BI/Bob's 50%.xlsx").is_some());
    }
    let old = MockOptions {
        power_bi: false,
        ..MockOptions::default()
    };
    let (_old_mock, old_target) = server(&old).await;
    let made = plan_for(
        &source,
        &old_target,
        &TransferOptions::default(),
        &TargetMapping::default(),
    )
    .await;
    assert_eq!(made.count(Action::Conflict), 4);
    assert!(
        made.items
            .iter()
            .any(|i| i.notes.iter().any(|n| n.to_string().contains("REST")))
    );
}

#[tokio::test]
async fn inventory_and_compare_work_on_a_server() {
    let (mock, source) = seeded().await;
    let options = InventoryOptions {
        subscriptions: true,
        ..InventoryOptions::default()
    };
    let inventory = read_inventory(&source, &options, &no_cancel(), &|_, _| {})
        .await
        .unwrap();
    let daily = inventory
        .entries
        .iter()
        .find(|e| e.path == "/Sales/Daily Orders")
        .unwrap();
    assert_eq!(daily.datasets[0].database.as_deref(), Some("Sales"));
    assert_eq!(
        daily.subscriptions[0].shared_schedule.as_deref(),
        Some("Every weekday 07:00")
    );
    let west = inventory
        .entries
        .iter()
        .find(|e| e.kind == ItemKind::LinkedReport)
        .unwrap();
    assert_eq!(
        west.datasets, daily.datasets,
        "a linked report runs its target's queries"
    );

    let (other_mock, other) = seeded().await;
    other_mock.lock().items.remove("/images/logo.png");
    other_mock
        .lock()
        .items
        .get_mut("/sales/daily orders")
        .unwrap()
        .description = "changed".into();
    let rows = compare(
        &source,
        &other,
        &[],
        Wanted::default(),
        &no_cancel(),
        &|_, _| {},
    )
    .await
    .unwrap();
    let odd: Vec<_> = rows
        .iter()
        .filter(|r| r.side != Side::Same)
        .map(|r| (r.path.as_str(), r.side))
        .collect();
    assert_eq!(
        odd,
        [
            ("/Images/logo.png", Side::OnlyLeft),
            ("/Sales/Daily Orders", Side::Different)
        ]
    );
    assert!(
        !mock
            .lock()
            .log
            .iter()
            .any(|l| l.starts_with("Set") || l.starts_with("Create"))
    );
}
