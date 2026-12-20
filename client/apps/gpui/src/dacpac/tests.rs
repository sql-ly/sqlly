//! Drives the window against a fake helper: no .NET and no server.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use sqlly_services::dacpac::host::HostExit;
use sqlly_services::dacpac::{DacHost, DacpacError};

use super::*;

/// Answers each operation with its scripted event and records the requests.
#[derive(Default)]
struct FakeHost {
    answers: Mutex<Vec<(&'static str, Value)>>,
    requests: Mutex<Vec<Value>>,
    /// Keep running until cancelled, as a long publish does.
    waits_for_cancel: bool,
}

impl FakeHost {
    fn operations(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r["operation"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn last(&self) -> Value {
        let requests = self.requests.lock().expect("lock");
        requests.last().cloned().expect("a request")
    }
}

#[async_trait]
impl DacHost for FakeHost {
    async fn run(
        &self,
        request: &str,
        cancel: &CancelFlag,
        _grace: Duration,
        on_line: &mut (dyn FnMut(String) + Send),
    ) -> Result<HostExit, DacpacError> {
        let request: Value = serde_json::from_str(request).expect("JSON");
        let operation = request["operation"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        self.requests.lock().expect("lock").push(request);
        if self.waits_for_cancel {
            while !cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            on_line(
                json!({"event": "error", "kind": "cancelled", "message": "Cancelled"}).to_string(),
            );
            return Ok(HostExit::default());
        }
        let answers = self.answers.lock().expect("lock");
        let (_, event) = answers
            .iter()
            .find(|(name, _)| *name == operation)
            .unwrap_or_else(|| panic!("no answer for {operation}"));
        on_line(event.to_string());
        Ok(HostExit::default())
    }
}

fn result(value: Value) -> Value {
    json!({"event": "result", "result": value})
}

fn package_json(variables: &[&str]) -> Value {
    json!({
        "name": "Shop", "version": "1.0.0.0", "targetPlatform": "SQL Server 2022",
        "sizeBytes": 1, "checksumVerified": true, "containsTableData": false,
        "hasPreDeployScript": false, "hasPostDeployScript": false,
        "variables": variables,
        "objects": [{"type": "Table", "name": "[dbo].[A]"}],
    })
}

fn plan_json(risks: Value) -> Value {
    json!({
        "script": "DROP TABLE [dbo].[Old]",
        "operations": [{"action": "Drop", "type": "Table", "name": "[dbo].[Old]"}],
        "risks": risks, "fingerprint": "abc", "runsCustomScripts": false,
    })
}

fn data_loss() -> Value {
    json!([{"kind": "data_loss", "type": "Table", "name": "[dbo].[Old]"}])
}

struct Opened<'a> {
    view: Entity<DacpacDialog>,
    cx: &'a mut VisualTestContext,
    folder: tempfile::TempDir,
}

fn open<'a>(host: &Arc<FakeHost>, refusal: Option<&str>, cx: &'a mut TestAppContext) -> Opened<'a> {
    crate::ensure_test_tokio_runtime();
    cx.executor().allow_parking();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    let refusal = refusal.map(str::to_string);
    let service = DacpacService::with_host(host.clone());
    let (view, cx) = cx.add_window_view(|window, cx| {
        let profile = ConnectionProfile::sql_login(
            "test",
            "127.0.0.1",
            "u",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "p".into(),
            },
        );
        let services = sqlly_services::Services::new();
        let mut dialog = DacpacDialog::with_service(
            ToolDialogContext::new(profile, services.clone()),
            ServiceRouter::new(services),
            Mode::Extract,
            Rc::new(move |_, _| refusal.clone()),
            Ok(service),
            window,
            cx,
        );
        // The list of databases comes from a server; give it one, and ignore
        // whatever the refused connection answers later.
        dialog.databases_generation += 1;
        dialog.databases_loading = false;
        dialog.databases = vec!["Shop".into()];
        dialog.database = Some("Shop".into());
        dialog
    });
    let folder = tempfile::tempdir().expect("tempdir");
    // Never the user's own profiles.
    let library = ProfileLibrary::at(folder.path().join("profiles"));
    view.update(cx, |view, _| {
        view.publish_profiles.library = library;
        view.reload_publish_profiles();
    });
    Opened { view, cx, folder }
}

impl Opened<'_> {
    fn act(
        &mut self,
        action: impl FnOnce(&mut DacpacDialog, &mut Window, &mut Context<DacpacDialog>),
    ) {
        self.view
            .update_in(self.cx, |view, window, cx| action(view, window, cx));
    }

    fn read<T>(&mut self, read: impl FnOnce(&DacpacDialog) -> T) -> T {
        self.view.read_with(self.cx, |view, _| read(view))
    }

    fn type_into(&mut self, input: fn(&DacpacDialog) -> &Entity<InputState>, value: &str) {
        self.act(|view, window, cx| {
            let input = input(view).clone();
            input.update(cx, |state, cx| {
                state.set_value(value.to_string(), window, cx)
            });
        });
    }

    fn value(&mut self, input: fn(&DacpacDialog) -> &Entity<InputState>) -> String {
        self.view
            .read_with(self.cx, |view, cx| input(view).read(cx).value().to_string())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// The fake helper never opens it; it only has to exist.
    fn package(&mut self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, "x").expect("write");
        self.type_into(|view| &view.package_input, &path.display().to_string());
        path
    }

    /// Waits for the worker thread and draws what it left.
    fn settle(&mut self) {
        for _ in 0..2_000 {
            self.cx.run_until_parked();
            if !self.read(|view| view.is_busy()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the operation did not finish");
    }

    fn page(&mut self) -> Page {
        self.read(|view| view.page)
    }

    fn notice(&mut self) -> Option<String> {
        self.read(|view| view.notice.as_ref().map(|notice| notice.text.clone()))
    }

    fn review(&mut self) {
        self.act(|view, _, cx| {
            view.set_mode(Mode::Publish, cx);
            view.run_plan(cx);
        });
        self.settle();
    }
}

fn host(answers: Vec<(&'static str, Value)>) -> Arc<FakeHost> {
    Arc::new(FakeHost {
        answers: Mutex::new(answers),
        ..FakeHost::default()
    })
}

#[gpui::test]
fn the_window_takes_the_keyboard_when_it_opens(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let Opened { view, cx, .. } = open(&host, None, cx);
    // Without this, typing would land in the query behind it.
    cx.update(|window, cx| {
        assert!(view.read(cx).focus_handle.is_focused(window));
    });
}

#[gpui::test]
fn extract_asks_before_replacing_a_file(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let output = open.path("shop.dacpac");
    std::fs::write(&output, "precious").expect("write");
    host.answers.lock().expect("lock").push((
        "extract",
        result(json!({"output": output, "package": package_json(&[])})),
    ));
    open.type_into(|view| &view.output_input, &output.display().to_string());

    open.act(|view, _, cx| view.run_extract(cx));
    open.settle();
    assert_eq!(open.page(), Page::Confirm);
    assert!(host.operations().is_empty(), "nothing may run before a yes");

    open.act(|view, _, cx| view.replace_and_extract(cx));
    open.settle();
    assert_eq!(open.page(), Page::Package);
    assert_eq!(host.operations(), ["extract"]);
    // The yes was for that one extraction.
    open.act(|view, _, cx| {
        view.set_mode(Mode::Extract, cx);
        view.run_extract(cx);
    });
    open.settle();
    assert_eq!(open.page(), Page::Confirm);
}

#[gpui::test]
fn a_destructive_publish_needs_the_database_name(cx: &mut TestAppContext) {
    let plan = plan_json(data_loss());
    let host = host(vec![
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan.clone())),
        (
            "publish",
            result(json!({"createdDatabase": false, "plan": plan})),
        ),
    ]);
    let mut open = open(&host, None, cx);
    open.package("shop.dacpac");
    open.review();
    assert_eq!(open.notice(), None);
    assert_eq!(open.page(), Page::Plan);

    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    open.act(|view, _, cx| view.run_publish(cx));
    open.type_into(|view| &view.confirm_input, "shop");
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    assert_eq!(open.page(), Page::Confirm);
    assert_eq!(host.operations(), ["inspect", "plan"]);

    open.type_into(|view| &view.confirm_input, "Shop");
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    assert_eq!(open.page(), Page::Published);
    let request = host.last();
    assert_eq!(request["operation"], "publish");
    assert_eq!(request["reviewedFingerprint"], "abc");
    assert_eq!(request["allowDestructive"], true);
    assert!(
        open.view
            .update(open.cx, |view, _| view.take_explorer_stale())
    );
}

#[gpui::test]
fn a_publish_uses_the_reviewed_choices(cx: &mut TestAppContext) {
    let plan = plan_json(json!([]));
    let host = host(vec![
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan.clone())),
        (
            "publish",
            result(json!({"createdDatabase": false, "plan": plan})),
        ),
    ]);
    let mut open = open(&host, None, cx);
    let reviewed = open.package("reviewed.dacpac");
    open.review();
    open.package("other.dacpac");
    open.act(|view, window, cx| {
        view.database = Some("Other".into());
        view.deploy.drop_objects_not_in_source = true;
        view.ask_to_publish(window, cx);
    });
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    let request = host.last();
    assert_eq!(request["operation"], "publish");
    assert_eq!(
        Path::new(request["package"].as_str().expect("path")),
        reviewed
    );
    assert_eq!(request["deploy"]["dropObjectsNotInSource"], false);
    assert_eq!(request["allowDestructive"], false);
    assert!(!request.to_string().contains("Other"));
}

#[gpui::test]
fn a_locked_connection_is_not_published_to(cx: &mut TestAppContext) {
    let host = host(vec![
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan_json(json!([])))),
    ]);
    let mut open = open(&host, Some("locked"), cx);
    open.package("shop.dacpac");
    open.review();
    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    assert_eq!(open.page(), Page::Plan);
    assert_eq!(open.notice().as_deref(), Some("locked"));
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    assert_eq!(host.operations(), ["inspect", "plan"]);
}

#[gpui::test]
fn variables_are_asked_for_before_planning(cx: &mut TestAppContext) {
    let host = host(vec![
        ("inspect", result(package_json(&["Env"]))),
        ("plan", result(plan_json(json!([])))),
    ]);
    let mut open = open(&host, None, cx);
    open.package("shop.dacpac");
    open.review();
    assert_eq!(open.page(), Page::Form);
    assert_eq!(host.operations(), ["inspect"]);
    open.cx.run_until_parked();
    open.type_into(|view| &view.variable_inputs[0].1, "dev");
    open.act(|view, _, cx| view.run_plan(cx));
    open.settle();
    assert_eq!(open.page(), Page::Plan);
    assert_eq!(host.last()["deploy"]["variables"]["Env"], "dev");
}

#[gpui::test]
fn a_changed_target_sends_the_user_back_to_review(cx: &mut TestAppContext) {
    let host = host(vec![
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan_json(json!([])))),
        (
            "publish",
            json!({"event": "error", "kind": "plan_changed", "message": "changed"}),
        ),
    ]);
    let mut open = open(&host, None, cx);
    open.package("shop.dacpac");
    open.review();
    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    assert_eq!(open.page(), Page::Form);
    assert!(open.notice().is_some());
}

#[gpui::test]
fn an_interrupted_publish_says_the_target_may_have_changed(cx: &mut TestAppContext) {
    let host = host(vec![
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan_json(json!([])))),
        (
            "publish",
            json!({"event": "error", "kind": "connection", "message": "lost",
                "changesStarted": true}),
        ),
    ]);
    let mut open = open(&host, None, cx);
    open.package("shop.dacpac");
    open.review();
    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    let notice = open.notice().expect("notice");
    assert!(
        notice.contains(&crate::localization::text(
            "explorer.dacpac.target_may_have_changed"
        )),
        "{notice}"
    );
}

#[gpui::test]
fn a_running_operation_can_be_cancelled_but_not_closed(cx: &mut TestAppContext) {
    let host = Arc::new(FakeHost {
        waits_for_cancel: true,
        ..FakeHost::default()
    });
    let mut open = open(&host, None, cx);
    open.package("shop.dacpac");
    let closed = Rc::new(std::cell::Cell::new(false));
    let seen = closed.clone();
    let view = open.view.clone();
    let _subscription = open.cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &ToolDialogEvent, _| {
            if matches!(event, ToolDialogEvent::Close) {
                seen.set(true);
            }
        })
    });
    open.act(|view, _, cx| {
        view.run_inspect(cx);
        assert!(view.is_busy());
        view.close(cx);
        view.set_mode(Mode::Compare, cx);
        assert_eq!(view.mode, Mode::Extract);
    });
    assert!(!closed.get());
    open.act(|view, _, cx| view.cancel(cx));
    open.settle();
    assert_eq!(open.page(), Page::Form);
    open.act(|view, _, cx| view.close(cx));
    open.cx.run_until_parked();
    assert!(closed.get());
}

#[gpui::test]
fn comparing_two_packages_ends_in_a_script_that_cannot_be_published(cx: &mut TestAppContext) {
    let host = host(vec![
        (
            "compare",
            result(json!({"equal": false, "differences": [{
                "key": "Change|Table|[dbo].[A]",
                "action": "change", "type": "Table", "name": "[dbo].[A]",
                "sourceScript": "CREATE TABLE A (b int)", "targetScript": "CREATE TABLE A (a int)",
                "details": []}]})),
        ),
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan_json(data_loss()))),
    ]);
    let mut open = open(&host, None, cx);
    open.package("new.dacpac");
    let old = open.path("old.dacpac");
    std::fs::write(&old, "x").expect("write");
    open.type_into(
        |view| &view.target_package_input,
        &old.display().to_string(),
    );
    open.act(|view, _, cx| {
        view.set_mode(Mode::Compare, cx);
        view.compare_with_package = true;
        view.run_compare(cx);
    });
    open.settle();
    assert_eq!(open.notice(), None);
    assert_eq!(open.page(), Page::Differences);
    open.act(|view, _, cx| view.run_plan(cx));
    open.settle();
    assert_eq!(open.page(), Page::Plan);
    assert!(open.read(|view| !view.reviewed.as_ref().expect("plan").can_publish()));
    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    assert_eq!(open.page(), Page::Plan);
}

// ---- BACPAC ----

fn bacpac_json() -> Value {
    let mut package = package_json(&[]);
    package["kind"] = json!("bacpac");
    package["containsTableData"] = json!(true);
    package["rowCount"] = json!(42);
    package["data"] = json!([{"name": "[dbo].[A]", "bytes": 4096}]);
    package
}

#[gpui::test]
fn export_asks_before_replacing_and_sends_the_chosen_tables(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let output = open.path("shop.bacpac");
    std::fs::write(&output, "precious").expect("write");
    host.answers.lock().expect("lock").push((
        "export_bacpac",
        result(json!({"output": output, "package": bacpac_json()})),
    ));
    open.type_into(|view| &view.output_input, &output.display().to_string());
    open.act(|view, _, cx| {
        view.tables.export_rows = RowChoice::Chosen;
        view.set_mode(Mode::ExportBacpac, cx);
    });
    // Chosen tables with none ticked is not "every table".
    open.act(|view, _, cx| view.run_export_bacpac(cx));
    assert_eq!(
        open.notice(),
        Some(crate::localization::text(
            "explorer.dacpac.tables_still_loading"
        ))
    );
    open.act(|view, _, cx| {
        load_tables(view, &[("dbo", "A"), ("s", "B c"), ("dbo", "Other")]);
        view.run_export_bacpac(cx);
    });
    assert_eq!(
        open.notice(),
        Some(crate::localization::text("explorer.dacpac.choose_tables"))
    );
    assert!(host.operations().is_empty());
    open.act(|view, _, cx| {
        view.toggle_table("[s].[B c]".into(), true, cx);
        view.toggle_table("[dbo].[A]".into(), true, cx);
        view.run_export_bacpac(cx);
    });
    open.settle();
    assert_eq!(open.page(), Page::Confirm);
    assert!(host.operations().is_empty(), "nothing may run before a yes");

    open.act(|view, _, cx| view.replace_and_extract(cx));
    open.settle();
    assert_eq!(open.page(), Page::Package);
    let request = host.last();
    assert_eq!(request["operation"], "export_bacpac");
    assert_eq!(request["export"]["overwrite"], true);
    // In the list's order, bracketed so a space or a dot stays in the name.
    assert_eq!(
        request["export"]["tables"],
        json!(["[dbo].[A]", "[s].[B c]"])
    );
    // A BACPAC is offered for import, not for publishing.
    assert!(open.read(|view| {
        view.package
            .as_ref()
            .is_some_and(|(_, info, _)| info.kind == PackageKind::Bacpac)
    }));
}

/// What the catalog query would have answered for the open database.
fn load_tables(view: &mut DacpacDialog, tables: &[(&str, &str)]) {
    // Whatever the unreachable test server answers later is stale.
    view.tables.generation += 1;
    view.tables.loaded_for = Some((0, "Shop".into()));
    view.tables.loading = false;
    view.tables.tables = tables
        .iter()
        .map(|(schema, name)| model::TableEntry {
            schema: (*schema).into(),
            name: (*name).into(),
            rows: Some(10),
            bytes: Some(8192),
        })
        .collect();
}

#[gpui::test]
fn every_table_exports_every_row_by_default(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let output = open.path("shop.bacpac");
    host.answers.lock().expect("lock").push((
        "export_bacpac",
        result(json!({"output": output, "package": bacpac_json()})),
    ));
    open.type_into(|view| &view.output_input, &output.display().to_string());
    open.act(|view, _, cx| {
        view.set_mode(Mode::ExportBacpac, cx);
        view.run_export_bacpac(cx);
    });
    open.settle();
    assert_eq!(host.last()["export"]["tables"], json!([]));
}

#[gpui::test]
fn an_extract_keeps_rows_only_when_asked(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let output = open.path("shop.dacpac");
    host.answers.lock().expect("lock").push((
        "extract",
        result(json!({"output": output, "package": package_json(&[])})),
    ));
    open.type_into(|view| &view.output_input, &output.display().to_string());
    let extract = |open: &mut Opened<'_>, choice: RowChoice| {
        open.act(|view, _, cx| {
            view.set_mode(Mode::Extract, cx);
            view.set_row_choice(choice, cx);
            view.run_extract(cx);
        });
        open.settle();
        let request = host.last();
        (
            request["extract"]["allTableData"].clone(),
            request["extract"]["tables"].clone(),
        )
    };
    assert_eq!(
        extract(&mut open, RowChoice::None),
        (json!(false), json!([]))
    );
    assert_eq!(extract(&mut open, RowChoice::All), (json!(true), json!([])));
    open.act(|view, _, cx| {
        load_tables(view, &[("dbo", "Codes"), ("dbo", "Orders")]);
        view.toggle_table("[dbo].[Codes]".into(), true, cx);
    });
    assert_eq!(
        extract(&mut open, RowChoice::Chosen),
        (json!(false), json!(["[dbo].[Codes]"]))
    );
}

#[gpui::test]
fn the_file_name_follows_the_database_until_one_is_typed(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let output = |open: &mut Opened<'_>| {
        open.act(|view, window, cx| view.apply_pending(window, cx));
        PathBuf::from(open.value(|view| &view.output_input))
    };
    open.act(|view, _, cx| view.set_mode(Mode::ExportBacpac, cx));
    let proposed = output(&mut open);
    assert_eq!(
        proposed.file_name().and_then(|n| n.to_str()),
        Some("Shop.bacpac")
    );
    open.act(|view, _, cx| view.set_mode(Mode::Extract, cx));
    assert_eq!(
        output(&mut open).file_name().and_then(|n| n.to_str()),
        Some("Shop.dacpac")
    );
    // A path the user typed is theirs.
    open.type_into(|view| &view.output_input, "/elsewhere/mine.dacpac");
    open.act(|view, _, cx| view.set_mode(Mode::ExportBacpac, cx));
    assert_eq!(output(&mut open), PathBuf::from("/elsewhere/mine.dacpac"));
}

#[gpui::test]
fn an_import_is_named_after_its_file_but_never_over_a_database(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let file = open.path("Shop.bacpac");
    std::fs::write(&file, "x").expect("write");
    open.act(|view, window, cx| {
        view.set_mode(Mode::ImportBacpac, cx);
        view.pending_paths.push((PathField::Package, file.clone()));
        view.apply_pending(window, cx);
    });
    assert_eq!(open.value(|view| &view.new_database_input), "Shop");
    // "Shop" is on the server already: refused before the helper runs.
    open.act(|view, _, cx| view.run_import_bacpac(cx));
    assert!(host.operations().is_empty());
    assert_eq!(
        open.notice(),
        Some(crate::localization::format(
            "explorer.dacpac.import_name_taken",
            &[("database", "Shop")]
        ))
    );
}

#[gpui::test]
fn a_dacpac_is_never_imported(cx: &mut TestAppContext) {
    let host = host(vec![("inspect", result(package_json(&[])))]);
    let mut open = open(&host, None, cx);
    open.package("schema.dacpac");
    open.type_into(|view| &view.new_database_input, "Copy");
    open.act(|view, _, cx| {
        view.set_mode(Mode::ImportBacpac, cx);
        view.run_import_bacpac(cx);
    });
    open.settle();
    assert_eq!(host.operations(), ["inspect"]);
    assert_eq!(
        open.notice(),
        Some(crate::localization::text("explorer.dacpac.not_a_bacpac"))
    );
}

#[gpui::test]
fn a_bacpac_is_imported_into_a_new_database(cx: &mut TestAppContext) {
    let host = host(vec![
        ("inspect", result(bacpac_json())),
        (
            "import_bacpac",
            result(json!({"database": "Copy", "tables": [{"name": "[dbo].[A]", "bytes": 4096}]})),
        ),
    ]);
    let mut open = open(&host, None, cx);
    open.package("shop.bacpac");
    open.act(|view, _, cx| {
        view.set_mode(Mode::ImportBacpac, cx);
        view.run_import_bacpac(cx);
    });
    // No name, no import.
    assert!(host.operations().is_empty());
    assert!(open.notice().is_some());
    open.type_into(|view| &view.new_database_input, "Copy");
    open.act(|view, _, cx| {
        view.import_options.disable_indexes_while_loading = false;
        view.run_import_bacpac(cx);
    });
    open.settle();
    assert_eq!(host.operations(), ["inspect", "import_bacpac"]);
    assert_eq!(open.page(), Page::Published);
    let request = host.last();
    assert_eq!(request["createDatabase"], true);
    assert_eq!(request["import"]["disableIndexesWhileLoading"], false);
    assert!(
        open.view
            .update(open.cx, |view, _| view.take_explorer_stale())
    );
}

#[gpui::test]
fn a_locked_connection_is_not_imported_into(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, Some("locked"), cx);
    open.package("shop.bacpac");
    open.type_into(|view| &view.new_database_input, "Copy");
    open.act(|view, _, cx| {
        view.set_mode(Mode::ImportBacpac, cx);
        view.run_import_bacpac(cx);
    });
    open.settle();
    assert!(host.operations().is_empty());
    assert_eq!(open.notice().as_deref(), Some("locked"));
}

// ---- Chosen changes ----

fn two_differences() -> Value {
    result(json!({"equal": false, "differences": [
        {"key": "Add|View|[dbo].[V]", "action": "add", "type": "View", "name": "[dbo].[V]",
         "sourceScript": "CREATE VIEW V AS SELECT 1 AS a", "details": []},
        {"key": "Add|Table|[dbo].[T]", "action": "add", "type": "Table", "name": "[dbo].[T]",
         "sourceScript": "CREATE TABLE T (a int)", "details": []},
    ]}))
}

fn compare_with_database(open: &mut Opened<'_>) {
    open.package("new.dacpac");
    open.act(|view, _, cx| {
        view.set_mode(Mode::Compare, cx);
        view.run_compare(cx);
    });
    open.settle();
    assert_eq!(open.page(), Page::Differences);
}

fn select_rows(open: &mut Opened<'_>, selection: sqlly_datatable::Selection) {
    open.act(|view, _, cx| {
        let grid = view.grid.clone().expect("grid");
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, _| state.selection = selection);
    });
}

#[gpui::test]
fn left_out_changes_reach_the_plan_and_the_publish(cx: &mut TestAppContext) {
    let mut partial = plan_json(json!([]));
    partial["partial"] = json!(true);
    let host = host(vec![
        ("compare", two_differences()),
        ("inspect", result(package_json(&[]))),
        ("plan", result(partial.clone())),
        (
            "publish",
            result(json!({"createdDatabase": false, "plan": partial})),
        ),
    ]);
    let mut open = open(&host, None, cx);
    compare_with_database(&mut open);
    // Toggling with nothing selected says so.
    open.act(|view, _, cx| view.toggle_selected_differences(cx));
    assert!(open.notice().is_some());

    select_rows(&mut open, sqlly_datatable::Selection::Cell(1, 2));
    open.act(|view, _, cx| view.toggle_selected_differences(cx));
    assert_eq!(
        open.read(|view| view.excluded.iter().cloned().collect::<Vec<_>>()),
        ["Add|Table|[dbo].[T]"]
    );
    // The selection survives the grid being rebuilt, so a second press undoes.
    open.act(|view, _, cx| view.toggle_selected_differences(cx));
    assert!(open.read(|view| view.excluded.is_empty()));
    open.act(|view, _, cx| view.toggle_selected_differences(cx));

    // Options changed after comparing are not the ones the keys were made with.
    open.act(|view, _, cx| {
        view.deploy.ignore_comments = !view.deploy.ignore_comments;
        view.run_plan(cx);
    });
    open.settle();
    assert_eq!(open.page(), Page::Plan);
    let request = host.last();
    assert_eq!(request["excluded"], json!(["Add|Table|[dbo].[T]"]));
    assert_eq!(
        request["deploy"]["ignoreComments"],
        DeployOptions::default().ignore_comments
    );

    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    open.act(|view, _, cx| view.run_publish(cx));
    open.settle();
    assert_eq!(open.page(), Page::Published);
    let request = host.last();
    assert_eq!(request["operation"], "publish");
    assert_eq!(request["excluded"], json!(["Add|Table|[dbo].[T]"]));
}

#[gpui::test]
fn nothing_left_out_makes_a_whole_plan(cx: &mut TestAppContext) {
    let host = host(vec![
        ("compare", two_differences()),
        ("inspect", result(package_json(&[]))),
        ("plan", result(plan_json(json!([])))),
    ]);
    let mut open = open(&host, None, cx);
    compare_with_database(&mut open);
    open.act(|view, _, cx| {
        view.include_every_difference(false, cx);
        view.include_every_difference(true, cx);
        view.run_plan(cx);
    });
    open.settle();
    assert!(host.last().get("excluded").is_none());
}

#[gpui::test]
fn a_needed_change_is_put_back_before_anything_is_published(cx: &mut TestAppContext) {
    let mut blocked = plan_json(json!([]));
    blocked["script"] = json!("");
    blocked["partial"] = json!(true);
    blocked["conflicts"] =
        json!([{"key": "Add|Table|[dbo].[T]", "neededBy": ["Add|View|[dbo].[V]"]}]);
    let host = host(vec![
        ("compare", two_differences()),
        ("inspect", result(package_json(&[]))),
        ("plan", result(blocked)),
    ]);
    let mut open = open(&host, None, cx);
    compare_with_database(&mut open);
    select_rows(&mut open, sqlly_datatable::Selection::Row(1));
    open.act(|view, _, cx| {
        view.toggle_selected_differences(cx);
        view.run_plan(cx);
    });
    open.settle();
    assert_eq!(open.page(), Page::Plan);
    assert!(open.read(|view| !view.reviewed.as_ref().expect("plan").can_publish()));
    open.act(|view, window, cx| view.ask_to_publish(window, cx));
    assert_eq!(open.page(), Page::Plan);

    // Keeping what the view needs makes the plan again, without exclusions.
    host.answers
        .lock()
        .expect("lock")
        .retain(|(name, _)| *name != "plan");
    host.answers
        .lock()
        .expect("lock")
        .push(("plan", result(plan_json(json!([])))));
    open.act(|view, _, cx| view.keep_needed_changes(cx));
    open.settle();
    assert!(open.read(|view| view.excluded.is_empty()));
    assert!(host.last().get("excluded").is_none());
    assert!(open.read(|view| view.reviewed.as_ref().expect("plan").can_publish()));
}

// ---- Publish profiles ----

#[gpui::test]
fn a_saved_profile_fills_the_form_again(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    open.act(|view, _, cx| {
        view.set_mode(Mode::Publish, cx);
        view.deploy.drop_objects_not_in_source = true;
        view.deploy.variables.insert("Env".into(), "prod".into());
        view.deploy
            .variables
            .insert("AdminPassword".into(), "s3cret".into());
    });
    open.type_into(|view| &view.publish_profiles.name_input, "Nightly");
    open.act(|view, _, cx| view.save_publish_profile(cx));
    assert_eq!(open.notice(), None);
    let file = open.path("profiles").join("Nightly.publish.xml");
    let xml = std::fs::read_to_string(&file).expect("saved");
    assert!(!xml.contains("s3cret"), "{xml}");
    assert!(xml.contains("<TargetDatabaseName>Shop</TargetDatabaseName>"));
    assert!(open.read(|view| {
        view.publish_profiles
            .notes
            .iter()
            .any(|n| n.contains("AdminPassword"))
    }));

    // Saving again under the same name asks first.
    open.act(|view, _, cx| {
        view.deploy.drop_objects_not_in_source = false;
        view.save_publish_profile(cx);
    });
    assert!(open.notice().is_some());
    assert_eq!(std::fs::read_to_string(&file).expect("kept"), xml);

    // Reading it back restores the options it was saved with.
    open.act(|view, _, cx| {
        view.deploy = DeployOptions::default();
        view.database = None;
        view.choose_publish_profile(Some(1), cx);
    });
    let (drop, env, database) = open.read(|view| {
        (
            view.deploy.drop_objects_not_in_source,
            view.deploy.variables.get("Env").cloned(),
            view.database.clone(),
        )
    });
    assert!(drop);
    assert_eq!(env.as_deref(), Some("prod"));
    assert_eq!(database.as_deref(), Some("Shop"));

    // Deleting takes two presses.
    open.act(|view, _, cx| view.delete_publish_profile(cx));
    assert!(file.exists());
    open.act(|view, _, cx| view.delete_publish_profile(cx));
    assert!(!file.exists());
}

#[gpui::test]
fn a_broken_profile_says_why_and_changes_nothing(cx: &mut TestAppContext) {
    let host = host(vec![]);
    let mut open = open(&host, None, cx);
    let folder = open.path("profiles");
    std::fs::create_dir_all(&folder).expect("mkdir");
    std::fs::write(folder.join("Bad.publish.xml"), "<Project><PropertyGroup><DropObjectsNotInSource>maybe</DropObjectsNotInSource></PropertyGroup></Project>").expect("write");
    open.act(|view, _, cx| {
        view.reload_publish_profiles();
        view.set_mode(Mode::Publish, cx);
        view.choose_publish_profile(Some(1), cx);
    });
    let notice = open.notice().expect("notice");
    assert!(notice.contains("DropObjectsNotInSource"), "{notice}");
    assert_eq!(
        open.read(|view| view.deploy.clone()),
        DeployOptions::default()
    );
}
