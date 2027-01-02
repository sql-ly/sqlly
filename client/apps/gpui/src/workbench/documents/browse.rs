//! Reading documents, and changing one.

use gpui_component::WindowExt as _;
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use serde_json::Value;
use sqlly_docstore::Page;
use sqlly_lang::docstore::browse_statement;
use sqlly_lang::docstore::mongo::{build, parse_value, to_shell};
use sqlly_services::tool_read::ReadError;

use super::model::{Locked, locked, reached, tool_table};
use super::*;
use crate::structured_data_viewer::StructuredDataViewer;
use crate::tool_dialog::selected_source_row;

/// Documents per page.
const PAGE: usize = 50;
/// Documents kept on the page while paging on.
const KEPT: usize = 1_000;

pub(super) struct Browse {
    filter: Entity<InputState>,
    sort: Entity<InputState>,
    /// For stores with a query language of their own.
    pub(super) request: Entity<TextareaState>,
    pub(super) search: search::Search,
    load: Load<()>,
    job: Option<CancelOnDrop>,
    /// As read, unmasked. Never shown or copied from here.
    documents: Vec<Value>,
    next: Option<String>,
    cost: Option<(f64, String)>,
    /// What the documents on the page were read with.
    statement: String,
    left_out: usize,
    grid: Grid,
    grid_watch: Option<Subscription>,
    selected: Option<usize>,
    viewer: Option<Entity<StructuredDataViewer>>,
    /// The selected document has hidden fields.
    masked: bool,
    edit: Option<Edit>,
    saving: Option<CancelOnDrop>,
    pub(super) notice: Option<(bool, String)>,
}

struct Edit {
    /// `None` for a new document.
    original: Option<Value>,
    text: Entity<TextareaState>,
}

/// One change to one document, after the user agreed to it.
#[derive(Clone, Copy, PartialEq)]
enum Change {
    Replace,
    Delete,
    Insert,
}

/// What the user was asked about, and the place the question named.
#[derive(Clone)]
pub(super) struct Asked {
    store: Store,
    pub(super) request: Request,
}

impl Asked {
    fn is_same_place(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.store, &other.store)
            && self.request.profile.id == other.request.profile.id
            && self.request.database == other.request.database
    }
}

impl Browse {
    pub(super) fn new(window: &mut Window, cx: &mut Context<DocumentsView>) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.filter_placeholder",
            ))
        });
        let sort = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.sort_placeholder",
            ))
        });
        let request = cx.new(|cx| {
            TextareaState::new(window, cx).soft_wrap(true).placeholder(
                localization::input_placeholder(
                    window,
                    cx,
                    "workbench.documents.request_placeholder",
                ),
            )
        });
        Self {
            filter,
            sort,
            request,
            search: search::Search::new(window, cx),
            load: Load::Idle,
            job: None,
            documents: Vec::new(),
            next: None,
            cost: None,
            statement: String::new(),
            left_out: 0,
            grid: None,
            grid_watch: None,
            selected: None,
            viewer: None,
            masked: false,
            edit: None,
            saving: None,
            notice: None,
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        matches!(self.load, Load::Idle)
    }

    /// A change is on its way. Dropping its job would hide how it ended.
    pub(super) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(super) fn clear(&mut self) {
        self.load = Load::Idle;
        self.job = None;
        self.documents.clear();
        self.next = None;
        self.cost = None;
        self.statement.clear();
        self.left_out = 0;
        self.grid = None;
        self.grid_watch = None;
        self.edit = None;
        self.saving = None;
        self.notice = None;
        self.deselect();
    }

    fn deselect(&mut self) {
        self.selected = None;
        self.viewer = None;
        self.masked = false;
    }

    /// Empty fields for a collection just opened.
    pub(super) fn start(
        &mut self,
        engine: Option<DatabaseType>,
        container: &Container,
        window: &mut Window,
        cx: &mut Context<DocumentsView>,
    ) {
        for input in [&self.filter, &self.sort] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.search.clear(window, cx);
        let request = engine
            .filter(|db| *db != DatabaseType::MongoDb)
            .and_then(|db| {
                browse_statement(db, container.parent.as_deref(), &container.name, false)
            })
            .unwrap_or_default();
        self.request
            .update(cx, |input, cx| input.set_value(request, window, cx));
    }
}

impl DocumentsView {
    /// The statement the fields describe, reading at most `cap` documents
    /// where the language can say so. `None` when there is nothing to send.
    pub(super) fn statement(&self, cap: usize, cx: &App) -> Result<Option<String>, String> {
        let Some(collection) = &self.collection else {
            return Ok(None);
        };
        if self.is_mongo() {
            let filter = self.browse.filter.read(cx).value();
            let sort = self.browse.sort.read(cx).value();
            return build::find(&collection.name, &filter, &sort, cap).map(Some);
        }
        let request = self.browse.request.read(cx).value().trim().to_string();
        if let (Some(db), Some(mask)) = (self.engine(), &self.mask)
            && mask.may_rename(db, &request, Some(&collection.name))
        {
            return Err(localization::text("workbench.documents.preview_hidden"));
        }
        Ok((!request.is_empty()).then_some(request))
    }

    pub(super) fn read_documents(&mut self, cx: &mut Context<Self>) {
        if self.browse.is_saving() {
            return;
        }
        // One more page than is kept, so that "more" is known at the end.
        let statement = match self.statement(self.within_limit(KEPT) + PAGE, cx) {
            Ok(Some(statement)) => statement,
            Ok(None) => return,
            Err(message) => {
                self.browse.clear();
                self.browse.load = Load::Error(ReadError::Failed(message));
                cx.notify();
                return;
            }
        };
        self.browse.clear();
        self.browse.statement = statement;
        self.read_page(None, cx);
    }

    fn read_page(&mut self, next: Option<String>, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let Some(request) = self.request(&self.browse.statement, false) else {
            return;
        };
        let limit = self
            .within_limit(KEPT)
            .saturating_sub(self.browse.documents.len())
            .clamp(1, PAGE);
        self.browse.load = Load::Loading;
        self.browse.job = Some(self.on_store(
            cx,
            move |cancel| {
                let (database, statement) = (request.database.clone(), request.statement.clone());
                let first = next.is_none();
                let read = backend::page(store, database, statement, next, limit, cancel);
                async move {
                    if first {
                        backend::recorded(request, backend::on_page, read).await
                    } else {
                        read.await.map_err(Failure::from)
                    }
                }
            },
            |this: &mut Self, result, cx| this.show_page(result, cx),
        ));
        cx.notify();
    }

    fn show_page(&mut self, result: Result<Page, ReadError>, cx: &mut Context<Self>) {
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                let error = self.showable(&self.browse.statement, error);
                self.browse.load = Load::Error(error);
                return;
            }
        };
        self.browse.load = Load::Ready(());
        self.browse.next = page.next;
        if let Some((cost, unit)) = page.cost {
            let before = self.browse.cost.take().map_or(0.0, |(cost, _)| cost);
            self.browse.cost = Some((before + cost, unit));
        }
        self.browse.documents.extend(page.documents);
        self.browse.edit = None;
        self.browse.deselect();
        self.build_grid(cx);
    }

    fn build_grid(&mut self, cx: &mut Context<Self>) {
        let name = self.collection.as_ref().map(|c| c.name.as_str());
        // Without rules nothing is known to be safe to show.
        let Some(mask) = &self.mask else {
            return;
        };
        let table = mask.rows(&self.browse.documents, name);
        self.browse.left_out = table.left_out;
        let grid = grid_of(&tool_table(table, self.browse.next.is_some()), cx);
        self.browse.grid_watch = grid.as_ref().map(|grid| {
            let state = grid.read(cx).state.clone();
            let grid = grid.downgrade();
            cx.observe(&state, move |this, _, cx| {
                let Some(grid) = grid.upgrade() else {
                    return;
                };
                let row = selected_source_row(&grid, cx);
                if row != this.browse.selected {
                    this.browse.deselect();
                    this.browse.edit = None;
                    this.browse.selected = row;
                    cx.notify();
                }
            })
        });
        self.browse.grid = grid;
    }

    /// Why the selected document cannot be changed here, in words.
    fn lock_reason(&self) -> Option<String> {
        let collection = self.collection.as_ref()?;
        let lock = locked(
            self.is_mongo(),
            self.can_write(),
            collection,
            self.browse.masked,
        )?;
        Some(match lock {
            Locked::Engine => localization::text("workbench.documents.locked_engine"),
            Locked::ReadOnly => localization::text("workbench.documents.locked_read_only"),
            Locked::Kind => localization::text("workbench.documents.locked_kind"),
            Locked::Masked => localization::text("workbench.documents.locked_masked"),
        })
    }

    fn start_edit(&mut self, new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let original = match (new, self.browse.selected) {
            (true, _) => None,
            (false, Some(at)) => match self.browse.documents.get(at) {
                Some(document) => Some(document.clone()),
                None => return,
            },
            (false, None) => return,
        };
        let text = original.as_ref().map_or_else(
            || "{\n  \n}".to_string(),
            |document| to_shell(document, true),
        );
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx);
            state.set_value(text, window, cx);
            state
        });
        self.browse.notice = None;
        self.browse.edit = Some(Edit {
            original,
            text: input,
        });
        cx.notify();
    }

    /// Build the change, then ask. What is asked about is exactly what runs.
    fn ask(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(collection), Some(profile)) = (&self.collection, &self.profile) else {
            return;
        };
        let selected = self
            .browse
            .selected
            .and_then(|at| self.browse.documents.get(at));
        let edited = || match &self.browse.edit {
            Some(edit) => parse_value(&edit.text.read(cx).value()).map_err(|e| e.message),
            None => Err(String::new()),
        };
        let original = self.browse.edit.as_ref().and_then(|e| e.original.as_ref());
        let built = match change {
            Change::Replace => edited().and_then(|edited| match original {
                Some(original) => build::replace(&collection.name, original, &edited),
                None => Err(String::new()),
            }),
            Change::Insert => edited().and_then(|edited| build::insert(&collection.name, &edited)),
            Change::Delete => match selected {
                Some(document) => build::delete(&collection.name, document),
                None => return,
            },
        };
        let statement = match built {
            Ok(statement) => statement,
            Err(message) => {
                self.browse.notice = Some((false, message));
                cx.notify();
                return;
            }
        };
        let id = original
            .or(selected)
            .and_then(|document| document.get("_id"))
            .map(|id| to_shell(id, false))
            .unwrap_or_default();
        let collection = self.target();
        let connection = profile.name.clone();
        let (title, question, button) = match change {
            Change::Replace => (
                localization::text("workbench.documents.confirm_replace_title"),
                localization::format(
                    "workbench.documents.confirm_replace_question",
                    &[
                        ("id", id.as_str()),
                        ("collection", collection.as_str()),
                        ("connection", connection.as_str()),
                    ],
                ),
                localization::text("workbench.documents.confirm_replace_button"),
            ),
            Change::Delete => (
                localization::text("workbench.documents.confirm_delete_title"),
                localization::format(
                    "workbench.documents.confirm_delete_question",
                    &[
                        ("id", id.as_str()),
                        ("collection", collection.as_str()),
                        ("connection", connection.as_str()),
                    ],
                ),
                localization::text("workbench.documents.confirm_delete_button"),
            ),
            Change::Insert => (
                localization::text("workbench.documents.confirm_insert_title"),
                localization::format(
                    "workbench.documents.confirm_insert_question",
                    &[
                        ("collection", collection.as_str()),
                        ("connection", connection.as_str()),
                    ],
                ),
                localization::text("workbench.documents.confirm_insert_button"),
            ),
        };
        let Some(asked) = self.asked(&statement) else {
            return;
        };
        let words = [title, question, button];
        Self::confirm(words, asked, window, cx, move |this, asked, cx| {
            this.write(change, asked, cx);
        });
    }

    /// `then` runs once the user agreed. The page may show another place by
    /// then: see [`Self::moved_on`].
    pub(super) fn confirm(
        [title, question, button]: [String; 3],
        asked: Asked,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, Asked, &mut Context<Self>) + Clone + 'static,
    ) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _window, _cx| {
            let (view, asked, then) = (view.clone(), asked.clone(), then.clone());
            dialog
                .title(title.clone())
                .description(question.clone())
                .ok_text(button.clone())
                .cancel_text(localization::text("workbench.documents.cancel_button"))
                .confirm()
                .on_ok(move |_, _window, app| {
                    let _ = view.update(app, |this, cx| then(this, asked.clone(), cx));
                    true
                })
        });
    }

    /// A change with the place it is for, as the question names it.
    fn asked(&self, statement: &str) -> Option<Asked> {
        self.asked_for(self.request(statement, true)?)
    }

    pub(super) fn asked_for(&self, request: Request) -> Option<Asked> {
        Some(Asked {
            store: self.store.clone()?,
            request,
        })
    }

    /// Why what was asked is not to be sent: the page is at another place now.
    pub(super) fn moved_on(&self, asked: &Asked) -> Option<String> {
        let now = self.asked(&asked.request.statement);
        (!now.is_some_and(|now| now.is_same_place(asked)))
            .then(|| localization::text("workbench.documents.connection_changed"))
    }

    fn write(&mut self, change: Change, asked: Asked, cx: &mut Context<Self>) {
        // One at a time: a second click must not send it twice.
        if self.browse.saving.is_some() {
            return;
        }
        if let Some(why) = self.moved_on(&asked) {
            self.browse.notice = Some((false, why));
            cx.notify();
            return;
        }
        let Asked { store, request } = asked;
        // The rules can have changed since the button was painted.
        if !self.can_write() {
            self.browse.notice = Some((
                false,
                localization::text("workbench.documents.locked_read_only"),
            ));
            cx.notify();
            return;
        }
        self.browse.notice = None;
        let running = crate::quit_question::begin_job("workbench.documents.tab_title", cx);
        self.browse.saving = Some(self.on_store(
            cx,
            move |cancel| {
                // Again: the sign-in may have taken a while.
                let refused = (!may_write(&request.profile))
                    .then(|| localization::text("workbench.documents.locked_read_only"));
                async move {
                    let _running = running;
                    match refused {
                        Some(refused) => Err(ReadError::Failed(refused).into()),
                        None => backend::change(store, request, cancel).await,
                    }
                }
            },
            move |this: &mut Self, result, cx| {
                this.browse.saving = None;
                this.wrote(change, result, cx);
            },
        ));
        cx.notify();
    }

    fn wrote(
        &mut self,
        change: Change,
        result: Result<backend::Changed, ReadError>,
        cx: &mut Context<Self>,
    ) {
        let (reply, lost, unrecorded) = match result {
            Ok(changed) => (changed.reply, changed.lost, changed.unrecorded),
            Err(error) => (Err(error), false, None),
        };
        let mut notice = match reply.map(|reply| reached(&reply)) {
            Ok(Some(n)) if n > 0 => {
                let done = match change {
                    Change::Replace => localization::text("workbench.documents.saved"),
                    Change::Delete => localization::text("workbench.documents.deleted"),
                    Change::Insert => localization::text("workbench.documents.inserted"),
                };
                // The page shows what the server has now, not what was typed.
                self.read_documents(cx);
                (true, done)
            }
            Ok(Some(_)) => (
                false,
                localization::text("workbench.documents.changed_since_read"),
            ),
            Ok(None) => (false, localization::text("workbench.documents.no_answer")),
            Err(error) => (
                false,
                localization::format(
                    "workbench.documents.change_failed",
                    &[("error", error.to_string())],
                ),
            ),
        };
        if lost {
            let unsure = localization::text("workbench.documents.no_answer");
            notice.1 = format!("{} {unsure}", notice.1);
        }
        if let Some(error) = unrecorded {
            let missing =
                localization::format("workbench.audit_trail.not_recorded", &[("error", error)]);
            notice = (false, format!("{} {missing}", notice.1));
        }
        self.browse.notice = Some(notice);
        cx.notify();
    }

    pub(super) fn render_browse(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_viewer(window, cx);
        let s = Theme::scaled;
        let browse = &self.browse;
        let fields = if self.is_mongo() {
            controls()
                .items_end()
                .child(field(
                    localization::text("workbench.documents.filter_label"),
                    Input::new(&browse.filter),
                ))
                .child(field(
                    localization::text("workbench.documents.sort_label"),
                    Input::new(&browse.sort),
                ))
        } else {
            controls().child(field(
                localization::text("workbench.documents.request_label"),
                code(90.0, Textarea::new(&browse.request).h_full()),
            ))
        };
        let loading = browse.load.is_loading();
        let actions = controls()
            .child(
                Button::new("documents-find")
                    .label(localization::text("workbench.documents.find_button"))
                    .primary()
                    .small()
                    .loading(loading)
                    .on_click(cx.listener(|this, _, _, cx| this.read_documents(cx))),
            )
            .child(
                Button::new("documents-to-tab")
                    .label(localization::text("workbench.documents.to_tab_button"))
                    .small()
                    .on_click(
                        cx.listener(|this, _, _, cx| match this.statement(PAGE, cx) {
                            Ok(Some(statement)) => this.to_query_tab(&statement, cx),
                            Ok(None) => {}
                            Err(message) => {
                                this.browse.notice = Some((false, message));
                                cx.notify();
                            }
                        }),
                    ),
            )
            .when(self.is_mongo(), |row| {
                let writable = self.can_write()
                    && self
                        .collection
                        .as_ref()
                        .is_some_and(|c| c.kind == "collection");
                row.child(
                    Button::new("documents-new")
                        .label(localization::text("workbench.documents.new_button"))
                        .small()
                        .disabled(!writable)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_edit(true, window, cx);
                        })),
                )
            });
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .children(self.render_search(cx))
            .child(fields)
            .child(actions)
            .children(browse.notice.as_ref().map(|(good, text)| {
                div()
                    .text_color(if *good { Theme::text() } else { Theme::error() })
                    .child(text.clone())
            }));
        if let Load::Error(error) = &browse.load {
            body = body.child(kit::error_block(error));
        } else if loading && browse.documents.is_empty() {
            body = body.child(kit::loading());
        }
        let ready = browse.load.ready().is_some();
        if ready && browse.documents.is_empty() && browse.next.is_none() {
            body = body.child(no_documents());
        }
        // A page can be empty while the store has more to search.
        if !browse.documents.is_empty() || browse.next.is_some() {
            body = body.child(self.render_status(cx));
        }
        if let Some(grid) = &self.browse.grid {
            body = body.child(grid_frame(320.0, grid.clone()));
        }
        if let Some(edit) = &self.browse.edit {
            body = body.child(self.render_edit(edit, cx));
        } else if let Some(viewer) = &self.browse.viewer {
            body = body
                .child(self.render_document_actions(cx))
                .child(grid_frame(300.0, viewer.clone()));
        } else if self.browse.grid.is_some() {
            body = body.child(dim(localization::text("workbench.documents.select_hint")));
        }
        body.into_any_element()
    }

    /// The tree of the selected document, built when it is first drawn.
    fn sync_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.browse.viewer.is_some() {
            return;
        }
        let Some(document) = self
            .browse
            .selected
            .and_then(|at| self.browse.documents.get(at))
        else {
            return;
        };
        let name = self.collection.as_ref().map(|c| c.name.as_str());
        // Without rules nothing is known to be safe to show.
        let Some(mask) = &self.mask else {
            return;
        };
        let (shown, masked) = mask.document(document, name);
        let (title, text) = (self.target(), shown.to_string());
        self.browse.masked = masked;
        self.browse.viewer =
            Some(cx.new(|cx| StructuredDataViewer::new(&title, &text, window, cx).embedded()));
    }

    fn render_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let browse = &self.browse;
        let count = browse.documents.len().to_string();
        let more = browse.next.is_some();
        let kept = self.within_limit(KEPT);
        let text = if more {
            localization::format(
                "workbench.documents.count_partial",
                &[("count", count.as_str())],
            )
        } else {
            localization::format(
                "workbench.documents.count_all",
                &[("count", count.as_str())],
            )
        };
        controls()
            .child(dim(text))
            .children(browse.cost.as_ref().map(|(cost, unit)| {
                let cost = format!("{cost:.2}");
                dim(localization::format(
                    "workbench.documents.cost",
                    &[("cost", cost.as_str()), ("unit", unit.as_str())],
                ))
            }))
            .when(browse.left_out > 0, |row| {
                let fields = browse.left_out.to_string();
                row.child(warning(localization::format(
                    "workbench.documents.fields_left_out",
                    &[("count", fields.as_str())],
                )))
            })
            .when(more && browse.documents.len() < kept, |row| {
                row.child(
                    Button::new("documents-more")
                        .label(localization::text("workbench.documents.more_button"))
                        .small()
                        .disabled(browse.load.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(next) = this.browse.next.take() {
                                this.read_page(Some(next), cx);
                            }
                        })),
                )
            })
            .when(more && browse.documents.len() >= kept, |row| {
                row.child(dim(localization::text("workbench.documents.page_full")))
            })
            .into_any_element()
    }

    fn render_document_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let lock = self.lock_reason();
        let blocked = lock.is_some() || self.browse.saving.is_some();
        controls()
            .child(
                Button::new("documents-edit")
                    .label(localization::text("workbench.documents.edit_button"))
                    .small()
                    .disabled(blocked)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_edit(false, window, cx);
                    })),
            )
            .child(
                Button::new("documents-delete")
                    .label(localization::text("workbench.documents.delete_button"))
                    .small()
                    .disabled(blocked)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ask(Change::Delete, window, cx);
                    })),
            )
            .children(lock.map(dim))
            .into_any_element()
    }

    fn render_edit(&self, edit: &Edit, cx: &mut Context<Self>) -> AnyElement {
        let change = if edit.original.is_some() {
            Change::Replace
        } else {
            Change::Insert
        };
        let hint = match change {
            Change::Insert => localization::text("workbench.documents.new_hint"),
            _ => localization::text("workbench.documents.edit_hint"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(dim(hint))
            .child(code(280.0, Textarea::new(&edit.text).h_full()))
            .child(
                controls()
                    .child(
                        Button::new("documents-save")
                            .label(localization::text("workbench.documents.save_button"))
                            .primary()
                            .small()
                            .loading(self.browse.saving.is_some())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask(change, window, cx);
                            })),
                    )
                    .child(
                        Button::new("documents-cancel")
                            .label(localization::text("workbench.documents.cancel_button"))
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.browse.edit = None;
                                this.browse.notice = None;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page can move on while the question is open.
    #[test]
    fn a_confirmed_change_is_only_for_the_place_it_named() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "http://localhost:8000",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::DynamoDb;
        let open = || -> Store {
            let opened = sqlly_services::query::docstore::open(&profile);
            crate::tokio_handle().block_on(opened).unwrap().into()
        };
        let asked = Asked {
            store: open(),
            request: Request {
                profile: profile.clone(),
                database: Some("shop".into()),
                statement: String::new(),
                change: true,
            },
        };
        assert!(asked.clone().is_same_place(&asked));
        let mut other = asked.clone();
        other.request.database = Some("archive".into());
        assert!(!other.is_same_place(&asked));
        let mut other = asked.clone();
        other.store = open();
        assert!(!other.is_same_place(&asked), "connected again");
    }
}
