//! Clients, projects and environments keep handing their rules down when they
//! are renamed, and are not deleted while connections belong to them.

use sqlly_core::ConnectionProvenance;
use sqlly_core::connection::ConnectionEnvironment;

use super::*;
use crate::mutation_review::SafetyFeatures as Effective;

const KINDS: [&str; 3] = ["client", "project", "environment"];

struct Bench {
    dir: tempfile::TempDir,
    store: ConnectionStore,
}

impl Bench {
    /// A client and a project "Billing" and the environment Staging, all of
    /// them SELECT only.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a folder");
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let bench = Self { dir, store };
        for kind in KINDS {
            assert_eq!(bench.save(kind, bench.id(kind), bench.name(kind)), None);
        }
        bench
    }

    fn id(&self, kind: &str) -> Uuid {
        match kind {
            // Not the small numbers: built-in environments have those.
            "client" => Uuid::from_u128(101),
            "project" => Uuid::from_u128(102),
            _ => built_in_environments()[2].id,
        }
    }

    fn name(&self, kind: &str) -> &'static str {
        match kind {
            "environment" => "Staging",
            _ => "Billing",
        }
    }

    fn save(&self, kind: &str, id: Uuid, name: &str) -> Option<GroupRefusal> {
        self.save_as(kind, id, name, true)
    }

    fn save_as(
        &self,
        kind: &str,
        id: Uuid,
        name: &str,
        only_allow_select: bool,
    ) -> Option<GroupRefusal> {
        let name = name.to_string();
        let (color_hex, image_path) = (None, None);
        let safety = SafetyFeatures {
            only_allow_select,
            ..Default::default()
        };
        match kind {
            "client" => self.store.upsert_client(ClientEntity {
                id,
                name,
                color_hex,
                image_path,
                safety,
            }),
            "project" => self.store.upsert_project(ProjectEntity {
                id,
                name,
                color_hex,
                image_path,
                safety,
            }),
            _ => self.store.upsert_environment(EnvironmentEntity {
                id,
                name,
                color_hex,
                image_path,
                safety,
            }),
        }
    }

    fn remove(&self, kind: &str) -> Option<GroupRefusal> {
        let id = self.id(kind);
        match kind {
            "client" => self.store.remove_client(id),
            "project" => self.store.remove_project(id),
            _ => self.store.remove_environment(id),
        }
    }

    /// A saved connection that has its only rule from `kind`.
    fn connection(&self, kind: &str) -> ConnectionProfile {
        let profile = belongs_to(kind);
        self.store.add(profile.clone());
        profile
    }

    fn selects_only(&self, profile: &ConnectionProfile) -> bool {
        Effective::effective_for_profile(profile, &self.store).only_allow_select
    }

    fn saved(&self, profile: &ConnectionProfile) -> ConnectionProfile {
        self.store.get(profile.id.0).expect("saved")
    }

    fn reopened(&self) -> ConnectionStore {
        ConnectionStore::from_path(self.dir.path().join("connections.json"))
    }
}

fn belongs_to(kind: &str) -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::MacOsKeychain,
        key: String::new(),
    };
    let mut profile = ConnectionProfile::sql_login(format!("by {kind}"), "host", "ada", secret);
    match kind {
        // However it was typed.
        "client" => profile.client = Some("billing".into()),
        "project" => profile.project = Some("Billing".into()),
        _ => profile.environment = ConnectionEnvironment::Staging,
    }
    profile
}

fn name_in(kind: &str, profile: &ConnectionProfile) -> Option<String> {
    match kind {
        "client" => profile.client.clone(),
        _ => profile.project.clone(),
    }
}

#[test]
fn a_new_name_takes_the_connections_along() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let opened = bench.connection(kind);
        for name in ["Invoices", "Payments", "Billing", "Accounting"] {
            assert_eq!(bench.save(kind, bench.id(kind), name), None);
            let saved = bench.saved(&opened);
            assert_eq!(name_in(kind, &saved).as_deref(), Some(name));
            assert!(bench.selects_only(&saved), "{kind} {name}");
            // A window that was open all the time.
            assert!(bench.selects_only(&opened), "{kind} {name}");

            let file = bench.reopened();
            let saved = file.get(opened.id.0).expect("saved");
            let rules = Effective::effective_for_profile(&saved, &file);
            assert!(rules.only_allow_select, "{kind} {name}, next start");
        }
    }
}

#[test]
fn a_window_from_before_a_rename_saves_the_new_name() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let mut opened = bench.connection(kind);
        bench.save(kind, bench.id(kind), "Invoices");

        opened.notes = Some("edited".into());
        bench.store.update(opened.id.0, opened.clone());
        let mut copy = opened.clone();
        copy.id = ConnectionId::new();
        bench.store.add_after(opened.id.0, copy.clone());
        let mut new = opened.clone();
        new.id = ConnectionId::new();
        bench.store.add(new.clone());
        for profile in [&opened, &copy, &new] {
            let saved = bench.saved(profile);
            assert_eq!(name_in(kind, &saved).as_deref(), Some("Invoices"));
            assert_eq!(saved.notes.as_deref(), Some("edited"));
        }
        let (client, project) = bench.store.group_names(&opened);
        assert_eq!(client.or(project).as_deref(), Some("Invoices"));
    }
}

#[test]
fn what_connections_belong_to_is_not_deleted() {
    for kind in KINDS {
        let bench = Bench::new();
        let profile = bench.connection(kind);
        let users = vec![profile.name.clone()];
        assert_eq!(bench.remove(kind), Some(GroupRefusal::InUse(users)));
        assert!(bench.selects_only(&profile), "{kind}");

        bench.store.remove(profile.id.0);
        assert_eq!(bench.remove(kind), None, "{kind}: nobody uses it");
        let mut after = belongs_to(kind);
        after.id = ConnectionId::new();
        let found = groups_of(&bench.store.inner.read(), &after);
        assert!(found.iter().all(Vec::is_empty), "{kind}");
    }
}

/// A connection has one of a fixed set of environments and not a name.
#[test]
fn an_environment_in_use_keeps_its_name() {
    let bench = Bench::new();
    let id = bench.id("environment");
    let profile = bench.connection("environment");
    let users = vec![profile.name.clone()];
    let refusal = bench.save("environment", id, "Preview");
    assert_eq!(refusal, Some(GroupRefusal::NameFixed(users)));
    assert!(bench.selects_only(&profile));
    assert_eq!(bench.save("environment", id, "STAGING"), None);
    assert!(bench.selects_only(&profile));

    bench.store.remove(profile.id.0);
    assert_eq!(bench.save("environment", id, "Preview"), None);
}

#[test]
fn a_name_that_leads_to_other_rules_is_refused() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let other = Uuid::new_v4();
        assert_eq!(bench.save_as(kind, other, "Invoices", false), None);
        let profile = bench.connection(kind);
        let mut free = belongs_to(kind);
        free.id = ConnectionId::new();
        free.client = free.client.map(|_| "Invoices".into());
        free.project = free.project.map(|_| "Invoices".into());
        bench.store.add(free.clone());

        let id = bench.id(kind);
        assert_eq!(
            bench.save(kind, id, " invoices"),
            Some(GroupRefusal::NameTaken)
        );
        let refusal = bench.save_as(kind, other, "Billing", false);
        assert_eq!(refusal, Some(GroupRefusal::NameTaken));
        assert!(bench.selects_only(&profile), "{kind}");
        assert!(!bench.selects_only(&free), "{kind}");
    }
}

/// Whichever comes first in the list.
#[test]
fn of_two_with_one_name_the_stricter_rules_count() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let profile = bench.connection(kind);
        let (strict, open) = (bench.id(kind), Uuid::new_v4());
        assert_eq!(bench.save_as(kind, open, "BILLING ", false), None);
        assert!(bench.selects_only(&profile), "{kind}");
        let users = vec![profile.name.clone()];
        assert_eq!(bench.remove(kind), Some(GroupRefusal::InUse(users)));
        assert!(bench.save(kind, strict, "Invoices").is_some());

        // The other one can go: nothing changes for the connection.
        assert_eq!(bench.save_as(kind, open, "Invoices", false), None);
        assert_eq!(bench.saved(&profile), profile);
        assert!(bench.selects_only(&profile), "{kind}");

        // The strict one last in the list.
        let bench = Bench::new();
        assert_eq!(bench.save_as(kind, strict, "Billing", false), None);
        assert_eq!(bench.save_as(kind, open, "BILLING ", true), None);
        assert!(bench.selects_only(&bench.connection(kind)), "{kind}");
    }
}

#[test]
fn capitals_and_spaces_make_no_difference() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let opened = bench.connection(kind);
        for name in ["BILLING", " Billing ", "billing"] {
            assert_eq!(bench.save(kind, bench.id(kind), name), None);
            assert!(bench.selects_only(&opened), "{kind} {name:?}");
            assert!(bench.selects_only(&bench.saved(&opened)), "{kind} {name:?}");
        }
    }
}

/// Also when its entry was renamed while nobody used it, or lost its flag.
#[test]
fn production_is_production_whatever_its_entry_says() {
    let bench = Bench::new();
    let id = built_in_environments()[3].id;
    let mut profile = belongs_to("environment");
    profile.environment = ConnectionEnvironment::Production;
    let production = |profile: &ConnectionProfile| {
        Effective::effective_for_profile(profile, &bench.store).is_production
    };
    for name in ["Live", "Production"] {
        assert_eq!(bench.save("environment", id, name), None);
        assert!(production(&profile), "{name}");
        assert!(!production(&belongs_to("environment")), "{name}");
    }
    // What a person set on the connection itself has the last word.
    profile.production_override = Some(false);
    assert!(!production(&profile));
}

/// It has the old name again at the next start.
#[test]
fn a_provisioned_connection_holds_on_to_the_name() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let mut profile = belongs_to(kind);
        profile.provenance = ConnectionProvenance::Provisioned;
        bench.store.add_provisioned(vec![profile.clone()]);
        let refusal = bench.save(kind, bench.id(kind), "Invoices");
        assert_eq!(
            refusal,
            Some(GroupRefusal::NameFixed(vec![profile.name.clone()]))
        );
        assert!(bench.selects_only(&profile), "{kind}");
    }
}

/// Another computer renamed it, and this connection was not sent along.
#[test]
fn a_rename_that_was_synced_takes_the_connections_along() {
    let bench = Bench::new();
    let [client, project] = ["client", "project"].map(|kind| bench.connection(kind));
    let synced = bench.store.apply_sync(|data| {
        data.clients[0].name = "Invoices".into();
        data.projects[0].name = "Payments".into();
        Vec::new()
    });
    assert!(synced.is_some());
    let client_now = bench.saved(&client).client;
    let project_now = bench.saved(&project).project;
    assert_eq!(client_now.as_deref(), Some("Invoices"));
    assert_eq!(project_now.as_deref(), Some("Payments"));
    assert!(bench.selects_only(&client) && bench.selects_only(&project));
}

#[test]
fn a_long_list_of_connections_is_cut() {
    let names = |n: usize| (1..=n).map(|i| i.to_string()).collect();
    assert_eq!(GroupRefusal::InUse(names(2)).connections(), "1, 2");
    let many = GroupRefusal::NameFixed(names(9)).connections();
    assert_eq!(many, "1, 2, 3, 4, 5, …");
}

/// A new entry with the old name is not what an open window belongs to.
#[test]
fn an_open_window_stays_with_the_renamed_entry() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let opened = bench.connection(kind);
        bench.save(kind, bench.id(kind), "Invoices");
        assert_eq!(bench.save_as(kind, Uuid::new_v4(), "Billing", false), None);
        assert!(bench.selects_only(&opened), "{kind}");
        // Someone can still move the connection to the new entry.
        bench.store.update(opened.id.0, opened.clone());
        assert!(!bench.selects_only(&bench.saved(&opened)), "{kind}");
    }
}

/// The file as an older version left it.
fn older_file(bench: &Bench, change: impl FnOnce(&mut serde_json::Value)) {
    let path = bench.dir.path().join("connections.json");
    let text = std::fs::read_to_string(&path).expect("saved");
    let mut file: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    file.as_object_mut().unwrap().remove("groups_checked");
    let _ = std::fs::remove_file(sqlly_core::groups_checked_file(&path));
    change(&mut file);
    std::fs::write(&path, file.to_string()).expect("written");
}

#[test]
fn names_without_an_entry_get_one_once() {
    let bench = Bench::new();
    let by_client = bench.connection("client");
    let mut both = belongs_to("project");
    both.id = ConnectionId::new();
    both.name = "both".into();
    both.client = Some(" billing ".into());
    bench.store.add(both.clone());
    let mut plain = belongs_to("environment");
    plain.environment = ConnectionEnvironment::Local;
    bench.store.add(plain.clone());
    older_file(&bench, |file| {
        file["clients"] = serde_json::json!([]);
        file["projects"] = serde_json::json!([]);
    });

    let store = bench.reopened();
    let users = vec![by_client.name.clone(), "both".to_string()];
    assert_eq!(store.added_groups(), [("Billing".to_string(), users)]);
    assert_eq!((store.clients().len(), store.projects().len()), (1, 1));
    for profile in [&by_client, &both, &plain] {
        let rules = Effective::effective_for_profile(profile, &store);
        assert!(!rules.only_allow_select, "{}", profile.name);
    }

    // It does not happen again: a name that comes up later is unknown.
    assert!(bench.reopened().added_groups().is_empty());
    let mut later = belongs_to("client");
    later.id = ConnectionId::new();
    later.client = Some("Acme".into());
    store.add(later.clone());
    let store = bench.reopened();
    assert!(store.added_groups().is_empty());
    assert_eq!(store.unknown_groups(&later), ["Acme"]);
    assert!(Effective::effective_for_profile(&later, &store).only_allow_select);
    assert!(store.unknown_groups(&plain).is_empty());
}

#[test]
fn an_older_version_that_saves_does_not_make_it_happen_again() {
    let bench = Bench::new();
    let profile = bench.connection("client");
    let checked = sqlly_core::groups_checked_file(&bench.dir.path().join("connections.json"));
    assert!(checked.exists());
    older_file(&bench, |file| file["clients"] = serde_json::json!([]));
    std::fs::write(&checked, "").expect("still there");

    let store = bench.reopened();
    assert!(store.added_groups().is_empty() && store.clients().is_empty());
    assert_eq!(store.unknown_groups(&profile), ["billing"]);
}

#[test]
fn a_name_without_an_entry_allows_select_only_and_says_why() {
    let dir = tempfile::tempdir().expect("a folder");
    let store = ConnectionStore::from_path(dir.path().join("connections.json"));
    let _global = TestStoreGuard::with(store);
    let store = ConnectionStore::global();
    let mut plain = belongs_to("environment");
    plain.environment = ConnectionEnvironment::Local;
    store.add(plain.clone());
    assert_eq!(crate::mutation_review::direct_write_refusal(&plain), None);
    for kind in ["client", "project"] {
        let profile = belongs_to(kind);
        store.add(profile.clone());
        let refusal = crate::mutation_review::direct_write_refusal(&profile);
        assert!(refusal.expect("refused").to_lowercase().contains("billing"));
        assert!(crate::mutation_review::allows_select_only(&profile));

        let mut managed = profile.clone();
        managed.id = ConnectionId::new();
        managed.provenance = ConnectionProvenance::Provisioned;
        store.add_provisioned(vec![managed.clone()]);
        assert_eq!(crate::mutation_review::direct_write_refusal(&managed), None);
        assert!(!store.names_without_entry(&managed).is_empty());
        // Only told, and only about the managed one.
        let names = store.names_without_entry(&managed);
        let told = store.managed_without_entry();
        assert_eq!(told.last(), Some(&(managed.name, names)));
        assert_eq!(told.len(), if kind == "client" { 1 } else { 2 });
    }
}

/// Connections and entries are synced one by one.
#[test]
fn a_connection_waits_for_its_entry() {
    let bench = Bench::new();
    let id = Uuid::new_v4();
    let mut profile = belongs_to("project");
    profile.project = Some("Orders".into());
    bench.store.apply_sync(|data| {
        data.profiles.push(profile.clone());
        vec![profile.id.0]
    });
    assert!(bench.selects_only(&profile));

    let project = ProjectEntity {
        id,
        name: "Orders".into(),
        color_hex: None,
        image_path: None,
        safety: SafetyFeatures::default(),
    };
    bench.store.apply_sync(|data| {
        data.projects.push(project);
        Vec::new()
    });
    assert!(!bench.selects_only(&profile));

    bench.store.apply_sync(|data| {
        data.projects.retain(|p| p.id != id);
        Vec::new()
    });
    assert!(bench.selects_only(&profile));
}

#[test]
fn an_environment_in_use_survives_a_synced_delete() {
    let bench = Bench::new();
    let profile = bench.connection("environment");
    bench.store.apply_sync(|data| {
        data.environments.clear();
        Vec::new()
    });
    assert!(bench.selects_only(&profile));
    assert_eq!(bench.store.environments().len(), 1);
}

/// The CLI and the MCP server answer the same cases.
#[test]
fn production_is_decided_as_in_the_cli() {
    let table = include_str!("../../../../crates/sqlly-core/tests/fixtures/production_cases.json");
    let table: serde_json::Value = serde_json::from_str(table).expect("JSON");
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("connections.json");
    std::fs::write(&path, table["store"].to_string()).expect("written");
    let store = ConnectionStore::from_path(path);
    assert_eq!(store.load_error(), None);
    let cases = table["cases"].as_array().expect("cases");
    assert_eq!(store.list().len(), cases.len());
    for profile in store.list() {
        let name = &profile.name;
        let case = cases.iter().find(|c| c["connection"] == name.as_str());
        let expected = case.expect("a case")["production"]
            .as_bool()
            .expect("an answer");
        let rules = Effective::effective_for_profile(&profile, &store);
        assert_eq!(rules.is_production, expected, "{name}");
    }
}

/// Two renames at once, and the name that a connection arrives with was the
/// name of something else before.
#[test]
fn a_connection_that_was_synced_keeps_the_name_it_came_with() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let other = Uuid::new_v4();
        assert_eq!(bench.save_as(kind, other, "Invoices", false), None);
        let arriving = bench.connection(kind);
        let mut staying = belongs_to(kind);
        staying.id = ConnectionId::new();
        staying.client = staying.client.map(|_| "Invoices".into());
        staying.project = staying.project.map(|_| "Invoices".into());
        bench.store.add(staying.clone());

        bench.store.apply_sync(|data| {
            let new_name = |id: Uuid, name: &mut String| {
                *name = if id == other { "Archive" } else { "Invoices" }.into();
            };
            match kind {
                "client" => data
                    .clients
                    .iter_mut()
                    .for_each(|e| new_name(e.id, &mut e.name)),
                _ => data
                    .projects
                    .iter_mut()
                    .for_each(|e| new_name(e.id, &mut e.name)),
            }
            let mut profiles = data.profiles.iter_mut();
            let profile = profiles.find(|p| p.id == arriving.id).expect("saved");
            for name in [&mut profile.client, &mut profile.project] {
                *name = name.take().map(|_| "Invoices".into());
            }
            vec![arriving.id.0]
        });
        let name = |profile| name_in(kind, &bench.saved(profile));
        assert_eq!(name(&arriving).as_deref(), Some("Invoices"));
        assert_eq!(name(&staying).as_deref(), Some("Archive"));
        assert!(bench.selects_only(&bench.saved(&arriving)), "{kind}");
        assert!(!bench.selects_only(&bench.saved(&staying)), "{kind}");
    }
}

#[test]
fn an_environment_in_use_keeps_its_name_when_it_was_renamed_elsewhere() {
    let bench = Bench::new();
    let profile = bench.connection("environment");
    let id = bench.id("environment");
    bench.store.apply_sync(|data| {
        for entity in &mut data.environments {
            entity.name.push_str(" old");
        }
        Vec::new()
    });
    assert!(bench.selects_only(&profile));
    let environments = bench.store.environments();
    let named = |id| {
        environments
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.name.clone())
    };
    assert_eq!(named(id).as_deref(), Some("Staging"));
    let unused = built_in_environments()[0].id;
    assert_eq!(named(unused).as_deref(), Some("Dev old"));
}

/// The form was filled before the rename, and there is a new entry with the
/// old name.
#[test]
fn a_form_saves_a_client_only_if_it_was_changed_there() {
    for kind in ["client", "project"] {
        let bench = Bench::new();
        let opened = bench.connection(kind);
        bench.save(kind, bench.id(kind), "Invoices");
        bench.save_as(kind, Uuid::new_v4(), "Billing", false);
        let groups = (opened.client.as_deref(), opened.project.as_deref());

        let mut unchanged = opened.clone();
        bench.store.keep_groups(&mut unchanged, groups, opened.id.0);
        assert_eq!(name_in(kind, &unchanged).as_deref(), Some("Invoices"));

        let mut changed = opened.clone();
        changed.client = changed.client.map(|_| "Other".into());
        changed.project = changed.project.map(|_| "Other".into());
        bench.store.keep_groups(&mut changed, groups, opened.id.0);
        assert_eq!(name_in(kind, &changed).as_deref(), Some("Other"));
    }
}

#[test]
fn an_import_sets_the_rules_of_everything_with_the_name() {
    let bench = Bench::new();
    let mut bundle = bench.store.export_bundle();
    bundle.profiles.clear();
    for kind in ["client", "project"] {
        let id = bench.id(kind);
        assert_eq!(bench.save_as(kind, id, "Billing", false), None);
        assert_eq!(bench.save_as(kind, Uuid::new_v4(), " billing", false), None);
    }
    bundle.clients[0].name = "BILLING ".into();
    bundle.projects[0].name = " Billing".into();
    bench.store.import_bundle(&bundle);
    let (clients, projects) = (bench.store.clients(), bench.store.projects());
    assert_eq!((clients.len(), projects.len()), (2, 2));
    assert!(clients.iter().all(|e| e.safety.only_allow_select));
    assert!(projects.iter().all(|e| e.safety.only_allow_select));
}
