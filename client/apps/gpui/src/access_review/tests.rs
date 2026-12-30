use std::sync::Arc;

use gpui::{AppContext as _, Entity, TestAppContext, WindowHandle};
use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_datatable::Selection;
use sqlly_i18n::{LANGUAGES, Language};
use sqlly_services::access_review::{
    AccessReview, AccountFlag, ChangeKind, Decision, GroupStatus, Notice, ReviewStore, ScopeState,
    compare_reviews,
};
use sqlly_services::security_simulator::MemorySnapshotKey;

use super::*;

fn review(name: &str, accounts: &[&str], finished: &str) -> AccessReview {
    let items: Vec<_> = accounts
        .iter()
        .map(|p| {
            serde_json::json!({
                "key": "", "server": "db:1433", "database": "Sales", "kind": "role_membership",
                "principal": p, "principal_id": p, "principal_kind": "database_user",
                "entitlement": "db_owner", "entitlement_id": "db_owner", "elevation": "elevated",
            })
        })
        .collect();
    let mut review: AccessReview = serde_json::from_value(serde_json::json!({
        "format": "sqlly-access-review", "format_version": sqlly_services::access_review::REVIEW_VERSION,
        "id": uuid::Uuid::new_v4().to_string(), "name": name,
        "started_at_utc": finished, "finished_at_utc": finished, "tool_version": "t",
        "servers": [{
            "address": "db:1433", "connection_name": "Prod", "engine": DatabaseType::SqlServer,
            "databases_seen": ["Sales"],
        }],
        "scopes": [{
            "server": "db:1433", "database": "Sales", "state": "complete", "reasons": [],
            "collected_at_utc": finished,
        }],
        "items": items, "effective": [], "warnings": [], "queries": [], "decisions": [],
        "groups": [{
            "server": "db:1433", "group": "CORP\\Finance", "status": "not_expanded",
            "source": "unread", "members": [], "notes": [{ "code": "server_text", "text": "error code 0x5" }],
        }],
        "content_sha256": "",
    }))
    .expect("review shape");
    for i in &mut review.items {
        i.key = i.compute_key();
        if i.principal.contains('\\') {
            i.flags.insert(AccountFlag::DirectoryGroup);
        }
    }
    review.seal();
    review
}

fn connection(name: &str, engine: DatabaseType) -> ConnectionProfile {
    let mut p = ConnectionProfile::azure_sql_entra_browser(name, name, "master");
    p.database_type = engine;
    p
}

fn mount(
    cx: &mut TestAppContext,
    profiles: Vec<ConnectionProfile>,
    dir: &std::path::Path,
) -> (WindowHandle<gpui_component::Root>, Entity<AccessReviewView>) {
    mount_on(
        cx,
        profiles,
        ReviewStore::new(dir, Arc::new(MemorySnapshotKey::default())),
    )
}

fn mount_on(
    cx: &mut TestAppContext,
    profiles: Vec<ConnectionProfile>,
    store: ReviewStore,
) -> (WindowHandle<gpui_component::Root>, Entity<AccessReviewView>) {
    let window = cx.add_window(|window, cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
        let router = ServiceRouter::new(sqlly_services::Services::new());
        let view =
            cx.new(|cx| AccessReviewView::new(router, profiles, None, Some(store), window, cx));
        gpui_component::Root::new(view, window, cx)
    });
    let view = window
        .update(cx, |root, _, _| {
            root.view()
                .clone()
                .downcast::<AccessReviewView>()
                .expect("view inside Root")
        })
        .expect("window");
    (window, view)
}

fn select(view: &AccessReviewView, selection: Selection, cx: &mut gpui::App) {
    let state = view
        .access_grid
        .as_ref()
        .expect("grid")
        .read(cx)
        .state
        .clone();
    state.update(cx, |s, _| s.selection = selection);
}

/// Otherwise the next review looks as if it had no access in it.
#[gpui::test]
fn another_review_opens_without_the_old_search_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(review("Q3", &["ann", "bob"], "2026-09-24T10:00:00Z"), cx);
                v.empty_outdated_search(window, cx);
                v.search_input
                    .update(cx, |i, cx| i.set_value("bob", window, cx));
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible, [1]);

                v.show(review("Q4", &["cat", "dan"], "2026-12-24T10:00:00Z"), cx);
                assert_eq!(v.visible, [0, 1], "all of it, before the next frame too");
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.empty_outdated_search(window, cx);
                assert_eq!(v.search_input.read(cx).value().as_ref(), "");
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible, [0, 1]);

                v.search_input
                    .update(cx, |i, cx| i.set_value("dan", window, cx));
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible, [1], "a new search works");
            });
        })
        .unwrap();
}

/// The form must not name an address that is no longer read.
#[gpui::test]
fn open_tabs_follow_an_edited_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut prod = connection("prod", DatabaseType::SqlServer);
    let gone = connection("gone", DatabaseType::SqlServer);
    let both = vec![prod.clone(), gone.clone()];
    let (_, first) = mount(cx, both.clone(), dir.path());
    let (_, second) = mount(cx, both, dir.path());
    for view in [&first, &second] {
        view.update(cx, |v, _| v.selected = [prod.id.0, gone.id.0].into());
    }

    prod.server = "moved.example".to_string();
    // Called from inside an update of a tab, as an event of the tab can lead here.
    first.update(cx, |_, cx| {
        saved_connections_changed(vec![prod.clone()], cx);
    });
    cx.run_until_parked();

    for view in [&first, &second] {
        view.read_with(cx, |v, _| {
            assert_eq!(v.profiles.len(), 1);
            assert_eq!(v.profiles[0].server, "moved.example");
            assert_eq!(v.selected, [prod.id.0].into());
        });
    }
}

#[gpui::test]
fn bulk_decisions_need_a_name_and_update_rows_in_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(
                    review("Q4", &["ann", "bob", "cat"], "2026-12-24T10:00:00Z"),
                    cx,
                );
                let grid = v.access_grid.clone().expect("grid");
                select(v, Selection::RowRange(0, 1), cx);
                v.decide(Decision::Keep, cx);
                assert!(
                    v.status.as_ref().is_some_and(|s| s.failed),
                    "no reviewer yet"
                );
                assert!(v.review.as_ref().unwrap().decisions.is_empty());

                v.reviewer_input
                    .update(cx, |i, cx| i.set_value("Lee", window, cx));
                v.decide(Decision::Revoke, cx);
                let review = v.review.as_ref().unwrap();
                assert_eq!(review.decisions[0].items.len(), 2);
                assert_eq!(
                    v.access_grid.as_ref(),
                    Some(&grid),
                    "scroll and sort survive"
                );
                assert_eq!(v.selected_keys(cx).len(), 2);
                let script = v.revoke_text().expect("script");
                assert!(script.contains("DROP MEMBER [ann]"));

                v.filter = AccessFilter::Undecided;
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible, [2]);
            });
        })
        .unwrap();
}

#[gpui::test]
fn a_late_or_cancelled_collection_is_dropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let profiles = vec![
        connection("a", DatabaseType::SqlServer),
        connection("r", DatabaseType::Redis),
    ];
    let (window, view) = mount(cx, profiles, dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(
                    v.profiles.len(),
                    1,
                    "only engines a review can read are offered"
                );
                v.start(cx);
                assert!(
                    v.status.as_ref().is_some_and(|s| s.failed),
                    "a name is required"
                );
                v.name_input
                    .update(cx, |i, cx| i.set_value("Q4", window, cx));
                let id = v.profiles[0].id.0;
                v.include_connection(id, cx);
                v.start(cx);
                assert!(matches!(v.work, Work::Preparing));
                let asked = v.generation;
                v.cancel_collection(cx);
                v.collect_from(asked, v.profiles.clone(), cx);
                assert!(
                    matches!(v.work, Work::Idle),
                    "sign-in finished after Cancel"
                );
                v.finish(
                    asked,
                    Ok(review("late", &["x"], "2026-12-24T10:00:00Z")),
                    cx,
                );
                assert!(v.review.is_none());
            });
        })
        .unwrap();
}

#[gpui::test]
fn every_page_renders_and_an_unread_group_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |root, window, cx| {
            view.update(cx, |v, cx| {
                let old = review("Q3", &["ann"], "2026-09-24T10:00:00Z");
                let mut new = review("Q4", &["ann", "CORP\\Finance"], "2026-12-24T10:00:00Z");
                new.scopes[0].state = ScopeState::Complete;
                v.show(new, cx);
                v.baseline = Some(old);
                v.recompare(cx);
                let c = v.comparison.as_ref().unwrap();
                assert_eq!(c.count(ChangeKind::Added), 1);
                v.filter = AccessFilter::New;
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible.len(), 1);
                let r = v.review.as_ref().unwrap();
                assert_eq!(r.groups[0].status, GroupStatus::NotExpanded);
                let label = render::people_label(r, &r.items[v.visible[0]]);
                assert_eq!(label, localization::text("access_review.people.not_known"));
                select(v, Selection::Row(0), cx);
                v.person_input
                    .update(cx, |i, cx| i.set_value("CORP\\lee", window, cx));
            });
            for page in Page::ALL {
                view.update(cx, |v, _| v.page = page);
                let _ = gpui::Render::render(root, window, cx);
                view.update(cx, |v, cx| {
                    let _ = gpui::Render::render(v, window, cx);
                });
            }
        })
        .unwrap();
}

#[gpui::test]
fn built_in_accounts_are_hidden_until_asked_for(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                let mut r = review("Q4", &["##MS_Agent##", "ann"], "2026-12-24T10:00:00Z");
                r.items[0].flags.insert(AccountFlag::System);
                v.show(r, cx);
                assert_eq!(v.visible, [1]);
                v.show_builtin = true;
                v.rebuild_access_grid(cx);
                assert_eq!(v.visible, [0, 1]);
            });
        })
        .unwrap();
}

#[gpui::test]
fn deleting_a_saved_review_takes_two_clicks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                let saved = review("Q3", &["ann"], "2026-09-24T10:00:00Z");
                let store = v.store.clone().unwrap();
                store.save(&saved).unwrap();
                v.delete_saved(saved.id.clone(), cx);
                assert!(store.load(&saved.id).is_ok());
                v.delete_saved(saved.id.clone(), cx);
                assert!(store.load(&saved.id).is_err());
            });
        })
        .unwrap();
}

/// One notice for every `services.access_review.*` entry, built from its placeholders.
fn every_notice() -> Vec<Notice> {
    let catalog: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../crates/sqlly-i18n/translations/en.json"
    ))
    .unwrap();
    let entries = catalog["services"]["access_review"].as_object().unwrap();
    entries
        .iter()
        .map(|(code, entry)| {
            let mut saved = serde_json::json!({ "code": code });
            for part in entry["value"].as_str().unwrap().split('{').skip(1) {
                let name = part.split('}').next().unwrap();
                saved[name] = match name {
                    "limit" => 500.into(),
                    "names" | "path" | "ways" | "policies" | "places" | "accounts" | "rights"
                    | "grantors" => {
                        serde_json::json!(["CORP\\A", "CORP\\B"])
                    }
                    "error" | "reason" => serde_json::json!({ "code": "connection_ended" }),
                    _ => std::format!("<{name}>").into(),
                };
            }
            serde_json::from_value(saved).unwrap_or_else(|e| panic!("{code}: {e}"))
        })
        .collect()
}

#[test]
fn every_notice_is_shown_in_the_chosen_language() {
    let notices = every_notice();
    for language in LANGUAGES.iter().map(|l| l.language) {
        let _guard = localization::test_language(language);
        for notice in &notices {
            let shown = localization::message(notice.message());
            let english = notice.to_string();
            assert!(!shown.contains(['{', '}']), "{language:?}: {shown}");
            if language == Language::English {
                assert_eq!(shown, english, "the evidence and the catalog must agree");
            } else {
                assert_ne!(shown, english, "{language:?}");
            }
        }
    }
    let raw: Notice =
        serde_json::from_value(serde_json::json!({ "code": "server_text", "text": "Msg 15404" }))
            .unwrap();
    let _guard = localization::test_language(Language::German);
    assert_eq!(localization::message(raw.message()), "Msg 15404");
}

#[test]
fn hashes_and_comparisons_are_the_same_in_every_language() {
    let mut old = review("Q3", &["ann"], "2026-09-24T10:00:00Z");
    let mut new = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    old.scopes[0].state = ScopeState::Partial;
    old.scopes[0].reasons = vec![Notice::NoViewDefinition];
    new.groups[0].notes = every_notice();
    new.servers.push(old.servers[0].clone());
    new.servers[1].address = "other:1433".to_string();

    let mut seen = Vec::new();
    let mut shown = std::collections::BTreeSet::new();
    for language in LANGUAGES.iter().map(|l| l.language) {
        let _guard = localization::test_language(language);
        old.seal();
        new.seal();
        let c = compare_reviews(&old, &new, &[], "2026-12-24");
        assert_eq!(c.count(ChangeKind::UnconfirmedAddition), 1);
        shown.insert(render::notice_line(&c.changes[0].detail));
        shown.insert(render::notice_line(&c.notes));
        seen.push((
            new.content_sha256.clone(),
            serde_json::to_string(&new).unwrap(),
            serde_json::to_string(&c).unwrap(),
        ));
    }
    assert_eq!(shown.len(), 2 * LANGUAGES.len());
    seen.dedup();
    assert_eq!(seen.len(), 1);
}

#[gpui::test]
fn a_decision_made_during_a_save_survives_closing_the_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    let (id, store) = window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.reviewer_input
                    .update(cx, |i, cx| i.set_value("Lee", window, cx));
                v.show(review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z"), cx);
                for (row, decision) in [(0, Decision::Keep), (1, Decision::Revoke)] {
                    select(v, Selection::Row(row), cx);
                    v.decide(decision, cx);
                }
                let saved = (v.review.as_ref().unwrap().id.clone(), v.store.clone());
                window.remove_window();
                saved
            })
        })
        .unwrap();
    drop(view);
    cx.run_until_parked();
    let (saved, integrity) = store.unwrap().load(&id).expect("saved");
    assert!(integrity.is_intact());
    assert_eq!(saved.decisions.len(), 2);
}

/// A store whose folder is a file, so every save fails until the file is gone.
fn blocked_library() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::write(&root, "in the way").unwrap();
    (dir, root)
}

fn decide_all(
    v: &mut AccessReviewView,
    decision: Decision,
    window: &mut Window,
    cx: &mut Context<AccessReviewView>,
) {
    v.reviewer_input
        .update(cx, |i, cx| i.set_value("Lee", window, cx));
    let last = v.visible.len() - 1;
    select(v, Selection::RowRange(0, last), cx);
    v.decide(decision, cx);
}

/// Reopening the tab while a save has not reached the disk shows the newest decisions, so the
/// next decision is added to them and not to the older file.
#[gpui::test]
fn a_tab_reopened_before_the_save_lands_has_the_newest_decisions(cx: &mut TestAppContext) {
    let (_dir, root) = blocked_library();
    let (window, view) = mount(cx, Vec::new(), &root);
    let id = window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z"), cx);
                decide_all(v, Decision::Keep, window, cx);
                window.remove_window();
                v.review.as_ref().unwrap().id.clone()
            })
        })
        .unwrap();
    drop(view);
    cx.run_until_parked();

    let (window, view) = mount(cx, Vec::new(), &root);
    cx.run_until_parked();
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                let (names, _) = v.saves.failed().expect("still not saved, and said so");
                assert_eq!(names, ["Q4"]);
                v.open_saved(id.clone(), cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    std::fs::remove_file(&root).unwrap();
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(v.review.as_ref().expect("opened").decisions.len(), 1);
                decide_all(v, Decision::Revoke, window, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, _| assert!(v.saves.failed().is_none()));
    let store = ReviewStore::new(&root, Arc::new(MemorySnapshotKey::default()));
    let store = view.read_with(cx, |v, _| v.store.clone()).unwrap_or(store);
    let (saved, integrity) = store.load(&id).expect("saved");
    assert!(integrity.is_intact());
    assert_eq!(saved.decisions.len(), 2);
}

#[gpui::test]
fn a_failed_save_is_written_by_trying_again(cx: &mut TestAppContext) {
    let (_dir, root) = blocked_library();
    let (window, view) = mount(cx, Vec::new(), &root);
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(review("Q4", &["ann"], "2026-12-24T10:00:00Z"), cx);
                decide_all(v, Decision::Keep, window, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    std::fs::remove_file(&root).unwrap();
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                assert!(v.saves.failed().is_some());
                v.write_waiting(cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(v.saves.failed().is_none());
        let id = &v.review.as_ref().unwrap().id;
        assert!(v.store.as_ref().unwrap().load(id).is_ok());
    });
}

#[gpui::test]
fn a_limit_is_accepted_by_name_and_only_in_this_review(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |root, window, cx| {
            view.update(cx, |v, cx| {
                let mut r = review("Q4", &["ann"], "2026-12-24T10:00:00Z");
                r.groups[0].status = GroupStatus::Unverified;
                r.seal();
                assert!(r.is_incomplete());
                v.show(r, cx);
                v.page = Page::Evidence;
                v.accept(GapKind::UnverifiedGroups, cx);
                assert!(v.status.as_ref().is_some_and(|s| s.failed), "no name yet");
                assert!(v.review.as_ref().unwrap().acceptances.is_empty());
            });
            let _ = gpui::Render::render(root, window, cx);
            view.update(cx, |v, cx| {
                let _ = gpui::Render::render(v, window, cx);
                v.reviewer_input
                    .update(cx, |i, cx| i.set_value("Lee", window, cx));
                v.accept(GapKind::UnverifiedGroups, cx);
                let accepted = v.review.as_ref().unwrap();
                assert!(!accepted.is_incomplete());
                assert_eq!(accepted.acceptances[0].accepted_by, "Lee");
                let _ = gpui::Render::render(v, window, cx);
            });
        })
        .unwrap();
}

#[gpui::test]
fn another_server_is_accepted_with_a_name_and_a_reason(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                let mut old = review("Q3", &["ann"], "2026-09-24T10:00:00Z");
                old.servers[0].reported_name = Some("SQL01".to_string());
                old.seal();
                let mut new = review("Q4", &["ann"], "2026-12-24T10:00:00Z");
                new.servers[0].reported_name = Some("SQL02".to_string());
                new.seal();
                v.show(new, cx);
                v.baseline = Some(old);
                v.recompare(cx);
                v.page = Page::Evidence;
                let _ = gpui::Render::render(v, window, cx);
                v.reviewer_input
                    .update(cx, |i, cx| i.set_value("Lee", window, cx));
                v.accept(GapKind::OtherServer, cx);
                assert!(v.status.as_ref().is_some_and(|s| s.failed), "no reason");
                v.accept_reason_input
                    .update(cx, |i, cx| i.set_value("failover", window, cx));
                v.accept(GapKind::OtherServer, cx);
                let accepted = &v.review.as_ref().unwrap().acceptances;
                assert_eq!(accepted.len(), 1);
                assert_eq!(accepted[0].servers[0].before, "SQL01");
                let notes = &v.comparison.as_ref().unwrap().notes;
                assert!(
                    (notes.iter()).any(|n| matches!(n, Notice::ServerChangeAccepted { .. })),
                    "{notes:?}"
                );
                let _ = gpui::Render::render(v, window, cx);
            });
        })
        .unwrap();
}

#[gpui::test]
fn an_unread_group_is_accepted_as_what_it_is(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(review("Q4", &["ann"], "2026-12-24T10:00:00Z"), cx);
                v.page = Page::Evidence;
                v.reviewer_input
                    .update(cx, |i, cx| i.set_value("Lee", window, cx));
                assert_eq!(
                    v.review.as_ref().unwrap().groups[0].status,
                    GroupStatus::NotExpanded
                );
                v.accept(GapKind::UnverifiedGroups, cx);
                assert!(v.review.as_ref().unwrap().is_incomplete());
                let _ = gpui::Render::render(v, window, cx);
                v.accept(GapKind::UnreadGroups, cx);
                assert!(v.status.as_ref().is_some_and(|s| s.failed), "none ticked");
                assert!(v.review.as_ref().unwrap().acceptances.is_empty());
                let place = v.review.as_ref().unwrap().open_gaps()[0].place();
                v.ticked_groups.insert(place);
                v.accept(GapKind::UnreadGroups, cx);
                let accepted = v.review.as_ref().unwrap();
                assert!(!accepted.is_incomplete());
                assert_eq!(accepted.acceptances[0].groups.len(), 1);
                let _ = gpui::Render::render(v, window, cx);
            });
        })
        .unwrap();
}

#[gpui::test]
fn notes_a_spreadsheet_changed_wait_for_an_answer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show(review("Q4", &["ann"], "2026-12-24T10:00:00Z"), cx);
                v.note_input
                    .update(cx, |i, cx| i.set_value("0042", window, cx));
                decide_all(v, Decision::Keep, window, cx);
                let sheet = decision_sheet_csv(v.review.as_ref().unwrap(), None);
                let saved = sheet.replace("0042", "42").into_bytes();

                v.apply_sheet("s.csv", saved.clone(), false, cx);
                assert_eq!(v.sheet_questions.as_ref().unwrap().questions.len(), 1);
                v.page = Page::Evidence;
                let _ = gpui::Render::render(v, window, cx);
                v.answer_sheet_questions(false, cx);
                assert!(v.sheet_questions.is_none());
                assert_eq!(v.review.as_ref().unwrap().decisions.len(), 1);

                v.apply_sheet("s.csv", saved, false, cx);
                v.answer_sheet_questions(true, cx);
                assert!(v.sheet_questions.is_none());
                assert_eq!(v.review.as_ref().unwrap().decisions[1].note, "42");
            });
        })
        .unwrap();
}

#[gpui::test]
fn a_column_left_out_is_worded_in_the_chosen_language(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, view) = mount(cx, Vec::new(), dir.path());
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                let mut r = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
                let i = &mut r.items[0];
                i.kind = sqlly_services::access_review::AssignmentKind::Permission;
                i.entitlement = "SELECT".to_string();
                i.resource = Some("hr.pay".to_string());
                i.columns = vec!["amount".to_string()];
                (i.denied, i.exception) = (true, true);
                v.show(r, cx);
                let mut words = std::collections::BTreeSet::new();
                for language in LANGUAGES.iter().map(|l| l.language) {
                    let _guard = localization::test_language(language);
                    let shown = localization::format(
                        "access_review.access.right_except",
                        &[("right", "SELECT on hr.pay"), ("columns", "amount")],
                    );
                    // The search looks at what is on screen.
                    assert_eq!(v.compute_visible(&shown), [0], "{language:?}: {shown}");
                    words.insert(shown);
                }
                // The two Chinese catalogs agree on this one.
                assert_eq!(words.len(), LANGUAGES.len() - 1, "{words:?}");
            });
        })
        .unwrap();
}

#[test]
fn a_saved_file_is_replaced_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let names = || std::fs::read_dir(dir.path()).unwrap().count();
    let path = dir.path().join("decisions.csv");
    save_picked(&path, "old").unwrap();
    // Another name of the old file: writing in place would change it too.
    let old = dir.path().join("old.csv");
    std::fs::hard_link(&path, &old).unwrap();
    save_picked(&path, "new").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
    assert_eq!(names(), 2);

    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    assert!(save_picked(&folder, "new").is_err());
    assert_eq!(names(), 3, "no temporary file");
}

#[cfg(unix)]
#[test]
fn a_file_written_in_place_is_readable_only_by_this_user() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("review.json");
    write_in_place(&path, "a longer review").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    write_in_place(&path, "short").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "short");
}

// ---- opening a review file that is already in the library ----

/// `review` with one more decision per row.
fn decided(review: &AccessReview, rows: &[usize], decision: Decision) -> AccessReview {
    let mut r = review.clone();
    for row in rows {
        let keys = [r.items[*row].key.clone()];
        record_decision(&mut r, &keys, decision, "Lee", "", "2026-12-24T11:00:00Z").unwrap();
    }
    r
}

/// What `open_file` hands over: the review as the file has it.
fn from_file(review: &AccessReview) -> AccessReview {
    let (review, integrity) = AccessReview::from_json(&review.to_json()).unwrap();
    assert!(integrity.is_intact());
    review
}

/// Opens the file in a new tab. Returns the review on screen and the status line.
fn open_as_file(
    cx: &mut TestAppContext,
    store: &ReviewStore,
    file: &AccessReview,
) -> (AccessReview, String) {
    let (window, view) = mount_on(cx, Vec::new(), store.clone());
    cx.run_until_parked();
    let file = from_file(file);
    window
        .update(cx, |_, _, cx| {
            view.update(cx, |v, cx| {
                v.take_file("from-lee.json".to_string(), file, cx)
            })
        })
        .unwrap();
    cx.run_until_parked();
    let shown = view.read_with(cx, |v, _| (v.review.clone().expect("shown"), status(v)));
    // The next file goes into a new tab, not to this one.
    view.update(cx, |v, cx| v.close(cx));
    shown
}

fn status(v: &AccessReviewView) -> String {
    let message = (v.status.as_ref()).map(|s| localization::message(s.message.clone()));
    message.unwrap_or_default()
}

fn library(reviews: &[&AccessReview]) -> (tempfile::TempDir, ReviewStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ReviewStore::new(dir.path(), Arc::new(MemorySnapshotKey::default()));
    for r in reviews {
        store.save(r).unwrap();
    }
    (dir, store)
}

#[gpui::test]
fn opening_a_review_file_again_keeps_the_saved_decisions(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let file = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let mine = decided(&file, &[0], Decision::Revoke);
    let (_dir, store) = library(&[&mine]);
    let (shown, status) = open_as_file(cx, &store, &file);
    assert_eq!(shown, mine);
    assert!(status.contains("already one of your saved"), "{status}");
    assert_eq!(store.load(&file.id).unwrap().0, mine);
    assert_eq!(store.list().unwrap().0.len(), 1);

    // A file nobody has opened before says nothing special.
    let new = review("Q3", &["ann"], "2026-09-24T10:00:00Z");
    let (shown, status) = open_as_file(cx, &store, &new);
    assert_eq!((shown, status.as_str()), (new, ""));
    assert_eq!(store.list().unwrap().0.len(), 2);
}

#[gpui::test]
fn a_review_file_with_more_decisions_updates_the_saved_copy(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let mine = decided(
        &review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z"),
        &[0],
        Decision::Keep,
    );
    let theirs = decided(&mine, &[1], Decision::Revoke);
    let (_dir, store) = library(&[&mine]);
    let (shown, status) = open_as_file(cx, &store, &theirs);
    assert_eq!(shown.decisions, theirs.decisions);
    assert!(status.contains("from-lee.json has decisions"), "{status}");
    assert_eq!(store.load(&mine.id).unwrap().0.decisions, theirs.decisions);
    assert_eq!(store.list().unwrap().0.len(), 1);
}

#[gpui::test]
fn a_review_file_with_other_decisions_is_kept_next_to_the_saved_copy(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let file = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let mine = decided(&file, &[0], Decision::Keep);
    let theirs = decided(&file, &[0, 1], Decision::Revoke);
    let (_dir, store) = library(&[&mine]);
    let (shown, status) = open_as_file(cx, &store, &theirs);
    assert!(status.contains("different decisions"), "{status}");
    assert_eq!(shown.decisions, theirs.decisions);
    assert_eq!(store.load(&file.id).unwrap().0, mine, "untouched");
    let (copy, integrity) = store.load(shown.library_id()).unwrap();
    assert!(integrity.is_intact(), "the hashes are those of the file");
    assert_eq!(copy.decisions, theirs.decisions);
    assert_eq!(copy.to_json(), theirs.to_json(), "and so is a new file");
    let names = |store: &ReviewStore| {
        let mut names: Vec<String> = (store.list().unwrap().0.into_iter())
            .map(|s| s.name)
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&store), ["Q4", "Q4 (from-lee.json)"]);

    // Either file again opens its own copy and adds none, also with a decision made since.
    let more = decided(&copy, &[0], Decision::Keep);
    store.save(&more).unwrap();
    for (file, saved) in [(&theirs, &more), (&mine, &mine)] {
        let (shown, status) = open_as_file(cx, &store, file);
        assert_eq!(&shown, saved);
        assert!(status.contains("already one of your saved"), "{status}");
    }
    assert_eq!(names(&store).len(), 2);
}

/// The newest decisions are in the queue and not on disk yet.
#[gpui::test]
fn a_review_file_does_not_replace_a_copy_that_waits_to_be_saved(cx: &mut TestAppContext) {
    let file = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let mine = decided(&file, &[0], Decision::Keep);
    let (_dir, store) = library(&[&file]);
    SaveQueue::of(&store).add(mine.clone());
    let (shown, _) = open_as_file(cx, &store, &file);
    assert_eq!(shown, mine);
    assert_eq!(store.load(&file.id).unwrap().0, mine);
}

/// A saved copy that cannot be read may hold decisions, so nothing is written over it.
#[gpui::test]
fn a_review_file_never_replaces_an_unreadable_copy(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let file = review("Q4", &["ann"], "2026-12-24T10:00:00Z");
    let (dir, store) = library(&[&file]);
    let saved = dir.path().join(std::format!("{}.sqlly-review", file.id));
    std::fs::write(&saved, "damaged").unwrap();
    let (shown, status) = open_as_file(cx, &store, &file);
    assert!(status.contains("nothing was replaced"), "{status}");
    assert_ne!(shown.library_id(), file.id);
    assert_eq!(std::fs::read(&saved).unwrap(), b"damaged");
    assert!(store.load(shown.library_id()).is_ok());
}

// ---- one review in two tabs, or in two programs ----

type Tab = (WindowHandle<gpui_component::Root>, Entity<AccessReviewView>);

/// A tab that loaded the review before anybody else decided on it.
fn tab_with(cx: &mut TestAppContext, store: &ReviewStore, review: &AccessReview) -> Tab {
    let tab = mount_on(cx, Vec::new(), store.clone());
    cx.run_until_parked();
    let review = review.clone();
    tab.1.update(cx, |v, cx| v.show(review, cx));
    tab
}

fn decide_row(cx: &mut TestAppContext, tab: &Tab, row: usize, decision: Decision, who: &str) {
    let (window, view) = tab;
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.reviewer_input
                    .update(cx, |i, cx| i.set_value(who.to_string(), window, cx));
                select(v, Selection::Row(row), cx);
                v.decide(decision, cx);
            });
        })
        .unwrap();
}

/// The review on screen: its key in the library, and the decision on each row.
fn on_screen(cx: &mut TestAppContext, tab: &Tab) -> (String, Vec<Option<Decision>>) {
    tab.1.read_with(cx, |v, _| {
        let review = v.review.as_ref().expect("shown");
        (review.library_id().to_string(), rows_of(review))
    })
}

fn rows_of(review: &AccessReview) -> Vec<Option<Decision>> {
    let decided = current_decisions(review);
    let row =
        |i: &sqlly_services::access_review::AccessItem| decided.get(&i.key).map(|d| d.decision);
    review.items.iter().map(row).collect()
}

fn on_disk(store: &ReviewStore, id: &str) -> Vec<Option<Decision>> {
    let (review, integrity) = store.load(id).expect("saved");
    assert!(integrity.is_intact());
    rows_of(&review)
}

const KEEP: Option<Decision> = Some(Decision::Keep);
const REVOKE: Option<Decision> = Some(Decision::Revoke);

#[gpui::test]
fn two_tabs_on_one_review_keep_the_decisions_of_both(cx: &mut TestAppContext) {
    // With the first save already on disk, and with it still waiting.
    for park in [true, false] {
        let start = review("Q4", &["ann", "bob", "cat"], "2026-12-24T10:00:00Z");
        let (_dir, store) = library(&[&start]);
        let (one, two) = (tab_with(cx, &store, &start), tab_with(cx, &store, &start));
        decide_row(cx, &one, 0, Decision::Keep, "Kim");
        if park {
            cx.run_until_parked();
        }
        decide_row(cx, &two, 1, Decision::Revoke, "Lee");
        cx.run_until_parked();
        let both = vec![KEEP, REVOKE, None];
        assert_eq!(on_disk(&store, &start.id), both);
        assert_eq!(on_screen(cx, &two), (start.id.clone(), both));
        decide_row(cx, &one, 2, Decision::Keep, "Kim");
        cx.run_until_parked();
        let all = vec![KEEP, REVOKE, KEEP];
        assert_eq!(on_disk(&store, &start.id), all);
        assert_eq!(on_screen(cx, &one), (start.id.clone(), all));
        assert_eq!(store.load(&start.id).unwrap().0.decisions.len(), 3);
        assert_eq!(store.list().unwrap().0.len(), 1);
    }
}

#[gpui::test]
fn two_tabs_that_decide_differently_end_with_two_copies(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    for park in [true, false] {
        let start = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
        let (_dir, store) = library(&[&start]);
        let (one, two) = (tab_with(cx, &store, &start), tab_with(cx, &store, &start));
        decide_row(cx, &one, 0, Decision::Keep, "Kim");
        if park {
            cx.run_until_parked();
        }
        decide_row(cx, &two, 0, Decision::Revoke, "Lee");
        cx.run_until_parked();
        let said = two.1.read_with(cx, |v, _| status(v));
        assert!(said.contains("Both versions are saved"), "{said}");
        assert!(said.contains("Q4 (Lee, "), "{said}");
        // Each goes on in its own copy.
        decide_row(cx, &two, 1, Decision::Revoke, "Lee");
        decide_row(cx, &one, 1, Decision::Keep, "Kim");
        cx.run_until_parked();
        assert_eq!(on_disk(&store, &start.id), [KEEP, KEEP]);
        assert_eq!(on_screen(cx, &one), (start.id.clone(), vec![KEEP, KEEP]));
        let (copy, shown) = on_screen(cx, &two);
        assert_ne!(copy, start.id);
        assert_eq!(shown, [REVOKE, REVOKE]);
        assert_eq!(on_disk(&store, &copy), [REVOKE, REVOKE]);
        assert_eq!(store.list().unwrap().0.len(), 2);
    }
}

/// The other program writes to the same folder; this one hears nothing of it.
#[gpui::test]
fn a_second_program_on_the_same_reviews_loses_nothing(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let start = review("Q4", &["ann", "bob", "cat"], "2026-12-24T10:00:00Z");
    let (_dir, store) = library(&[&start]);
    let tab = tab_with(cx, &store, &start);
    let theirs = decided(&start, &[0], Decision::Keep);
    store.save(&theirs).unwrap();
    decide_row(cx, &tab, 1, Decision::Revoke, "Kim");
    cx.run_until_parked();
    let both = vec![KEEP, REVOKE, None];
    assert_eq!(on_disk(&store, &start.id), both);
    assert_eq!(on_screen(cx, &tab), (start.id.clone(), both));
    let said = tab.1.read_with(cx, |v, _| status(v));
    assert!(said.contains("changed somewhere else"), "{said}");

    let theirs = decided(&store.load(&start.id).unwrap().0, &[2], Decision::Keep);
    store.save(&theirs).unwrap();
    // The second decision is made before the first one is written.
    decide_row(cx, &tab, 2, Decision::Revoke, "Kim");
    decide_row(cx, &tab, 1, Decision::Keep, "Kim");
    cx.run_until_parked();
    assert_eq!(on_disk(&store, &start.id), [KEEP, REVOKE, KEEP]);
    let (copy, shown) = on_screen(cx, &tab);
    assert_ne!(copy, start.id);
    assert_eq!(shown, [KEEP, KEEP, REVOKE]);
    decide_row(cx, &tab, 0, Decision::Revoke, "Kim");
    cx.run_until_parked();
    assert_eq!(on_disk(&store, &copy), [REVOKE, KEEP, REVOKE]);
    assert_eq!(
        store.list().unwrap().0.len(),
        2,
        "one second copy, not more"
    );
}

/// A decision that arrives while an older copy is being written follows it into the second copy.
#[test]
fn a_newer_copy_follows_the_written_one() {
    let start = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let (_dir, store) = library(&[&decided(&start, &[0], Decision::Keep)]);
    let queue = SaveQueue::default();
    let first = decided(&start, &[0], Decision::Revoke);
    let (_, ticket) = queue.add(first.clone());
    let written = store.save(&first).unwrap();
    assert_eq!(written.kept, Kept::Both);
    let (_, newer) = queue.add(decided(&first, &[1], Decision::Revoke));
    queue.land(&mut queue.waiting(), &start.id, ticket, &written);
    let copy = written.review.library_id().to_string();
    // Known at once: a third decision goes into the same copy.
    let early = queue
        .landed(&start.id, newer)
        .expect("the tab can ask before it is written");
    assert_eq!(early.review.library_id(), copy);
    assert_eq!(rows_of(&early.review), [REVOKE, REVOKE]);
    assert_eq!(queue.waiting().keys().collect::<Vec<_>>(), [&copy]);
    queue.write_all(&store);
    assert!(queue.waiting().is_empty());
    let landed = queue.landed(&start.id, newer);
    let landed = landed.expect("the tab is told where it went");
    assert_eq!(
        (landed.kept, landed.review.library_id()),
        (Kept::Both, copy.as_str())
    );
    assert_eq!(on_disk(&store, &copy), [REVOKE, REVOKE]);
    assert_eq!(on_disk(&store, &start.id), [KEEP, None]);
    assert_eq!(store.list().unwrap().0.len(), 2);
}

#[gpui::test]
fn opening_a_review_again_goes_to_the_tab_that_has_it(cx: &mut TestAppContext) {
    let _guard = localization::test_language(Language::English);
    let start = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let (_dir, store) = library(&[&start]);
    let one = tab_with(cx, &store, &start);
    let two = mount_on(cx, Vec::new(), store.clone());
    cx.run_until_parked();
    let forward = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = forward.clone();
    cx.update(|cx| {
        cx.subscribe(&one.1, move |_, event: &AccessReviewEvent, _| {
            if matches!(event, AccessReviewEvent::BringForward) {
                count.set(count.get() + 1);
            }
        })
        .detach();
    });
    let id = start.id.clone();
    two.1.update(cx, |v, cx| v.open_saved(id, cx));
    cx.run_until_parked();
    assert_eq!(forward.get(), 1);
    two.1.read_with(cx, |v, _| {
        assert!(v.review.is_none());
        assert!(status(v).contains("another window"), "{}", status(v));
    });
    one.1.read_with(cx, |v, _| assert_eq!(v.page, Page::Access));

    // A file with more decisions goes there too, and what it adds is shown and saved.
    let file = from_file(&decided(&start, &[1], Decision::Keep));
    two.1
        .update(cx, |v, cx| v.take_file("lee.json".to_string(), file, cx));
    cx.run_until_parked();
    assert_eq!(forward.get(), 2);
    assert_eq!(on_screen(cx, &one), (start.id.clone(), vec![None, KEEP]));
    assert_eq!(on_disk(&store, &start.id), [None, KEEP]);
    two.1.read_with(cx, |v, _| assert!(v.review.is_none()));

    // A closed tab is not one to go to.
    one.1.update(cx, |v, cx| v.close(cx));
    let id = start.id.clone();
    two.1.update(cx, |v, cx| v.open_saved(id, cx));
    cx.run_until_parked();
    assert_eq!(forward.get(), 2);
    assert_eq!(on_screen(cx, &two), (start.id, vec![None, KEEP]));
}

/// Tickets are given out for all reviews, so one of another copy can lie between two of this one.
#[test]
fn a_tab_never_takes_over_what_became_of_another_copy() {
    let start = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let (_dir, store) = library(&[&decided(&start, &[0], Decision::Keep)]);
    let mut other = start.clone();
    other.library_copy = Some(LibraryCopy::of_file("lee.json"));
    let queue = SaveQueue::default();
    let first = decided(&start, &[0], Decision::Revoke);
    queue.add(first.clone());
    let (_, between) = queue.add(other.clone());
    let (_, last) = queue.add(decided(&first, &[1], Decision::Revoke));
    queue.write_all(&store);
    assert!(
        queue
            .landed(&start.id, last)
            .is_some_and(|s| s.kept == Kept::Both)
    );
    assert!(queue.landed(other.library_id(), between).is_none());
}

/// A review file names the earlier review, not which saved copy of it.
#[test]
fn a_file_with_more_decisions_goes_to_its_own_copy_and_keeps_the_fuller_reference() {
    let earlier = |copy: Option<&str>| sqlly_services::access_review::BaselineRef {
        review_id: "q3".to_string(),
        library_copy_id: copy.map(str::to_string),
        name: "Q3".to_string(),
        finished_at_utc: "2026-09-24T10:00:00Z".to_string(),
        content_sha256: "abc".to_string(),
    };
    let start = review("Q4", &["ann", "bob"], "2026-12-24T10:00:00Z");
    let original = decided(&start, &[0], Decision::Keep);
    // The second copy has the same record, after another one.
    let mut copy = decided(
        &decided(&start, &[0], Decision::Revoke),
        &[0],
        Decision::Keep,
    );
    copy.library_copy = Some(LibraryCopy::of_file("lee.json"));
    copy.baseline = Some(earlier(Some("second copy")));
    let (_dir, store) = library(&[&original, &copy]);
    let queue = SaveQueue::default();
    let mut file = from_file(&decided(&copy, &[1], Decision::Keep));
    file.baseline = Some(earlier(None));
    let (taken, how) = queue.take_file(Some(&store), file.clone(), "again.json");
    assert_eq!(how, Taken::Updated);
    assert_eq!(taken.library_id(), copy.library_id());
    assert_eq!(taken.baseline, copy.baseline);

    // Compared with another review since: that is news.
    let queue = SaveQueue::default();
    file.baseline.as_mut().unwrap().review_id = "q2".to_string();
    let (taken, _) = queue.take_file(Some(&store), file.clone(), "again.json");
    assert_eq!(taken.baseline, file.baseline);
}
