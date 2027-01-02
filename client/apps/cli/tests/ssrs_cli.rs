//! `sqlly-cli ssrs` end to end against mock report servers. Nothing here
//! touches the credential store: the password comes from the environment.

mod own_audit_folder;

use std::path::{Path, PathBuf};
use std::process::Output;

use sqlly_ssrs::mock::{MockOptions, MockServer, seed_demo};

struct Bench {
    dir: tempfile::TempDir,
    source: MockServer,
    first: MockServer,
    live: MockServer,
}

/// Keeps everything in `home`. Windows takes the profile folder from the
/// system and not from the environment, so there only the last one counts.
fn command(home: &Path, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sqlly-cli"));
    command
        .args(args)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("SQLLY_REPORT_PASSWORD", "correct horse")
        .env("SQLLY_REPORT_SERVERS_DIR", kept(home));
    command
}

fn kept(home: &Path) -> PathBuf {
    home.join("report servers")
}

/// Runs off the runtime's threads, so the mocks can answer meanwhile.
async fn cli(home: &Path, args: &[&str]) -> Output {
    let output = command(home, args).output().await;
    output.expect("sqlly-cli runs")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl Bench {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("a folder");
        let mut servers = Vec::new();
        for (name, environment) in [("source", "dev"), ("first", "test"), ("live", "production")] {
            let server = MockServer::start(0, MockOptions::default())
                .await
                .expect("the mock starts");
            let added = cli(
                dir.path(),
                &[
                    "ssrs",
                    "servers",
                    "add",
                    name,
                    "--url",
                    &server.url(),
                    "--user",
                    "CORP\\ada",
                    "--environment",
                    environment,
                    "--allow-http-sign-in",
                ],
            )
            .await;
            assert!(added.status.success(), "{}", text(&added));
            servers.push(server);
        }
        let [source, first, live] = <[MockServer; 3]>::try_from(servers).ok().expect("three");
        seed_demo(&mut source.lock());
        Self {
            dir,
            source,
            first,
            live,
        }
    }

    async fn ok(&self, args: &[&str]) -> String {
        let output = cli(self.dir.path(), args).await;
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }

    async fn refused(&self, args: &[&str]) -> String {
        let output = cli(self.dir.path(), args).await;
        assert!(!output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }
}

fn paths(server: &MockServer) -> Vec<String> {
    server
        .lock()
        .paths()
        .into_iter()
        .map(String::from)
        .collect()
}

fn names_in(folder: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut names: Vec<_> = entries
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The saved servers, the backups and the copies a run works from. Without
/// this, tests end up in the profile of whoever runs them.
#[tokio::test(flavor = "multi_thread")]
async fn one_variable_moves_every_folder() {
    let bench = Bench::new().await;
    let folder = kept(bench.dir.path());
    assert_eq!(names_in(&folder), ["report-servers.json"]);

    let report = sqlly_ssrs::ItemKind::Report;
    bench
        .first
        .lock()
        .put(DAILY, report, rdl("SELECT 1 AS One"));
    bench.first.lock().hold_after = Some("CreateFolder".into());
    let copy = [
        "ssrs",
        "copy",
        "--from",
        "source",
        "--to",
        "first",
        "--write",
        "--overwrite",
    ];
    let mut child = started(&bench, &copy).await;
    // It is still at work, so its copies are there.
    let staging = names_in(&folder.join("report-staging"));
    assert!(
        staging.len() == 1 && staging[0].starts_with("stage-"),
        "{staging:?}"
    );
    assert_eq!(names_in(&folder.join("report-backups")).len(), 1);
    child.kill().await.expect("killed");

    // And nothing went where it would have gone without the variable.
    assert_eq!(names_in(bench.dir.path()), ["report servers"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn export_import_and_compare() {
    let bench = Bench::new().await;
    let folder = bench.dir.path().join("reports");
    let to = folder.to_str().expect("plain path");

    let out = bench.ok(&["ssrs", "export", "source", "--to", to]).await;
    assert!(
        out.contains("/Data Sources/Sales"),
        "login to re-enter: {out}"
    );
    assert!(folder.join("Sales/Daily Orders.rdl").is_file());

    // Without --write it is only a plan.
    bench
        .ok(&["ssrs", "import", "--from", to, "--to", "first"])
        .await;
    assert!(paths(&bench.first).is_empty());

    bench
        .ok(&["ssrs", "import", "--from", to, "--to", "first", "--write"])
        .await;
    assert_eq!(paths(&bench.first), paths(&bench.source));
    bench
        .ok(&["ssrs", "compare", "source", "first", "--check"])
        .await;

    bench.first.lock().put(
        "/Sales/Top Customers",
        sqlly_ssrs::ItemKind::Report,
        "<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\"/>",
    );
    let out = bench
        .refused(&["ssrs", "compare", to, "first", "--check"])
        .await;
    assert!(out.contains("/Sales/Top Customers"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_to_many_guards_production() {
    let bench = Bench::new().await;
    let deploy = [
        "ssrs", "deploy", "--from", "source", "--to", "first", "--to", "live",
    ];

    let mut write = deploy.to_vec();
    write.push("--write");
    let out = bench.refused(&write).await;
    assert!(out.contains("production"), "{out}");
    assert!(paths(&bench.live).is_empty());

    write.extend(["--confirm-production", "live"]);
    bench.ok(&write).await;
    assert_eq!(paths(&bench.first), paths(&bench.source));
    assert_eq!(paths(&bench.live), paths(&bench.source));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_server_is_retried_from_the_saved_result() {
    let bench = Bench::new().await;
    let point_first_at = async |url: &str| {
        bench
            .ok(&["ssrs", "servers", "add", "first", "--update", "--url", url])
            .await;
    };
    // Nothing listens on the discard port.
    point_first_at("http://127.0.0.1:9/ReportServer").await;
    let run = bench.dir.path().join("run.json");
    let run = run.to_str().expect("plain path");
    let deploy = [
        "ssrs",
        "deploy",
        "--from",
        "source",
        "--to",
        "first",
        "--to",
        "live",
        "--write",
        "--confirm-production",
        "live",
    ];
    let mut save = deploy.to_vec();
    save.extend(["--save-result", run]);
    bench.refused(&save).await;
    assert_eq!(paths(&bench.live), paths(&bench.source));
    assert!(paths(&bench.first).is_empty());

    point_first_at(&bench.first.url()).await;
    let mut retry = deploy.to_vec();
    retry.extend(["--retry", run]);
    let out = bench.ok(&retry).await;
    assert!(
        out.contains("live: nothing to retry"),
        "it had finished: {out}"
    );
    // Nothing had been written at the old address, so nothing is missing here.
    assert_eq!(paths(&bench.first), paths(&bench.source));

    // Now something has, and another address may be another server.
    let empty = MockServer::start(0, MockOptions::default()).await;
    let empty = empty.expect("the mock starts");
    point_first_at(&empty.url()).await;
    let out = bench.refused(&retry).await;
    assert!(out.contains("--accept-new-address"), "{out}");
    assert!(paths(&empty).is_empty(), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn copy_leaves_changed_items_alone_unless_told() {
    let bench = Bench::new().await;
    let path = "/Finance/Open Invoices";
    let mine = "<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\"><Description>mine</Description></Report>";
    bench
        .first
        .lock()
        .put(path, sqlly_ssrs::ItemKind::Report, mine);
    let content = || {
        let state = bench.first.lock();
        String::from_utf8_lossy(&state.get(path).expect("there").content).into_owned()
    };
    let copy = [
        "ssrs", "copy", "--from", "source", "--to", "first", "--write",
    ];
    bench.ok(&copy).await;
    assert!(content().contains("mine"));

    let backups = bench.dir.path().join("backups");
    let mut replace = copy.to_vec();
    replace.extend([
        "--overwrite",
        "--backup-dir",
        backups.to_str().expect("plain"),
    ]);
    bench.ok(&replace).await;
    assert!(!content().contains("mine"));
    let saved = std::fs::read_dir(&backups)
        .expect("backups")
        .filter_map(Result::ok)
        .any(|run| run.path().join("Finance/Open Invoices.rdl").is_file());
    assert!(saved, "what was replaced is kept");

    let out = bench
        .refused(&["ssrs", "copy", "--from", "source", "--to", "source"])
        .await;
    assert!(out.contains("source itself"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn questions_about_reports() {
    let bench = Bench::new().await;
    let out = bench
        .ok(&["ssrs", "impact", "source", "--object", "dbo.Orders"])
        .await;
    assert!(
        out.contains("Uses it") && out.contains("/Sales/Daily Orders"),
        "{out}"
    );
    assert!(
        out.contains("/Sales/Order Search") && !out.contains("/Finance/Open Invoices"),
        "{out}"
    );
    let out = bench.ok(&["--json", "ssrs", "inventory", "source"]).await;
    assert!(out.contains("GetTopCustomers"), "{out}");
    bench.ok(&["ssrs", "readiness", "source"]).await;
    let out = bench.refused(&["ssrs", "inventory", "nowhere"]).await;
    assert!(out.contains("nowhere"), "{out}");
}

fn saved(list: &str, name: &str) -> serde_json::Value {
    let list: serde_json::Value = serde_json::from_str(list).expect("JSON");
    let servers = list["data"].as_array().expect("a list");
    let found = servers.iter().find(|s| s["name"] == name);
    found.expect("saved").clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_a_server_again_keeps_what_is_not_named() {
    let bench = Bench::new().await;
    let live = async || {
        saved(
            &bench.ok(&["--json", "ssrs", "servers", "list"]).await,
            "live",
        )
    };
    let before = live().await;
    let url = bench.live.url();
    let mut add = vec![
        "ssrs",
        "servers",
        "add",
        "live",
        "--url",
        &url,
        "--user",
        "CORP\\bob",
    ];
    let out = bench.refused(&add).await;
    assert!(out.contains("--update"), "{out}");
    assert_eq!(live().await, before);

    add.push("--update");
    bench.ok(&add).await;
    let mut expected = before;
    expected["userName"] = "CORP\\bob".into();
    assert_eq!(live().await, expected, "still production, still http");

    let mut leave = vec![
        "ssrs",
        "servers",
        "add",
        "live",
        "--update",
        "--environment",
        "test",
    ];
    let out = bench.refused(&leave).await;
    assert!(out.contains("--leave-production"), "{out}");
    assert_eq!(live().await, expected);
    leave.push("--leave-production");
    bench.ok(&leave).await;
    assert_eq!(live().await["environment"], "TEST");
}

fn rdl(sql: &str) -> String {
    format!(
        "<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\"><DataSources><DataSource Name=\"Own\"><ConnectionProperties><DataProvider>SQL</DataProvider><ConnectString>Data Source=a;Initial Catalog=Sales</ConnectString></ConnectionProperties></DataSource></DataSources><DataSets><DataSet Name=\"D\"><Query><DataSourceName>Own</DataSourceName><CommandText>{sql}</CommandText></Query></DataSet></DataSets></Report>"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn impact_says_what_it_does_not_know() {
    let bench = Bench::new().await;
    {
        let mut state = bench.source.lock();
        let report = sqlly_ssrs::ItemKind::Report;
        state.put("/Odd/Calls", report, rdl("EXEC dbo.LoadTotals"));
        state.put("/Odd/Broken", report, rdl("SELCT Id FRM dbo.Orders"));
        state.put("/Odd/Reads", report, rdl("SELECT Id FROM dbo.TotalsView"));
        state.put("/Odd/Board", sqlly_ssrs::ItemKind::PowerBiReport, "x");
    }
    let out = bench
        .ok(&["ssrs", "impact", "source", "--object", "dbo.Nowhere"])
        .await;
    assert!(!out.contains("No report uses"), "{out}");
    let (told, searched) = out.split_once("Not searched").expect("a list");
    assert!(told.contains("Cannot tell"), "{out}");
    for path in ["/Odd/Calls", "/Odd/Broken"] {
        assert!(told.contains(path), "{path}: {out}");
    }
    assert!(searched.contains("/Odd/Board"), "{out}");
    assert!(searched.contains("could be a view on dbo.Nowhere"), "{out}");
    assert!(searched.contains("--connection"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_cannot_be_kept_stops_the_run_before_it_writes() {
    let bench = Bench::new().await;
    let file = bench.dir.path().join("no such folder").join("run.json");
    // A file where the folder should be, so that it cannot be made either.
    std::fs::write(bench.dir.path().join("no such folder"), "").expect("written");
    bench
        .refused(&[
            "ssrs",
            "copy",
            "--from",
            "source",
            "--to",
            "first",
            "--write",
            "--save-result",
            file.to_str().expect("plain path"),
        ])
        .await;
    assert!(paths(&bench.first).is_empty(), "written without a record");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_round_that_fails_does_not_hide_the_ones_before_it() {
    let bench = Bench::new().await;
    let refuse = |server: &MockServer, path: &str| {
        let what = format!("CreateCatalogItem {path}");
        server
            .lock()
            .faults
            .insert(what, "rsInternalError".to_owned());
    };
    refuse(&bench.first, "/Sales/Daily Orders");
    refuse(&bench.live, "/Finance/Open Invoices");
    let run = bench.dir.path().join("run.json");
    let run = run.to_str().expect("plain path");
    let to = ["--to", "first", "--to", "live", "--write"];
    let confirm = ["--confirm-production", "live"];
    let mut deploy = vec!["ssrs", "deploy", "--from", "source"];
    deploy.extend(to);
    deploy.extend(confirm);
    let mut first_run = deploy.clone();
    first_run.extend(["--save-result", run]);
    bench.refused(&first_run).await;

    bench.first.lock().faults.clear();
    bench.live.lock().faults.clear();
    bench.source.lock().drop_on = Some("GetItemDefinition /Finance/Open Invoices".into());
    let mut retry = deploy.clone();
    retry.extend(["--retry", run]);
    let out = bench.refused(&retry).await;
    // The report and the linked one that shows it.
    assert!(out.contains("first: 2 created"), "{out}");
    assert!(paths(&bench.first).contains(&"/Sales/Daily Orders".to_owned()));

    // The file knows both: one is done, the other still has its item to do.
    bench.source.lock().drop_on = None;
    let out = bench.ok(&retry).await;
    assert!(out.contains("first: nothing to retry"), "{out}");
    assert!(out.contains("live: 1 created"), "{out}");
}

fn writes(server: &MockServer) -> Vec<String> {
    let state = server.lock();
    let all = state.log.iter();
    all.filter(|l| l.starts_with("Create") || l.starts_with("Set"))
        .cloned()
        .collect()
}

/// A command that has come to the write `first` holds back the answer of, and
/// cannot get any further.
async fn started(bench: &Bench, args: &[&str]) -> tokio::process::Child {
    let held = bench.first.lock().hold_after.clone().expect("a write");
    let mut child = command(bench.dir.path(), args)
        .kill_on_drop(true)
        .spawn()
        .expect("sqlly-cli runs");
    let arrives = async {
        while !writes(&bench.first).iter().any(|w| w.starts_with(&held)) {
            let ended = child.try_wait().expect("a child");
            assert!(ended.is_none(), "it ended before {held}: {ended:?}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    // Only a limit for when something is broken.
    tokio::time::timeout(std::time::Duration::from_secs(120), arrives)
        .await
        .expect("the write");
    child
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_was_killed_leaves_a_record() {
    let bench = Bench::new().await;
    let run = bench.dir.path().join("run.json");
    let path = run.to_str().expect("plain path");
    let copy = [
        "ssrs", "copy", "--from", "source", "--to", "first", "--write",
    ];
    // The first thing written is a folder. The server makes it, and its answer
    // never comes, so the command cannot get any further until it is killed.
    bench.first.lock().hold_after = Some("CreateFolder".into());
    let mut args = copy.to_vec();
    args.extend(["--save-result", path]);
    let mut child = started(&bench, &args).await;
    // The write is there and not answered. The record has to be there by now.
    let record = std::fs::read_to_string(&run).expect("a record before the first write");
    assert!(record.contains("\"unknown\""), "{record}");
    let ended = child.try_wait().expect("a child");
    assert!(ended.is_none(), "it still waits for the answer: {ended:?}");
    child.kill().await.expect("killed");
    let before = writes(&bench.first);
    assert_eq!(before.len(), 1, "{before:?}");
    bench.first.lock().hold_after = None;

    let mut retry = copy.to_vec();
    retry.extend(["--retry", path]);
    bench.ok(&retry).await;
    assert_eq!(paths(&bench.first), paths(&bench.source));
    let mut created = writes(&bench.first);
    created.retain(|l| l.starts_with("Create"));
    let total = created.len();
    created.sort();
    created.dedup();
    assert_eq!(created.len(), total, "something was created twice");
    let out = bench.ok(&retry).await;
    assert!(out.contains("Nothing to retry"), "{out}");
}

/// Every command is a process of its own, so a retry knows only the file.
struct Retry {
    bench: Bench,
    file: String,
}

impl Retry {
    async fn new() -> Self {
        let bench = Bench::new().await;
        let file = bench.dir.path().join("run.json");
        let file = file.to_str().expect("plain path").to_owned();
        Self { bench, file }
    }

    async fn copy(&self, more: &[&str]) -> Output {
        let mut args = vec!["ssrs", "copy", "--from", "source", "--to", "first"];
        args.push("--write");
        args.extend(more);
        cli(self.bench.dir.path(), &args).await
    }

    /// The first run, killed when `first` has done `step` and not said so.
    async fn killed_after(&self, step: &str, more: &[&str]) {
        self.bench.first.lock().hold_after = Some(step.to_owned());
        let mut args = vec!["ssrs", "copy", "--from", "source", "--to", "first"];
        args.extend(["--write", "--save-result", &self.file]);
        args.extend(more);
        let mut child = started(&self.bench, &args).await;
        child.kill().await.expect("killed");
        self.bench.first.lock().hold_after = None;
    }

    async fn first(&self, more: &[&str]) {
        let mut args = more.to_vec();
        args.extend(["--save-result", &self.file]);
        let output = self.copy(&args).await;
        assert!(!output.status.success(), "{}", text(&output));
        self.bench.first.lock().drop_on = None;
        self.bench.first.lock().drop_after = None;
    }

    async fn again(&self) -> (bool, String) {
        let output = self.copy(&["--retry", &self.file]).await;
        (output.status.success(), text(&output))
    }
}

const DAILY: &str = "/Sales/Daily Orders";

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_leaves_running_subscriptions_on() {
    let run = Retry::new().await;
    seed_demo(&mut run.bench.first.lock());
    let report = sqlly_ssrs::ItemKind::Report;
    let old = rdl("SELECT 1 AS One");
    run.bench.first.lock().put(DAILY, report, old);
    run.bench.first.lock().drop_on = Some(format!("SetItemDataSources {DAILY}"));
    run.first(&["--overwrite", "--subscriptions"]).await;
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    assert!(run.bench.first.lock().subscriptions[0].enabled, "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_turns_off_what_the_first_run_left_on() {
    let run = Retry::new().await;
    let lost = "DisableSubscription|DeleteSubscription";
    run.bench.first.lock().drop_on = Some(lost.into());
    run.first(&["--subscriptions"]).await;
    assert!(run.bench.first.lock().subscriptions[0].enabled);
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    let state = run.bench.first.lock();
    assert_eq!(state.subscriptions.len(), 1);
    assert!(!state.subscriptions[0].enabled, "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_does_not_grow_to_the_whole_folder() {
    let run = Retry::new().await;
    run.bench.first.lock().drop_on = Some("CreateFolder /Sales".into());
    run.first(&["--path", "/Sales/Top Customers"]).await;
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    let there = paths(&run.bench.first);
    assert!(there.contains(&"/Sales/Top Customers".to_owned()), "{out}");
    assert!(!there.contains(&DAILY.to_owned()), "{there:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_goes_on_without_a_deleted_item() {
    let run = Retry::new().await;
    for path in [DAILY, "/Finance/Open Invoices"] {
        let what = format!("CreateCatalogItem {path}");
        let mut state = run.bench.first.lock();
        state.faults.insert(what, "rsInternalError".into());
    }
    run.first(&[]).await;
    run.bench.first.lock().faults.clear();
    let gone = "/finance/open invoices";
    run.bench.source.lock().items.remove(gone);
    let (ok, out) = run.again().await;
    assert!(!ok && out.contains("no longer at the source"), "{out}");
    assert!(paths(&run.bench.first).contains(&DAILY.to_owned()), "{out}");
}

/// The first write never arrived, so the item is what it was before.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_knows_an_untouched_item() {
    let run = Retry::new().await;
    let report = sqlly_ssrs::ItemKind::Report;
    let old = rdl("SELECT 1 AS One").replace("Data Source=a;", "Data Source=a;Password=hunter2;");
    run.bench.first.lock().put(DAILY, report, old);
    let write = format!("SetItemDefinition {DAILY}|CreateCatalogItem {DAILY}");
    run.bench.first.lock().drop_on = Some(write);
    run.first(&["--overwrite"]).await;
    let kept = std::fs::read_to_string(&run.file).expect("a result");
    assert!(kept.contains("\"unknown\"") && !kept.contains("hunter2"));
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    let state = run.bench.first.lock();
    let item = state.get(DAILY).expect("there");
    assert!(String::from_utf8_lossy(&item.content).contains("dbo.Orders"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_portal_that_refuses_is_reported_and_does_not_stop_the_reports() {
    let run = Retry::new().await;
    run.bench.source.lock().rest_failures = vec![("GET System".into(), usize::MAX, 403)];
    run.first(&[]).await;
    assert!(paths(&run.bench.first).contains(&DAILY.to_owned()));
    let (ok, out) = run.again().await;
    assert!(!ok && out.contains("web portal"), "{out}");
}

/// Leaves `DAILY` to be done, and everything else finished.
async fn one_left() -> Retry {
    let run = Retry::new().await;
    let step = format!("CreateCatalogItem {DAILY}");
    let code = "rsInternalError".to_owned();
    run.bench.first.lock().faults.insert(step, code);
    run.first(&[]).await;
    run.bench.first.lock().faults.clear();
    run
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_with_another_source_or_target_is_refused() {
    let run = one_left().await;
    let file = run.file.as_str();
    let retry = async |from: &str, to: &str| {
        run.bench
            .refused(&[
                "ssrs",
                "copy",
                "--from",
                from,
                "--to",
                to,
                "--write",
                "--confirm-production",
                "live",
                "--retry",
                file,
            ])
            .await
    };
    let before = writes(&run.bench.first);
    // Compared with itself everything would be unchanged, and the run finished.
    let out = retry("first", "first").await;
    assert!(out.contains("the earlier run was from source"), "{out}");
    seed_demo(&mut run.bench.live.lock());
    let out = retry("live", "first").await;
    assert!(out.contains("the earlier run was from source"), "{out}");
    let out = retry("source", "live").await;
    assert!(out.contains("nothing about live"), "{out}");

    // The same names, pointing somewhere else.
    let live = run.bench.live.url();
    let old = run.bench.source.url();
    let point = async |name: &str, url: &str| {
        let add = ["ssrs", "servers", "add", name, "--update", "--url", url];
        run.bench.ok(&add).await;
    };
    point("source", &live).await;
    let out = retry("source", "first").await;
    assert!(out.contains("--accept-new-address"), "{out}");
    point("source", &old.replace("http://", "https://")).await;
    let out = retry("source", "first").await;
    assert!(out.contains("https://"), "{out}");
    point("source", &old).await;
    assert_eq!(writes(&run.bench.first), before, "something was written");

    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    assert_eq!(paths(&run.bench.first), paths(&run.bench.source));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_place_under_a_new_address_has_to_be_said() {
    let run = one_left().await;
    // The same server under another name for this machine.
    let url = run.bench.first.url().replace("127.0.0.1", "localhost");
    let add = ["ssrs", "servers", "add", "first", "--update", "--url", &url];
    run.bench.ok(&add).await;
    let (ok, out) = run.again().await;
    assert!(!ok && out.contains("--accept-new-address"), "{out}");
    let more = ["--retry", run.file.as_str(), "--accept-new-address"];
    let output = run.copy(&more).await;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(paths(&run.bench.first), paths(&run.bench.source));
}

/// The definition looks finished. Whether its data sources arrived cannot be
/// read back, so they are sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_in_a_new_process_sets_data_sources_again() {
    let step = format!("SetItemDataSources {DAILY}");
    let sent = |run: &Retry| {
        writes(&run.bench.first)
            .iter()
            .filter(|w| **w == step)
            .count()
    };
    for killed in [true, false] {
        let run = Retry::new().await;
        if killed {
            run.killed_after(&format!("CreateCatalogItem {DAILY}"), &[])
                .await;
            assert_eq!(sent(&run), 0);
        } else {
            run.bench.first.lock().drop_after = Some(step.clone());
            run.first(&[]).await;
            assert_eq!(sent(&run), 1);
        }
        let before = sent(&run);
        let (ok, out) = run.again().await;
        assert!(ok, "{out}");
        assert_eq!(sent(&run), before + 1, "killed: {killed}: {out}");
        let (ok, out) = run.again().await;
        assert!(ok && out.contains("Nothing to retry"), "{out}");
    }
}

fn permissions(who: &str) -> Option<Vec<sqlly_ssrs::Policy>> {
    Some(vec![sqlly_ssrs::Policy {
        account: who.into(),
        roles: vec!["Browser".into()],
    }])
}

fn set_permissions(server: &MockServer, path: &str, who: &str) {
    let mut state = server.lock();
    let item = state.items.get_mut(&path.to_lowercase()).expect("there");
    item.policies = permissions(who);
}

fn permissions_of(server: &MockServer, path: &str) -> Option<Vec<sqlly_ssrs::Policy>> {
    server.lock().get(path).expect("there").policies.clone()
}

const PAYROLL: &str = "CORP\\Payroll";

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_run_does_not_leave_a_folder_open_to_everybody() {
    let run = Retry::new().await;
    set_permissions(&run.bench.source, "/Finance", PAYROLL);
    run.killed_after("CreateFolder /Finance", &["--security"])
        .await;
    assert_eq!(permissions_of(&run.bench.first, "/Finance"), None);
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    assert_eq!(
        permissions_of(&run.bench.first, "/Finance"),
        permissions(PAYROLL),
        "{out}"
    );
    assert_eq!(paths(&run.bench.first), paths(&run.bench.source));
}

/// Somebody has set permissions of their own on it meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_other_permissions_is_named_and_not_called_finished() {
    let run = Retry::new().await;
    set_permissions(&run.bench.source, "/Finance", PAYROLL);
    run.killed_after("CreateFolder /Finance", &["--security"])
        .await;
    let other = "CORP\\Everyone";
    set_permissions(&run.bench.first, "/Finance", other);
    for _ in 0..2 {
        let (ok, out) = run.again().await;
        assert!(!ok, "{out}");
        assert!(out.contains("does not have the permissions"), "{out}");
        assert_eq!(
            permissions_of(&run.bench.first, "/Finance"),
            permissions(other)
        );
    }
}

/// Killed between the definition of a report and all that follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_run_finishes_every_step_after_a_definition() {
    let run = Retry::new().await;
    set_permissions(&run.bench.source, DAILY, PAYROLL);
    {
        let mut state = run.bench.source.lock();
        let item = state.items.get_mut(&DAILY.to_lowercase()).expect("there");
        item.hidden = true;
        item.description = "for the night shift".into();
        assert!(!item.parameters.is_empty(), "something to lose");
        item.parameters[0].prompt = Some("Which day?".into());
    }
    let more = ["--security", "--subscriptions"];
    run.killed_after(&format!("CreateCatalogItem {DAILY}"), &more)
        .await;
    assert_eq!(permissions_of(&run.bench.first, DAILY), None);
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    let (from, to) = (run.bench.source.lock(), run.bench.first.lock());
    let (a, b) = (
        from.get(DAILY).expect("there"),
        to.get(DAILY).expect("there"),
    );
    assert_eq!(a.policies, b.policies, "{out}");
    assert_eq!((a.hidden, &a.description), (b.hidden, &b.description));
    assert_eq!(a.parameters, b.parameters);
    assert_eq!(format!("{:?}", a.references), format!("{:?}", b.references));
    let copied = to
        .subscriptions
        .iter()
        .filter(|s| s.subscription.report == DAILY);
    let wanted = from
        .subscriptions
        .iter()
        .filter(|s| s.subscription.report == DAILY && !s.subscription.data_driven);
    let (copied, wanted) = (copied.count(), wanted.count());
    assert!(
        wanted > 0 && copied == wanted,
        "{copied} of {wanted}: {out}"
    );
    assert!(to.subscriptions.iter().all(|s| !s.enabled), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_does_not_mix_two_versions_of_the_source() {
    for killed in [false, true] {
        let run = if killed {
            let run = Retry::new().await;
            run.killed_after(&format!("CreateCatalogItem {DAILY}"), &[])
                .await;
            run
        } else {
            one_left().await
        };
        {
            let mut state = run.bench.source.lock();
            let item = state.items.get_mut(&DAILY.to_lowercase()).expect("there");
            let old = String::from_utf8_lossy(&item.content).into_owned();
            item.content = old.replace("dbo.Orders", "dbo.NewOrders").into_bytes();
        }
        let has_new = || {
            let state = run.bench.first.lock();
            state
                .get(DAILY)
                .is_some_and(|i| String::from_utf8_lossy(&i.content).contains("NewOrders"))
        };
        // Every time, not only the first.
        for _ in 0..2 {
            let (ok, out) = run.again().await;
            assert!(!ok && out.contains("changed at the source"), "{out}");
            assert!(
                !out.contains("somebody") && !out.contains("Somebody"),
                "{out}"
            );
            assert!(!has_new(), "{out}");
        }
        let more = ["--retry", run.file.as_str(), "--use-current-source"];
        let output = run.copy(&more).await;
        let out = text(&output);
        assert!(output.status.success(), "killed: {killed}: {out}");
        assert!(
            has_new() && out.contains("this is the current version"),
            "{out}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_runs_cannot_use_one_record_at_a_time() {
    let run = Retry::new().await;
    run.bench.first.lock().hold_after = Some("CreateFolder".into());
    let mut args = vec!["ssrs", "copy", "--from", "source", "--to", "first"];
    args.extend(["--write", "--save-result", &run.file]);
    let mut child = started(&run.bench, &args).await;
    let kept = std::fs::read_to_string(&run.file).expect("a record");

    let mut other = vec![
        "ssrs", "copy", "--from", "source", "--to", "live", "--write",
    ];
    other.extend(["--confirm-production", "live"]);
    for with in ["--save-result", "--retry"] {
        let mut other = other.clone();
        if with == "--retry" {
            other[5] = "first";
        }
        other.extend([with, &run.file]);
        let out = run.bench.refused(&other).await;
        assert!(out.contains("another run is using"), "{with}: {out}");
    }
    assert!(paths(&run.bench.live).is_empty());
    let now = std::fs::read_to_string(&run.file).expect("a record");
    assert_eq!(now, kept, "the other run's entry");

    // The lock goes with the process.
    child.kill().await.expect("killed");
    run.bench.first.lock().hold_after = None;
    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_does_not_replace_the_record_of_an_unfinished_one() {
    let run = one_left().await;
    let kept = std::fs::read_to_string(&run.file).expect("a record");
    let output = run.copy(&["--save-result", &run.file]).await;
    let out = text(&output);
    assert!(!output.status.success() && out.contains("--retry"), "{out}");
    let now = std::fs::read_to_string(&run.file).expect("a record");
    assert_eq!(now, kept);
    assert!(
        !paths(&run.bench.first).contains(&DAILY.to_owned()),
        "{out}"
    );

    let (ok, out) = run.again().await;
    assert!(ok, "{out}");
    // Finished, so there is nothing to lose.
    let output = run.copy(&["--save-result", &run.file]).await;
    assert!(output.status.success(), "{}", text(&output));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_warning_moves_to_the_new_record() {
    for left in [true, false] {
        let run = Retry::new().await;
        run.bench.source.lock().rest_failures = vec![("GET System".into(), usize::MAX, 403)];
        if left {
            let step = format!("CreateCatalogItem {DAILY}");
            let mut state = run.bench.first.lock();
            state.faults.insert(step, "rsInternalError".into());
        }
        run.first(&[]).await;
        run.bench.first.lock().faults.clear();
        let new = format!("{}.new", run.file);
        let output = run
            .copy(&["--retry", &run.file, "--save-result", &new])
            .await;
        let out = text(&output);
        assert!(
            !output.status.success() && out.contains("web portal"),
            "{out}"
        );
        let output = run.copy(&["--retry", &new]).await;
        let out = text(&output);
        assert!(
            !output.status.success() && out.contains("web portal"),
            "something was left: {left}: {out}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_is_private_and_has_a_format() {
    let run = one_left().await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let about = std::fs::metadata(&run.file).expect("a record");
        assert_eq!(about.permissions().mode() & 0o777, 0o600);
    }
    let text = std::fs::read_to_string(&run.file).expect("a record");
    let mut record: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(record["format"], 1);
    for format in [serde_json::json!(2), serde_json::Value::Null] {
        record["format"] = format;
        std::fs::write(&run.file, record.to_string()).expect("written");
        let (ok, out) = run.again().await;
        assert!(!ok && out.contains("another version of SQLly"), "{out}");
    }
}

/// Killed before it got to the report, and a colleague put another one there.
#[tokio::test(flavor = "multi_thread")]
async fn the_current_source_does_not_replace_a_colleagues_report() {
    let run = Retry::new().await;
    run.killed_after("CreateFolder /Sales", &[]).await;
    assert!(run.bench.first.lock().get(DAILY).is_none());
    let theirs = rdl("SELECT 'theirs' AS Owner");
    let report = sqlly_ssrs::ItemKind::Report;
    run.bench.first.lock().put(DAILY, report, theirs.clone());
    {
        let mut state = run.bench.source.lock();
        let item = state.items.get_mut(&DAILY.to_lowercase()).expect("there");
        let old = String::from_utf8_lossy(&item.content).into_owned();
        item.content = old.replace("dbo.Orders", "dbo.NewOrders").into_bytes();
    }
    let more = ["--retry", run.file.as_str(), "--use-current-source"];
    let output = run.copy(&more).await;
    let out = text(&output);
    assert!(
        !output.status.success() && out.contains("conflict"),
        "{out}"
    );
    let state = run.bench.first.lock();
    let now = String::from_utf8_lossy(&state.get(DAILY).expect("there").content);
    assert!(now.contains("theirs"), "{out}");
}
