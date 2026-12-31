//! SQL of the AI panel runs on the connection and database it was written for,
//! or nowhere.

use super::*;
use crate::ai_conversations::WrittenPlace;
use crate::ai_panel::AiPanelEvent;
use crate::app::execute::ExecuteOrigin;
use crate::app::own_connection::AskedFor;

/// Every one of them gets the plain Run button.
const SQL: [&str; 3] = [
    "SELECT id FROM t",
    "INSERT INTO t (id) VALUES (1)",
    "UPDATE t SET a = 1 WHERE id = 2",
];
const OWN: &str = "SELECT 'the text of the person'";
const NOWHERE: [Pin; 0] = [];

fn run(sql: &str) -> AiPanelEvent {
    AiPanelEvent::RunSql(sql.into())
}

/// The two that open a tab of their own.
fn in_a_new_tab(sql: &str) -> [AiPanelEvent; 2] {
    [
        AiPanelEvent::OpenInlineResultInTab { sql: sql.into() },
        AiPanelEvent::ProposeWrite { sql: sql.into() },
    ]
}

fn all(sql: &str) -> Vec<AiPanelEvent> {
    let mut events = vec![run(sql)];
    events.extend(in_a_new_tab(sql));
    events
}

impl Desk<'_> {
    fn panel_on(&mut self, profile: &ConnectionProfile) {
        let profile = profile.clone();
        self.tab.with(|app, cx| {
            app.ai_panel
                .update(cx, |panel, cx| panel.retarget_profile(profile, cx));
        });
    }

    fn panel_pin(&mut self) -> Pin {
        self.tab
            .with(|app, cx| app.ai_panel.read(cx).run_profile().and_then(pin))
    }

    fn click(&mut self, event: &AiPanelEvent) {
        self.tab.with(|app, cx| {
            let panel = app.ai_panel.clone();
            app.handle_ai_event(panel, event, cx);
        });
        settle(&mut self.tab);
    }

    fn text_in(&mut self, index: usize) -> String {
        self.tab
            .with(|app, cx| app.tabs[index].editor.read(cx).text().to_string())
    }

    /// Nothing is sent, opened or overwritten, and the person reads for which
    /// place the SQL was written and where it would have gone.
    #[track_caller]
    fn refuses(&mut self, event: &AiPanelEvent, sql: &str, written_for: &str, goes_to: &str) {
        let front = self.front();
        self.type_in(front, OWN);
        let tabs = self.tab.with(|app, _| {
            app.said_in_corner.clear();
            app.tabs.len()
        });
        self.click(event);
        assert_eq!(self.sent(sql), NOWHERE, "{sql}");
        assert_eq!(self.text_in(front), OWN, "{sql}");
        self.nothing_was_run();
        let status = self.tab.status();
        assert!(status.contains(written_for), "{status}");
        assert!(status.contains(goes_to), "{status}");
        self.tab.with(|app, _| {
            assert_eq!(app.said_in_corner, [status]);
            assert_eq!(app.tabs.len(), tabs, "{sql}");
            assert!(app.pending.mutation_review.is_none(), "{sql}");
            assert!(app.agent_write_grant.is_none(), "{sql}");
        });
    }

    #[track_caller]
    fn arrives(&mut self, event: &AiPanelEvent, sql: &str, place: &Pin) {
        self.click(event);
        let server = self.tab.server.clone();
        let arrived = |sent: &[(String, _, _)]| sent.iter().any(|(text, ..)| text == sql);
        self.tab.until(|_| arrived(&server.sent_to.lock().unwrap()));
        let status = self.tab.status();
        assert_eq!(
            self.sent(sql),
            std::slice::from_ref(place),
            "{sql}: {status}"
        );
        self.done();
        self.tab.server.sent_to.lock().unwrap().clear();
    }
}

#[gpui::test]
fn sql_for_the_windows_connection_still_runs(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.panel_on(&shop);
    for sql in SQL {
        for event in all(sql) {
            desk.arrives(&event, sql, &pin(&shop));
        }
    }
}

/// "Generate SQL" on an object of another server moves only the panel.
#[gpui::test]
fn sql_for_an_object_on_another_server_is_refused(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let other = desk.other.clone();
    desk.panel_on(&other);
    for sql in SQL {
        for event in all(sql) {
            desk.refuses(&event, sql, "Live / orders", "Shop / sales");
        }
    }
}

/// A chat about one database stays with it when the person picks another.
#[gpui::test]
fn sql_for_the_database_before_is_refused(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let hr = pin(&database("hr", &shop));
    desk.panel_on(&shop);
    let said = crate::ai_panel::tool_uses().remove(0).remove(0);
    desk.tab.with(|app, cx| {
        app.ai_panel.update(cx, |panel, cx| {
            panel.show_cli_event(said, 5, cx);
        });
        app.switch_database("hr".into(), cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.active(), hr);
    assert_eq!(desk.panel_pin(), pin(&shop));
    for sql in SQL {
        for event in all(sql) {
            desk.refuses(&event, sql, "Shop / sales", "Shop / hr");
        }
    }

    // As the message says, a new chat is about the window's database.
    desk.click(&AiPanelEvent::NewChat);
    assert_eq!(desk.panel_pin(), hr);
    for sql in SQL {
        for event in all(sql) {
            desk.arrives(&event, sql, &hr);
        }
    }
}

#[gpui::test]
fn an_empty_chat_follows_the_database(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let hr = pin(&database("hr", &shop));
    desk.panel_on(&shop);
    desk.tab
        .with(|app, cx| app.switch_database("hr".into(), cx));
    settle(&mut desk.tab);
    assert_eq!(desk.panel_pin(), hr);
    desk.arrives(&run(SQL[0]), SQL[0], &hr);

    // One about another server stays there.
    let other = desk.other.clone();
    desk.panel_on(&other);
    desk.tab
        .with(|app, cx| app.switch_database("sales".into(), cx));
    settle(&mut desk.tab);
    assert_eq!(desk.panel_pin(), pin(&other));
}

/// The tab in front belongs where the SQL was written for, but the window does
/// not: it is not taken there.
#[gpui::test]
fn a_tab_of_the_other_server_does_not_help(cx: &mut TestAppContext) {
    for signs_in in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let shop = desk.tab.profile.clone();
        let other = desk.other.clone();
        desk.panel_on(&other);
        if signs_in {
            desk.tab.with(|app, cx| {
                app.late_sign_ins = Some(Vec::new());
                app.connect_profile(other, cx);
            });
            assert_eq!(waiting(&mut desk.tab), 1);
        } else {
            let restored = desk.restored(&other);
            desk.select(restored);
        }
        assert_eq!(desk.active(), pin(&shop));
        for sql in SQL {
            for event in all(sql) {
                desk.refuses(&event, sql, "Live / orders", "Shop / sales");
            }
        }
        if signs_in {
            desk.signed_in(None);
        }
        for sql in SQL {
            assert_eq!(desk.sent(sql), NOWHERE, "{sql}");
        }
    }
}

/// Every way in which the window or the panel goes elsewhere while there is a
/// chat: the chat is gone, or the panel stays where it was written for. Only
/// a renamed database takes it along, being the same one.
#[gpui::test]
fn the_chat_never_moves_to_another_place(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let other = desk.other.clone();
    let hr = database("hr", &shop);
    let mut edited = shop.clone();
    edited.server = "moved.example".into();
    type Way<'a> = (&'a str, Box<dyn Fn(&mut Desk<'_>) + 'a>);
    let ways: Vec<Way<'_>> = vec![
        (
            "another database",
            Box::new(|desk| {
                desk.tab
                    .with(|app, cx| app.switch_database("hr".into(), cx));
            }),
        ),
        (
            "another connection",
            Box::new(|desk| {
                let other = other.clone();
                desk.tab.with(|app, cx| app.connect_profile(other, cx));
            }),
        ),
        (
            "disconnected",
            Box::new(|desk| {
                desk.tab
                    .with(|app, cx| app.disconnect_profile(shop.id.0, cx));
            }),
        ),
        (
            "explorer, another connection",
            Box::new(|desk| desk.panel_on(&other)),
        ),
        (
            "explorer, another database",
            Box::new(|desk| desk.panel_on(&hr)),
        ),
        (
            "explorer, edited connection",
            Box::new(|desk| desk.panel_on(&edited)),
        ),
    ];
    for (what, way) in ways {
        desk.tab
            .with(|app, cx| app.connect_profile(shop.clone(), cx));
        settle(&mut desk.tab);
        desk.panel_on(&shop);
        let said = crate::ai_panel::tool_uses().remove(0).remove(0);
        let has_chat = |desk: &mut Desk<'_>| {
            desk.tab
                .with(|app, cx| app.ai_panel.read(cx).has_messages())
        };
        desk.tab.with(|app, cx| {
            app.ai_panel.update(cx, |panel, cx| {
                panel.show_cli_event(said, 5, cx);
            });
        });
        assert!(has_chat(&mut desk), "{what}");
        way(&mut desk);
        settle(&mut desk.tab);
        let same = desk.tab.with(|app, cx| {
            let on = app.ai_panel.read(cx).run_profile();
            on.is_some_and(|on| AskedFor::of(on) == AskedFor::of(&shop))
        });
        assert!(same || !has_chat(&mut desk), "{what}");
    }
}

#[gpui::test]
fn a_renamed_database_keeps_its_chat(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.panel_on(&shop);
    let rename = crate::app::database_rename::PendingDatabaseRename {
        server_id: shop.id.0,
        old_name: "sales".into(),
        new_name: "sales_2027".into(),
        database_type: shop.database_type,
        disconnect_others: false,
    };
    desk.tab
        .with(|app, cx| app.apply_database_rename(&rename, cx));
    let renamed = pin(&database("sales_2027", &shop));
    assert_eq!(desk.panel_pin(), renamed);
    desk.arrives(&run(SQL[0]), SQL[0], &renamed);
}

/// The place is looked at again after everything that can come between the
/// click and the server.
#[gpui::test]
fn sql_is_checked_again_before_it_is_sent(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let other = desk.other.clone();
    desk.panel_on(&other);
    let sql = SQL[1];
    desk.type_in(0, sql);
    // As if the window had moved since the click.
    desk.tab.with(|app, cx| app.run_ai_sql(cx));
    settle(&mut desk.tab);
    assert_eq!(desk.sent(sql), NOWHERE);
    desk.nothing_was_run();
    let status = desk.tab.status();
    assert!(status.contains("Live / orders"), "{status}");
    assert!(status.contains("Shop / sales"), "{status}");

    // Nobody knows where this one was written for.
    desk.tab.with(|app, cx| {
        app.ai_sql_places.clear();
        app.execute_query_with_origin(0, ExecuteOrigin::AiRun, cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.sent(sql), NOWHERE);

    // Another database is picked while its own sign-in is still running.
    desk.panel_on(&shop);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.click(&run(sql));
    assert_eq!(waiting(&mut desk.tab), 1);
    desk.tab
        .with(|app, cx| app.switch_database("hr".into(), cx));
    while waiting(&mut desk.tab) > 0 {
        end_sign_in(&mut desk.tab, None);
    }
    let sent = desk.sent(sql);
    assert!(sent.iter().all(|place| *place == pin(&shop)), "{sent:?}");
}

/// The connection was edited, but the chat is from before.
#[gpui::test]
fn sql_for_the_server_before_an_edit_is_refused(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut before = desk.tab.profile.clone();
    before.server = "old.example".into();
    desk.panel_on(&before);
    for sql in SQL {
        for event in all(sql) {
            desk.refuses(&event, sql, "old.example", "db.example");
        }
    }
}

/// Two connections with the same name are told apart by their servers.
#[gpui::test]
fn the_message_tells_places_of_the_same_name_apart(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut twin = desk.other.clone();
    twin.name = desk.tab.profile.name.clone();
    twin.database = desk.tab.profile.database.clone();
    desk.panel_on(&twin);
    desk.refuses(&run(SQL[1]), SQL[1], "live.example", "db.example");
}

#[gpui::test]
fn without_a_connection_the_text_of_the_tab_stays(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let other = desk.other.clone();
    desk.panel_on(&other);
    desk.type_in(0, OWN);
    desk.tab.with(|app, _| app.active_profile = None);
    for event in all(SQL[1]) {
        desk.click(&event);
        assert_eq!(desk.sent(SQL[1]), NOWHERE);
        assert_eq!(desk.text_in(0), OWN);
        assert_eq!(desk.tab.with(|app, _| app.tabs.len()), 1);
        let why = crate::localization::text("shell.execute.no_active_connection");
        assert_eq!(desk.tab.status(), why);
    }
}

/// SQL of a reopened chat that was saved elsewhere, in both ways that open a
/// tab. The panel and the window are on another connection.
fn opened_from(place: &WrittenPlace, sql: &str) -> [AiPanelEvent; 2] {
    [
        AiPanelEvent::OpenSqlInNewQuery(sql.into(), Some(place.clone())),
        AiPanelEvent::OpenSqlAtOffset {
            sql: sql.into(),
            offset: 0,
            written_on: Some(place.clone()),
        },
    ]
}

#[gpui::test]
fn sql_of_a_reopened_chat_opens_where_it_was_saved(cx: &mut TestAppContext) {
    for way in 0..2 {
        let mut desk = Desk::open(&mut *cx);
        let shop = desk.tab.profile.clone();
        let other = desk.other.clone();
        desk.panel_on(&shop);
        assert_eq!(desk.active(), pin(&shop));
        let event = &opened_from(&WrittenPlace::of(&other), SQL[2])[way];
        desk.click(event);
        assert_eq!(desk.sent(SQL[2]), NOWHERE, "it is only opened");
        let front = desk.front();
        assert_eq!(desk.text_in(front), SQL[2]);
        assert_eq!(desk.active(), pin(&other));
        assert_eq!(desk.pin(front), pin(&other));
    }
}

#[gpui::test]
fn sql_of_a_chat_whose_connection_was_deleted_opens_nowhere(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.panel_on(&shop);
    let mut events = Vec::new();
    // Deleted, or a file that doesn't say which connection it was.
    for server_id in [uuid::Uuid::new_v4().to_string(), String::new()] {
        let place = WrittenPlace {
            server_id,
            database: Some("orders".into()),
        };
        events.extend(opened_from(&place, SQL[2]));
        events.push(AiPanelEvent::InsertSql(SQL[2].into(), Some(place)));
    }
    let front = desk.front();
    desk.type_in(front, OWN);
    for event in events {
        desk.tab.with(|app, _| app.said_in_corner.clear());
        desk.click(&event);
        let status = desk.tab.status();
        assert!(status.contains("orders"), "{status}");
        assert_eq!(desk.text_in(front), OWN);
        assert_eq!(desk.active(), pin(&shop));
        desk.tab.with(|app, _| {
            assert_eq!(app.tabs.len(), 1);
            assert_eq!(app.said_in_corner, [status]);
        });
    }
}

#[gpui::test]
fn insert_puts_sql_only_into_a_tab_of_its_own_place(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let other = desk.other.clone();
    let insert = |on: Option<&ConnectionProfile>| {
        AiPanelEvent::InsertSql(SQL[2].into(), on.map(WrittenPlace::of))
    };
    // From a chat saved elsewhere, and from a panel that is elsewhere.
    desk.panel_on(&shop);
    desk.refuses(
        &insert(Some(&other)),
        SQL[2],
        "Live / orders",
        "Shop / sales",
    );
    desk.panel_on(&other);
    desk.refuses(&insert(None), SQL[2], "Live / orders", "Shop / sales");
    // A name is no statement and fits anywhere.
    let front = desk.front();
    desk.click(&AiPanelEvent::InsertName("dbo.t".into()));
    assert!(desk.text_in(front).contains("dbo.t"));

    desk.panel_on(&shop);
    desk.click(&insert(None));
    assert!(desk.text_in(front).contains(SQL[2]));
}

/// The fix for a failed statement stays out of its tab once that belongs to
/// another connection.
#[gpui::test]
fn a_fix_is_not_put_into_a_tab_of_another_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let other = desk.other.clone();
    let front = desk.front();
    let context = desk.tab.with(|app, cx| {
        let tab = &app.tabs[front];
        crate::ai_panel::ErrorFixContext {
            tab_id: tab.id.clone(),
            error: "Invalid column name 'x'.".into(),
            run_sql: OWN.into(),
            last_executed_span: Some((0, OWN.len())),
            run_generation: tab.results.read(cx).run_generation(),
            statement_span: Some((0, OWN.len())),
        }
    });
    let event = AiPanelEvent::ReplaceFailingStatement {
        sql: SQL[2].into(),
        context,
    };
    desk.panel_on(&other);
    desk.refuses(&event, SQL[2], "Live / orders", "Shop / sales");
    desk.panel_on(&shop);
    desk.click(&event);
    assert_eq!(desk.text_in(front), SQL[2]);
}
