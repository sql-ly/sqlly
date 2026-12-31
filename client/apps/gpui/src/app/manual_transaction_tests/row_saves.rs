//! Changed rows of the grid are saved by the same rules as a statement that is
//! run, whether the connection has them itself or takes them from its client.

use std::sync::{Arc, Mutex};

use sqlly_core::{CellValue, StudioError, StudioResult};
use sqlly_services::row_editing::*;

use super::agent_tabs::{Desk, pin};
use super::notebook::settle;
use super::*;
use crate::connection::{ClientEntity, ConnectionStore, SafetyFeatures};
use crate::pending_changes::SaveEnd;

/// Takes every batch, whatever the rules are, and notes where it was sent.
#[derive(Default)]
pub(super) struct Rows(
    pub(super) Mutex<Vec<StagedBatch>>,
    pub(super) Mutex<Vec<super::agent_tabs::Pin>>,
    /// Holds the next answer back until it is known how the save ended.
    pub(super) Mutex<Option<tokio::sync::oneshot::Receiver<SaveEnd>>>,
);

/// `dbo.<table>` with the key `id` and the text `a`, in this order. They were
/// selected in the order of `selected`.
pub(super) fn session_of(
    table: &str,
    selected: [&str; 2],
    mut row: Vec<CellValue>,
) -> RowEditSession {
    if selected[0] == "a" {
        row.reverse();
    }
    let column = |(ordinal, name): (usize, &str)| RowEditColumn {
        name: name.into(),
        data_type: if ordinal == 0 { "int" } else { "nvarchar" }.into(),
        char_max_length: None,
        precision: None,
        scale: None,
        nullable: ordinal > 0,
        is_primary_key: ordinal == 0,
        is_identity: false,
        is_computed: false,
        is_rowversion: false,
        default_definition: None,
        result_ordinal: selected.iter().position(|column| *column == name),
        enum_values: Vec::new(),
    };
    RowEditSession {
        target: TableTarget {
            schema: "dbo".into(),
            table: table.into(),
        },
        key_columns: vec!["id".into()],
        rowversion_column: None,
        columns: ["id", "a"].into_iter().enumerate().map(column).collect(),
        original_row: row,
        foreign_keys: Vec::new(),
        fk_display: vec![],
        check_constraints: Vec::new(),
        incoming_foreign_keys: Vec::new(),
    }
}

/// What the service answers for rows of another database.
pub(super) const FROM_ELSEWHERE: &str = "this result reads from another database, sales";

/// The table is the last word of the statement.
fn opened(request: RowEditOpenRequest) -> StudioResult<RowEditOpenOutcome> {
    let table = request.sql.rsplit(' ').next().expect("a table");
    if table.starts_with("sales.") {
        return Ok(RowEditOpenOutcome::NotEditable {
            reason: FROM_ELSEWHERE.into(),
            message: None,
            key_choice: None,
        });
    }
    let swapped = request.sql.contains("a, id");
    let selected = if swapped { ["a", "id"] } else { ["id", "a"] };
    if table.starts_with("heap") && request.chosen_keys.is_empty() {
        return Ok(RowEditOpenOutcome::NotEditable {
            reason: "no key".into(),
            message: None,
            key_choice: Some(Box::new(RowKeyChoice {
                target: session_of(table, selected, Vec::new()).target,
                columns: Vec::new(),
                suggested: Vec::new(),
                previous: Vec::new(),
            })),
        });
    }
    let session = session_of(table, selected, request.row);
    Ok(RowEditOpenOutcome::Editable(Box::new(session)))
}

fn unused<T>() -> StudioResult<T> {
    Err(StudioError::Other("unused".into()))
}

#[async_trait::async_trait]
impl RowEditingService for Rows {
    async fn open_session(
        &self,
        _: &ConnectionProfile,
        request: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        opened(request)
    }
    async fn open_insert_session(
        &self,
        _: &ConnectionProfile,
        request: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        opened(request)
    }
    async fn fetch_row(
        &self,
        _: &ConnectionProfile,
        _: &TableTarget,
        _: &[(String, CellValue)],
    ) -> StudioResult<Option<(Vec<String>, Vec<CellValue>)>> {
        unused()
    }
    async fn update_row(
        &self,
        profile: &ConnectionProfile,
        _: UpdateRowRequest,
    ) -> StudioResult<UpdateRowOutcome> {
        self.1.lock().unwrap().push(pin(profile));
        Ok(UpdateRowOutcome::NoChanges)
    }
    async fn fk_search(
        &self,
        _: &ConnectionProfile,
        _: FkSearchRequest,
    ) -> StudioResult<FkSearchResult> {
        unused()
    }
    async fn fk_labels(
        &self,
        _: &ConnectionProfile,
        _: FkLabelRequest,
    ) -> StudioResult<FkLabelResult> {
        unused()
    }
    async fn related_rows(
        &self,
        _: &ConnectionProfile,
        _: RelatedRowsRequest,
    ) -> StudioResult<RelatedRowsResult> {
        unused()
    }
    async fn insert_row(
        &self,
        _: &ConnectionProfile,
        _: InsertRowRequest,
    ) -> StudioResult<InsertRowOutcome> {
        unused()
    }
    async fn delete_row(
        &self,
        _: &ConnectionProfile,
        _: DeleteRowRequest,
    ) -> StudioResult<DeleteRowOutcome> {
        unused()
    }
    async fn apply_batch(
        &self,
        profile: &ConnectionProfile,
        request: BatchRequest,
    ) -> StudioResult<BatchOutcome> {
        self.1.lock().unwrap().push(pin(profile));
        self.0.lock().unwrap().push(request.batch);
        let held = self.2.lock().unwrap().take();
        let end = match held {
            Some(held) => held.await.expect("an answer"),
            None => SaveEnd::Saved,
        };
        match end {
            SaveEnd::Saved => Ok(BatchOutcome::Committed { statements: 1 }),
            SaveEnd::NotSaved => Err(StudioError::Other("no room left".into())),
            SaveEnd::Unknown => Err(save_unsure(&StudioError::Connection("closed".into()))),
        }
    }
}

/// `server` for statements, `editing` for rows.
pub(super) fn services_of(
    server: Arc<dyn QueryExecutor>,
    editing: Arc<Rows>,
) -> crate::service_router::ServiceRouter {
    let none = sqlly_services::remote::unavailable_services("test");
    crate::service_router::ServiceRouter::new(sqlly_services::Services::from_parts(
        none.connections.clone(),
        none.intellisense.clone(),
        server,
        none.catalog.clone(),
        none.metadata.clone(),
        none.admin_tools.clone(),
        editing,
    ))
}

/// Stages `what` for a row of `dbo.t`, and gives what is then to be saved.
fn staged(what: &str, pending: &mut crate::pending_changes::PendingHistory) -> StagedBatch {
    let row = vec![CellValue::I64(1), CellValue::String("five".into())];
    let session = session_of("t", ["id", "a"], row.clone());
    let key = crate::pending_changes::RowKey::new(vec![CellValue::I64(1)]);
    let six = || crate::pending_changes::CellEdit::Value(CellValue::String("six".into()));
    match what {
        "paste" => pending.stage_insert(session, vec![("a".to_string(), six())]),
        "delete" => pending.stage_delete(session, key, row),
        _ => pending.stage_update(session, key, row, [("a".to_string(), six())].into()),
    }
    let batch = pending.to_batch(sqlly_core::DatabaseType::SqlServer);
    assert_eq!(batch.ops.len(), 1, "{what}");
    batch
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum When {
    BeforeStaging,
    /// In another window.
    AfterStaging,
    /// Too, while the question of "ask first" is open.
    WhileAsked,
}

/// Saves `what` and confirms it if asked: whether it was sent, and asked.
fn saves(
    desk: &mut Desk,
    rule: &str,
    inherited: bool,
    unlocked: bool,
    what: &str,
    when: When,
) -> (bool, bool) {
    let mut shop = desk.tab.profile.clone();
    shop.client = Some("Acme".into());
    shop.confirm_data_changes = when == When::WhileAsked;
    let before = shop.clone();
    let mut safety = SafetyFeatures::default();
    if inherited {
        safety.only_allow_select = rule == "select only";
        safety.require_approved_changes = rule == "approved only";
        safety.use_outer_transaction_rollback_scope = rule == "roll back";
        safety.use_confirmation_dialog = rule == "ask first";
        safety.is_production = rule == "production";
    } else {
        shop.block_all_but_select = rule == "select only";
        shop.require_approved_changes = rule == "approved only";
        shop.auto_wrap_rollback = rule == "roll back";
        shop.confirm_data_changes |= rule == "ask first";
        shop.production_override = (rule == "production").then_some(true);
    }
    if rule == "moved" {
        shop.server = "moved.example".into();
    }
    let store = ConnectionStore::global();
    let is_set = |safety: SafetyFeatures, shop: ConnectionProfile| {
        store.upsert_client(ClientEntity {
            id: uuid::Uuid::nil(),
            name: "Acme".into(),
            color_hex: None,
            image_path: None,
            safety,
        });
        store.change_in_memory(shop.id.0, Some(shop));
    };
    let opened = if when == When::BeforeStaging {
        is_set(safety.clone(), shop.clone());
        shop.clone()
    } else {
        is_set(SafetyFeatures::default(), before.clone());
        before
    };
    let rows = Arc::new(Rows::default());
    let own = pin(&shop);
    let server = desk.tab.server.clone();
    let editing = rows.clone();
    let other = desk.other.clone();
    desk.tab.with(|app, _| {
        use sqlly_intel::query::safety::{Instant, UnlockWindow, WriteUnlock};
        app.service_router = services_of(server, editing);
        app.active_profile = Some(opened);
        app.read_only_unlocks.clear();
        // Another connection's says nothing about this one.
        let unlock = WriteUnlock::start(UnlockWindow::OneMinute, Instant::now());
        app.production_unlocks.give(&other, unlock);
        if unlocked {
            let unlock = WriteUnlock::start(UnlockWindow::OneMinute, Instant::now());
            app.read_only_unlocks.insert(shop.id.0.to_string(), unlock);
        }
    });
    // Each round reads with a statement of its own, so none is mistaken for another's.
    let round = desk.tab.server.log().len();
    let sql = format!("SELECT {round} FROM t");
    desk.goes(0, &sql, &own);
    let results = desk.tab.with(|app, _| app.tabs[0].results.clone());
    let (asked, refused) = desk.tab.with(|app, cx| {
        let batch = results.update(cx, |results, _| staged(what, results.pending_for_test()));
        if rule == "deleted" {
            store.remove(shop.id.0);
        } else if when == When::AfterStaging {
            is_set(safety.clone(), shop.clone());
        }
        app.status_message.clear();
        app.status_level = StatusLevel::Info;
        let (undo, preview) = (String::new(), "a preview".to_string());
        app.handle_save_staged_requested(results.clone(), batch, undo, preview, cx);
        let asked = app.pending.staged_save.is_some();
        if when == When::WhileAsked {
            is_set(safety, shop.clone());
        }
        if asked {
            app.confirm_staged_save(cx);
        }
        // A refusal is said at once; later the round's own run writes there too.
        (asked, app.status_level == StatusLevel::Error)
    });
    // After a save the grid reads its rows again, once, where they came from.
    let server = desk.tab.server.clone();
    let entry = format!("execute {sql}");
    let reads = || server.log().iter().filter(|sent| **sent == entry).count();
    let round = format!("{rule}, inherited {inherited}, {when:?}, {what}");
    if !refused {
        let told = desk.tab.until(|_| reads() == 2);
        assert!(told, "{round}: {}, {:?}", desk.tab.status(), server.log());
        server.finish();
    }
    settle(&mut desk.tab);
    let sent = usize::from(!refused);
    assert_eq!(rows.0.lock().unwrap().len(), sent, "{round}");
    assert_eq!(reads(), 1 + sent, "{round}");
    let kept = desk.tab.with(|_, cx| results.read(cx).has_staged_changes());
    assert_eq!(kept, refused, "{round}");
    desk.tab
        .with(|_, cx| results.update(cx, |results, cx| results.discard_staged(cx)));
    settle(&mut desk.tab);
    let sent_to = server.sent_to.lock().unwrap();
    let mut places = sent_to.iter().filter(|(text, ..)| *text == sql);
    assert!(places.all(|(_, id, database)| Some((*id, database.clone())) == own));
    drop(sent_to);
    (!refused, asked)
}

#[gpui::test]
fn changed_rows_are_saved_by_the_rules_of_a_run(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut wrong = Vec::new();
    for rule in [
        "none",
        "select only",
        "approved only",
        "roll back",
        "ask first",
        "production",
    ] {
        for (inherited, when) in [
            (false, When::BeforeStaging),
            (true, When::BeforeStaging),
            (false, When::AfterStaging),
            (true, When::AfterStaging),
            (false, When::WhileAsked),
            (true, When::WhileAsked),
        ] {
            for what in ["paste", "delete", "cell"] {
                let (sent, asked) = saves(&mut desk, rule, inherited, false, what, when);
                let may = matches!(rule, "none" | "ask first");
                // Nobody confirms what is refused, unless the rule came later.
                let asks = when == When::WhileAsked || rule == "ask first";
                if sent != may || asked != asks {
                    wrong.push(format!(
                        "{rule}, inherited {inherited}, {when:?}, {what}: sent {sent}, asked {asked}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[gpui::test]
fn changed_rows_stay_when_their_connection_is_gone_or_moved(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    for rule in ["moved", "deleted"] {
        let (sent, _) = saves(&mut desk, rule, false, false, "cell", When::AfterStaging);
        assert!(!sent, "{rule}");
    }
}

/// The timed unlock is for the connection's own rule, as with Run.
#[gpui::test]
fn a_timed_unlock_lets_changed_rows_through(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    for inherited in [false, true] {
        let when = When::BeforeStaging;
        let (sent, _) = saves(&mut desk, "select only", inherited, true, "cell", when);
        assert_eq!(sent, !inherited);
    }
}
