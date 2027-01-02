//! The whole tab against mock report servers: every section draws, and the
//! four operations end where they should.

use gpui::AppContext as _;
use std::sync::Arc;

use gpui::{Entity, TestAppContext, VisualTestContext};
use sqlly_core::ConnectionEnvironment;
use sqlly_ssrs::deploy::Outcome;
use sqlly_ssrs::mock::{MockOptions, MockServer, seed_demo};
use sqlly_ssrs::plan::{Action, OverwritePolicy};
use sqlly_ssrs::profiles::{ProfileStore, ServerProfile};
use sqlly_ssrs::secret::{MemorySecretStore, Secret, SecretStore as _};
use sqlly_ssrs::sqlrefs::ObjectName;

use super::work::{PlaceRef, Saved};
use super::{ReportServersView, Section, Transfer};

struct Server {
    mock: MockServer,
    profile: ServerProfile,
}

fn server(name: &str, environment: ConnectionEnvironment, seeded: bool) -> Server {
    let options = MockOptions::default();
    let mock = crate::tokio_handle()
        .block_on(MockServer::start(0, options.clone()))
        .expect("the mock starts");
    if seeded {
        seed_demo(&mut mock.lock());
    }
    let profile = ServerProfile {
        name: name.into(),
        url: mock.url(),
        user_name: options.user,
        environment,
        allow_plain_auth: true,
        ..ServerProfile::default()
    };
    Server { mock, profile }
}

struct Tab<'a> {
    view: Entity<ReportServersView>,
    cx: &'a mut VisualTestContext,
    folder: tempfile::TempDir,
}

impl Tab<'_> {
    /// Waits for the running job, however long the mock takes.
    fn settle(&mut self) {
        for _ in 0..3600 {
            self.cx.run_until_parked();
            if self.view.read_with(self.cx, |v, _| v.job.is_none()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the job did not finish");
    }

    fn update<R>(
        &mut self,
        change: impl FnOnce(&mut ReportServersView, &mut gpui::Context<ReportServersView>) -> R,
    ) -> R {
        self.view.update(self.cx, change)
    }

    fn open(&mut self, place: PlaceRef) {
        self.update(|v, cx| v.open_place(place, cx));
        self.settle();
        self.no_problem();
    }

    fn no_problem(&self) {
        self.view.read_with(self.cx, |v, _| {
            if let Some(notice) = v.notice.as_ref().filter(|n| n.problem) {
                panic!("{}", notice.text);
            }
        });
    }

    fn show(&mut self, section: Section) {
        self.update(|v, cx| {
            v.section = section;
            cx.notify();
        });
        self.cx.run_until_parked();
    }

    fn plan(&mut self) -> Arc<super::Prepared> {
        self.update(|v, cx| v.make_plan(cx));
        self.settle();
        self.no_problem();
        self.update(|v, _| match &v.transfer {
            Transfer::Review(prepared) => prepared.clone(),
            _ => panic!("no plan to review"),
        })
    }

    fn finished(&mut self) -> Arc<super::Finished> {
        self.update(|v, _| match &v.transfer {
            Transfer::Done(_, finished) => finished.clone(),
            _ => panic!("nothing was written"),
        })
    }
}

fn tab<'a>(servers: &[&Server], cx: &'a mut TestAppContext) -> Tab<'a> {
    crate::ensure_test_tokio_runtime();
    cx.executor().allow_parking();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    let folder = tempfile::tempdir().expect("a folder");
    let store = ProfileStore::new(folder.path().join("servers.json"));
    let secrets = Arc::new(MemorySecretStore::default());
    for server in servers {
        store.save(&server.profile).expect("saved");
        secrets
            .set(
                &server.profile.password_account(),
                &Secret::new("correct horse"),
            )
            .expect("kept");
    }
    let saved = Saved { store, secrets };
    let (view, cx) = cx.add_window_view(|window, cx| {
        ReportServersView::with_saved(saved, vec!["Reports DB".into()], window, cx)
    });
    Tab { view, cx, folder }
}

fn place(server: &Server) -> PlaceRef {
    PlaceRef::Server(server.profile.id.clone())
}

#[gpui::test]
fn every_section_draws_with_and_without_reports(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let mut tab = tab(&[&source], cx);
    for section in Section::ALL {
        tab.show(section);
    }
    tab.open(place(&source));
    for section in Section::ALL {
        tab.show(section);
    }
    let (reports, findings) = tab.update(|v, _| {
        let opened = v.opened.as_ref().expect("read");
        (opened.inventory.entries.len(), opened.findings.len())
    });
    assert_eq!(reports, 9, "seven reports, a linked one and a dataset");
    assert!(findings > 0);
}

#[gpui::test]
fn a_question_from_the_explorer_waits_for_the_reports(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let mut tab = tab(&[&source], cx);
    let object = ObjectName::parse("dbo.Region").expect("a name");
    tab.view.update_in(tab.cx, |v, window, cx| {
        v.ask_about(object, None, window, cx);
    });
    tab.open(place(&source));
    let hits = tab.update(|v, _| {
        assert!(v.section == Section::Impact);
        let impact = v.impact.as_ref().expect("searched");
        assert!(!impact.looked_up, "nobody asked the database");
        impact.hits.len()
    });
    assert!(hits >= 2, "a query and a shared dataset use it: {hits}");
    tab.cx.run_until_parked();
}

#[gpui::test]
fn export_then_import_gives_the_same_server(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let empty = server("Empty", ConnectionEnvironment::Test, false);
    let mut tab = tab(&[&source, &empty], cx);
    tab.open(place(&source));
    let folder = tab.folder.path().join("export");
    std::fs::create_dir(&folder).expect("a folder");
    let to = folder.clone();
    tab.update(|v, cx| v.export(to, cx));
    tab.settle();
    tab.no_problem();
    tab.show(Section::Export);
    tab.update(|v, _| {
        let report = v.exported.as_ref().expect("exported");
        assert!(report.failed.is_empty());
        assert_eq!(report.missing_logins.len(), 1, "Sales stores a password");
    });
    assert!(folder.join("Sales/Daily Orders.rdl").is_file());

    tab.open(PlaceRef::Folder(folder));
    tab.update(|v, _| {
        v.targets.insert(empty.profile.id.clone());
    });
    let plan = tab.plan();
    tab.show(Section::Deploy);
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    tab.no_problem();
    let written = &tab.finished().servers;
    assert!(written[0].result.error.is_none());
    assert_eq!(written[0].result.count(Outcome::Failed), 0);
    assert_eq!(empty.mock.lock().paths(), source.mock.lock().paths());

    tab.update(|v, cx| {
        v.other = Some(place(&source));
        v.compare(cx);
    });
    tab.settle();
    tab.no_problem();
    tab.show(Section::Compare);
    tab.update(|v, _| {
        let rows = v.compared.as_ref().expect("compared");
        assert!(rows.iter().all(|r| r.differences.is_empty()), "{rows:?}");
    });
}

#[gpui::test]
fn one_dead_server_does_not_stop_the_others(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let good = server("Good", ConnectionEnvironment::Test, false);
    let mut dead = server("Dead", ConnectionEnvironment::Test, false);
    // Nothing listens on the discard port.
    dead.profile.url = "http://127.0.0.1:9/ReportServer".into();
    let mut tab = tab(&[&source, &good, &dead], cx);
    tab.open(place(&source));
    tab.update(|v, _| {
        v.targets.insert(good.profile.id.clone());
        v.targets.insert(dead.profile.id.clone());
    });
    let plan = tab.plan();
    assert_eq!(plan.targets.iter().filter(|t| t.plan.is_err()).count(), 1);
    tab.show(Section::Deploy);
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    let finished = tab.finished();
    let written = &finished.servers;
    let (ok, bad): (Vec<_>, Vec<_>) = written.iter().partition(|w| w.result.error.is_none());
    assert_eq!((ok.len(), bad.len()), (1, 1));
    assert_eq!(good.mock.lock().paths(), source.mock.lock().paths());
    tab.show(Section::Deploy);
    assert!(finished.record.is_some(), "the dead one is still to do");
    tab.update(|v, _| assert_eq!(v.unfinished[0].targets.len(), 1));
}

#[gpui::test]
fn production_needs_its_own_tick(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let live = server("Live", ConnectionEnvironment::Production, false);
    let mut tab = tab(&[&source, &live], cx);
    tab.open(place(&source));
    tab.update(|v, _| {
        v.targets.insert(live.profile.id.clone());
    });
    let plan = tab.plan();
    tab.show(Section::Deploy);

    let first = plan.clone();
    tab.update(|v, cx| {
        assert!(!v.may_write(&first));
        v.write(first, cx);
        assert!(v.job.is_none(), "nothing may start");
    });
    assert!(live.mock.lock().paths().is_empty());

    let id = live.profile.id.clone();
    let second = plan.clone();
    tab.update(|v, cx| {
        v.confirmed.insert(id);
        v.write(second, cx);
    });
    tab.settle();
    assert_eq!(live.mock.lock().paths(), source.mock.lock().paths());

    // A new plan has to be confirmed again.
    tab.plan();
    tab.update(|v, _| assert!(v.confirmed.is_empty()));
}

#[gpui::test]
fn what_is_there_stays_unless_replacing_is_chosen(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let target = server("Target", ConnectionEnvironment::Test, true);
    let path = "/Finance/Open Invoices";
    target.mock.lock().put(
        path,
        sqlly_ssrs::ItemKind::Report,
        "<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\"><Description>mine</Description></Report>",
    );
    let mut tab = tab(&[&source, &target], cx);
    tab.open(place(&source));
    tab.update(|v, _| {
        v.targets.insert(target.profile.id.clone());
    });
    let plan = tab.plan();
    let counted = plan.targets[0].plan.as_ref().expect("a plan");
    assert_eq!(counted.count(Action::Skip), 1);
    assert!(!plan.has_writes());

    tab.update(|v, _| v.policy = OverwritePolicy::Overwrite);
    let plan = tab.plan();
    let counted = plan.targets[0].plan.as_ref().expect("a plan");
    assert_eq!(counted.count(Action::Update), 1);
    tab.show(Section::Deploy);
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    let written = &tab.finished().servers;
    assert_eq!(written[0].result.count(Outcome::Updated), 1);
    let backup = written[0].result.backup.as_ref().expect("a backup");
    let own = std::env::temp_dir().join(format!("sqlly-gpui-tests-{}", std::process::id()));
    assert!(
        backup.starts_with(&own),
        "not in the real profile: {backup:?}"
    );
    let saved = ProfileStore::default_location();
    assert!(saved.runs_folder().starts_with(&own));
    assert!(sqlly_ssrs::profiles::staging_folder().starts_with(&own));
    let kept = std::fs::read_to_string(backup.join("Finance/Open Invoices.rdl")).expect("saved");
    assert!(kept.contains("mine"));
    tab.show(Section::Deploy);
}

#[gpui::test]
fn nothing_found_and_an_empty_log_are_not_called_unused(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    source.mock.lock().put(
        "/Odd/Board",
        sqlly_ssrs::ItemKind::PowerBiReport,
        "not read",
    );
    let mut tab = tab(&[&source], cx);
    let object = ObjectName::parse("dbo.Nowhere").expect("a name");
    tab.view.update_in(tab.cx, |v, window, cx| {
        v.ask_about(object, None, window, cx);
    });
    tab.open(place(&source));
    tab.show(Section::Impact);
    tab.update(|v, _| {
        let impact = v.impact.as_ref().expect("searched");
        assert!(!impact.is_clear());
        let rows = super::rows::impact(impact).rows;
        let shown = format!("{rows:?}");
        assert!(shown.contains("/Odd/Board"), "{shown}");

        let inventory = &v.opened.as_ref().expect("read").inventory;
        let log = sqlly_ssrs::usage::UsageLog::default();
        let idle = sqlly_ssrs::usage::unused(inventory, &log);
        let used = crate::localization::text("report_servers.usage.state_used");
        let rows = format!("{:?}", super::rows::usage(inventory, &log, &idle).rows);
        assert!(!rows.contains(&format!("{used:?}")), "{rows}");
    });
}

/// A tab that is closed forgets everything, and another one goes on.
#[gpui::test]
fn an_unfinished_run_outlives_its_tab(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let target = server("Target", ConnectionEnvironment::Test, false);
    let daily = "/Sales/Daily Orders";
    let mut tab = tab(&[&source, &target], cx);
    tab.open(place(&source));
    tab.update(|v, _| {
        v.targets.insert(target.profile.id.clone());
    });
    // One item cannot be read, and the data sources of another are refused.
    let unread = "/Finance/Open Invoices";
    let read = format!("GetItemDefinition {unread}");
    let step = format!("SetItemDataSources {daily}");
    let refuse = |server: &Server, what: String| {
        let code = "rsInternalError".to_owned();
        server.mock.lock().faults.insert(what, code);
    };
    refuse(&source, read);
    refuse(&target, step.clone());
    let plan = tab.plan();
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    let finished = tab.finished();
    let result = &finished.servers[0].result;
    assert_eq!(result.not_read, [unread]);
    assert!(!result.is_clean());
    tab.show(Section::Deploy);

    source.mock.lock().faults.clear();
    target.mock.lock().faults.clear();
    // Everything a new tab starts with comes from the disk.
    let saved = tab.update(|v, _| v.saved.clone());
    let view = tab.view.update_in(tab.cx, |_, window, cx| {
        cx.new(|cx| ReportServersView::with_saved(saved, Vec::new(), window, cx))
    });
    tab.view = view;
    let record = tab.update(|v, _| {
        assert!(v.opened.is_none());
        assert_eq!(v.unfinished.len(), 1);
        assert!(v.unfinished[0].source.starts_with("Source ("));
        v.unfinished[0].record.clone()
    });
    tab.show(Section::Deploy);
    tab.update(|v, cx| v.finish_run(record.clone(), cx));
    tab.settle();
    tab.no_problem();
    let plan = tab.update(|v, _| match &v.transfer {
        Transfer::Review(prepared) => prepared.clone(),
        _ => panic!("no plan to review"),
    });
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    tab.no_problem();
    let finished = tab.finished();
    assert!(finished.servers[0].result.is_clean());
    assert!(finished.record.is_none());
    assert!(!record.exists(), "nothing is left to finish");
    tab.update(|v, _| assert!(v.unfinished.is_empty()));
    let state = target.mock.lock();
    assert!(state.get(unread).is_some());
    assert_eq!(state.log.iter().filter(|l| **l == step).count(), 2);
}

/// One of the servers of a run is no longer saved, another has a new address.
#[gpui::test]
fn a_run_goes_on_without_the_servers_that_are_gone(cx: &mut TestAppContext) {
    let source = server("Source", ConnectionEnvironment::Dev, true);
    let names = ["Gone", "Moved", "Good"];
    let all = names.map(|n| server(n, ConnectionEnvironment::Test, false));
    let [gone, moved, good] = &all;
    let mut tab = tab(&[&source, gone, moved, good], cx);
    tab.open(place(&source));
    let step = "SetItemDataSources /Sales/Daily Orders".to_owned();
    for target in &all {
        tab.update(|v, _| v.targets.insert(target.profile.id.clone()));
        let code = "rsInternalError".to_owned();
        target.mock.lock().faults.insert(step.clone(), code);
    }
    let plan = tab.plan();
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    let record = tab.finished().record.clone().expect("not finished");

    good.mock.lock().faults.clear();
    tab.update(|v, _| {
        let saved = &v.saved;
        let secrets = saved.secrets.as_ref();
        saved.store.remove(&gone.profile.id, secrets).expect("gone");
        let mut profile = moved.profile.clone();
        profile.url = "http://127.0.0.1:9/ReportServer".into();
        saved.store.save(&profile).expect("saved");
    });
    tab.update(|v, cx| v.finish_run(record.clone(), cx));
    tab.settle();
    tab.no_problem();
    let plan = tab.update(|v, _| match &v.transfer {
        Transfer::Review(prepared) => prepared.clone(),
        _ => panic!("no plan to review"),
    });
    let left: Vec<_> = plan.left_out.iter().map(|(name, _)| name).collect();
    assert_eq!(left, ["Gone", "Moved"]);
    assert_eq!(plan.targets.len(), 1);
    tab.show(Section::Deploy);
    tab.update(|v, cx| v.write(plan, cx));
    tab.settle();
    let finished = tab.finished();
    assert!(finished.servers[0].result.is_clean());
    // What is left for the other two is still known.
    assert_eq!(finished.record.as_ref(), Some(&record));
    tab.update(|v, _| assert_eq!(v.unfinished[0].targets.len(), 2));
}

#[gpui::test]
fn a_certificate_goes_only_to_the_server_it_was_chosen_for(cx: &mut TestAppContext) {
    let first = server("First", ConnectionEnvironment::Dev, false);
    let second = server("Second", ConnectionEnvironment::Dev, false);
    let tab = tab(&[&first, &second], cx);
    for (then, expected) in [(None, Some("/certs/a.pem")), (Some(&second), None)] {
        tab.view.update_in(tab.cx, |v, window, cx| {
            v.edit_server(Some(first.profile.clone()), window, cx);
            v.choose_ca_file(cx);
            if let Some(other) = then {
                v.edit_server(Some(other.profile.clone()), window, cx);
            }
        });
        tab.cx.run_until_parked();
        tab.cx
            .simulate_path_prompt_response(|_| Some(vec!["/certs/a.pem".into()]));
        tab.cx.run_until_parked();
        tab.view.read_with(tab.cx, |v, _| {
            let editor = v.editor.as_ref().expect("still open");
            assert_eq!(
                editor.profile.ca_file.as_deref(),
                expected.map(std::path::Path::new)
            );
        });
    }
}
