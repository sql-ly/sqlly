//! Azure Monitor query packs: list, open, keep a copy, and add a query.

use gpui::prelude::*;
use gpui::{Context, Entity, Window};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_core::EntraAccountBinding;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::saved_queries::{QueryPack, SavedQuery, pack_query_body};
use sqlly_services::security::authorize_url::AZURE_BROWSER_SCOPE;
use sqlly_services::security::azure::EntraAccountId;

use super::files::{self, Draft};
use super::pack_list::{self, PackQueries, Packs};
use super::{Note, dim, grid_box, note_line, part_body, row, selected, text_grid, with_app};
use crate::app::workspace_file::OpenQueryTab;
use crate::azure_sql_token::{EntraSqlTokenProvider, SqlTokenOutcome};
use crate::kusto_studio::StudioContext;
use crate::localization;

struct OpenPack {
    pack: QueryPack,
    queries: PackQueries,
    grid: Option<Entity<SqllyDataTable>>,
}

pub struct PacksPart {
    ctx: StudioContext,
    accounts: Vec<EntraAccountBinding>,
    provider: Option<EntraSqlTokenProvider>,
    account: usize,
    packs: Option<Packs>,
    grid: Option<Entity<SqllyDataTable>>,
    open: Option<OpenPack>,
    /// KQL tabs offered for the open pack, while the user picks one.
    offered: Vec<OpenQueryTab>,
    /// The tab the user is asked to confirm.
    confirm: Option<OpenQueryTab>,
    busy: bool,
    note: Option<Note>,
}

/// A management token for `account`, or why there is none.
async fn token(
    provider: &EntraSqlTokenProvider,
    account: &EntraAccountBinding,
) -> Result<String, String> {
    if let Some(why) = crate::azure_http::stopped_offline() {
        return Err(why);
    }
    match provider
        .ensure_token_for_scope(account, AZURE_BROWSER_SCOPE)
        .await
    {
        SqlTokenOutcome::Token { access_token, .. } => Ok(access_token),
        SqlTokenOutcome::SignInRequired | SqlTokenOutcome::AccountNotRegistered => Err(
            localization::text("kusto_studio.saved_queries.sign_in_again"),
        ),
        SqlTokenOutcome::Failed(error) => Err(error),
    }
}

impl PacksPart {
    pub fn new(ctx: StudioContext, cx: &mut Context<Self>) -> Self {
        let mut part = Self {
            ctx,
            accounts: Vec::new(),
            provider: None,
            account: 0,
            packs: None,
            grid: None,
            open: None,
            offered: Vec::new(),
            confirm: None,
            busy: false,
            note: None,
        };
        part.refresh(cx);
        part
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        with_app(
            cx,
            |app, _| app.azure_session(),
            |this, (accounts, provider), _| {
                if this.accounts != accounts {
                    // The connection's own account first.
                    let own = this.ctx.profile.entra_account.as_ref();
                    this.account = own
                        .and_then(|own| {
                            accounts
                                .iter()
                                .position(|account| account.account_id == own.account_id)
                        })
                        .unwrap_or_default();
                    this.accounts = accounts;
                    this.forget();
                }
                this.provider = Some(provider);
            },
        );
    }

    /// Drop what another account could see.
    fn forget(&mut self) {
        self.packs = None;
        self.grid = None;
        self.close_pack();
    }

    fn close_pack(&mut self) {
        self.open = None;
        self.offered.clear();
        self.confirm = None;
    }

    /// Get a token, run `work` with it, and hand the answer to `done`.
    /// Nothing else can start meanwhile.
    fn request<T, F>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(String) -> F + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        let (Some(account), Some(provider)) = (
            self.accounts.get(self.account).cloned(),
            self.provider.clone(),
        ) else {
            return;
        };
        self.busy = true;
        self.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match token(&provider, &account).await {
                Ok(token) => crate::tokio_handle()
                    .spawn(work(token))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string())),
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(value) => done(this, value, cx),
                    Err(error) => {
                        this.note = Note::problem(localization::format(
                            "kusto_studio.saved_queries.azure_failed",
                            &[("error", error)],
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn list(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.accounts.get(self.account) else {
            return;
        };
        let id = EntraAccountId(account.account_id.clone());
        self.forget();
        self.request(
            cx,
            move |token| pack_list::list_packs(id, token),
            |this, packs, cx| {
                let rows: Vec<_> = packs
                    .packs
                    .iter()
                    .map(|pack| {
                        vec![
                            Some(pack.name.clone()),
                            Some(pack.resource_group.clone()),
                            pack.location.clone(),
                        ]
                    })
                    .collect();
                this.grid = if rows.is_empty() {
                    None
                } else {
                    text_grid(
                        vec![
                            localization::text("kusto_studio.saved_queries.pack_column"),
                            localization::text("kusto_studio.saved_queries.resource_group_column"),
                            localization::text("kusto_studio.saved_queries.location_column"),
                        ],
                        rows,
                        cx,
                    )
                };
                this.packs = Some(packs);
            },
        );
    }

    fn show_queries(&mut self, cx: &mut Context<Self>) {
        let row = selected(self.grid.as_ref(), cx).first().copied();
        let pack = self
            .packs
            .as_ref()
            .and_then(|packs| packs.packs.get(row?))
            .cloned();
        match pack {
            Some(pack) => self.load_pack(pack, cx),
            None => {
                self.note = Note::problem(localization::text(
                    "kusto_studio.saved_queries.select_pack_first",
                ));
                cx.notify();
            }
        }
    }

    fn load_pack(&mut self, pack: QueryPack, cx: &mut Context<Self>) {
        self.close_pack();
        let asked = pack.clone();
        self.request(
            cx,
            move |token| pack_list::list_queries(asked, token),
            |this, queries, cx| {
                let rows: Vec<_> = queries
                    .queries
                    .iter()
                    .map(|query| {
                        vec![
                            Some(query.name.clone()),
                            query.description.clone(),
                            Some(query.tags.join(", ")),
                            query.modified.clone(),
                        ]
                    })
                    .collect();
                let grid = if rows.is_empty() {
                    None
                } else {
                    text_grid(
                        vec![
                            localization::text("kusto_studio.saved_queries.pack_query_column"),
                            localization::text(
                                "kusto_studio.saved_queries.pack_description_column",
                            ),
                            localization::text("kusto_studio.saved_queries.pack_labels_column"),
                            localization::text("kusto_studio.saved_queries.pack_modified_column"),
                        ],
                        rows,
                        cx,
                    )
                };
                this.open = Some(OpenPack {
                    pack,
                    queries,
                    grid,
                });
            },
        );
    }

    fn picked(&mut self, cx: &gpui::App) -> Vec<sqlly_kusto::saved_queries::PackQuery> {
        let picked: Vec<_> = self
            .open
            .as_ref()
            .map(|open| {
                selected(open.grid.as_ref(), cx)
                    .into_iter()
                    .filter_map(|row| open.queries.queries.get(row).cloned())
                    .collect()
            })
            .unwrap_or_default();
        self.note = if picked.is_empty() {
            Note::problem(localization::text(
                "kusto_studio.saved_queries.select_pack_query",
            ))
        } else {
            None
        };
        picked
    }

    fn open_queries(&mut self, cx: &mut Context<Self>) {
        for query in self.picked(cx) {
            self.ctx.open_kql(query.name, query.body, cx);
        }
        cx.notify();
    }

    fn keep_copies(&mut self, cx: &mut Context<Self>) {
        let picked = self.picked(cx);
        cx.notify();
        let Some(open) = self.open.as_ref().filter(|_| !picked.is_empty()) else {
            return;
        };
        let folder = open.pack.name.clone();
        let save = cx.background_spawn(async move {
            let root = files::library_root();
            let mut saved = 0;
            let mut problem = None;
            for query in picked {
                let draft = Draft {
                    name: query.name,
                    folder: folder.clone(),
                    query: SavedQuery {
                        description: query.description,
                        // A comma separates tags in the library.
                        tags: query.tags.iter().map(|t| t.replace(',', " ")).collect(),
                        text: query.body,
                        ..SavedQuery::default()
                    },
                };
                match files::save(&root, draft, None) {
                    Ok(_) => saved += 1,
                    Err(error) => problem = Some(error),
                }
            }
            (saved, problem)
        });
        cx.spawn(async move |this, cx| {
            let (saved, problem): (usize, Option<String>) = save.await;
            let _ = this.update(cx, |this, cx| {
                let saved = localization::count(saved);
                this.note = match problem {
                    Some(error) => Note::problem(localization::format(
                        "kusto_studio.saved_queries.copies_not_saved",
                        &[("saved", saved), ("error", error)],
                    )),
                    None => Note::done(localization::format(
                        "kusto_studio.saved_queries.copies_saved",
                        &[("saved", saved)],
                    )),
                };
                super::tell_library(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn offer_tabs(&mut self, cx: &mut Context<Self>) {
        self.confirm = None;
        with_app(
            cx,
            |app, cx| app.open_query_tabs(cx),
            |this, tabs, _| {
                this.offered = tabs
                    .into_iter()
                    .filter(|open| open.connection.as_ref().is_some_and(|c| c.engine.is_kql()))
                    .collect();
                this.note = if this.offered.is_empty() {
                    Note::problem(localization::text(
                        "kusto_studio.saved_queries.no_tab_to_add",
                    ))
                } else {
                    None
                };
            },
        );
    }

    fn add_confirmed(&mut self, cx: &mut Context<Self>) {
        let (Some(open), Some(tab)) = (&self.open, self.confirm.take()) else {
            return;
        };
        let pack = open.pack.clone();
        let Some(url) = pack.query_url(&uuid::Uuid::new_v4().to_string()) else {
            return;
        };
        let query = SavedQuery::parse(&tab.tab.text);
        let body = pack_query_body(
            &tab.tab.title,
            query.description.as_deref().unwrap_or_default(),
            &query.text,
            &query.tags,
        );
        self.offered.clear();
        self.request(
            cx,
            move |token| pack_list::add_query(url, body, token),
            move |this, (), cx| {
                this.load_pack(pack, cx);
                this.note = Note::done(localization::format(
                    "kusto_studio.saved_queries.added_to_pack",
                    &[("query", tab.tab.title)],
                ));
            },
        );
    }

    fn account_row(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut line = row();
        for (index, account) in self.accounts.iter().enumerate() {
            let name = account
                .username
                .clone()
                .unwrap_or_else(|| account.account_id.clone());
            let mut button = Button::new(("kusto-pack-account", index))
                .small()
                .disabled(self.busy)
                .label(name);
            if index == self.account {
                button = button.primary();
            }
            line = line.child(button.on_click(cx.listener(move |this, _, _, cx| {
                if this.account != index {
                    this.account = index;
                    this.forget();
                }
                cx.notify();
            })));
        }
        line.child(
            Button::new("kusto-pack-list")
                .small()
                .disabled(self.busy)
                .label(localization::text(
                    "kusto_studio.saved_queries.list_packs_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.list(cx))),
        )
    }

    fn pack_body(&self, open: &OpenPack, cx: &mut Context<Self>) -> gpui::Div {
        let mut body = part_body().child(dim(localization::format(
            "kusto_studio.saved_queries.pack_heading",
            &[
                ("pack", open.pack.name.clone()),
                ("count", localization::count(open.queries.queries.len())),
            ],
        )));
        if open.queries.unread > 0 {
            body = body.child(dim(localization::format(
                "kusto_studio.saved_queries.pack_queries_unread",
                &[("count", localization::count(open.queries.unread))],
            )));
        }
        if open.queries.cut {
            body = body.child(dim(localization::text(
                "kusto_studio.saved_queries.pack_queries_cut",
            )));
        }
        let mut actions = row();
        if !open.queries.queries.is_empty() {
            actions = actions
                .child(
                    Button::new("kusto-pack-open")
                        .small()
                        .label(localization::text(
                            "kusto_studio.saved_queries.open_pack_query_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.open_queries(cx))),
                )
                .child(
                    Button::new("kusto-pack-copy")
                        .small()
                        .label(localization::text(
                            "kusto_studio.saved_queries.keep_copy_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.keep_copies(cx))),
                );
        }
        body = body.child(
            actions.child(
                Button::new("kusto-pack-add")
                    .small()
                    .disabled(self.busy)
                    .label(localization::text(
                        "kusto_studio.saved_queries.add_to_pack_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.offer_tabs(cx))),
            ),
        );
        if let Some(tab) = &self.confirm {
            return body
                .child(dim(localization::format(
                    "kusto_studio.saved_queries.confirm_add",
                    &[
                        ("query", tab.tab.title.clone()),
                        ("pack", open.pack.name.clone()),
                        ("group", open.pack.resource_group.clone()),
                    ],
                )))
                .child(
                    row()
                        .child(
                            Button::new("kusto-pack-confirm")
                                .small()
                                .primary()
                                .disabled(self.busy)
                                .label(localization::text(
                                    "kusto_studio.saved_queries.confirm_add_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.add_confirmed(cx))),
                        )
                        .child(
                            Button::new("kusto-pack-cancel")
                                .small()
                                .label(localization::text(
                                    "kusto_studio.saved_queries.cancel_add_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm = None;
                                    this.offered.clear();
                                    cx.notify();
                                })),
                        ),
                );
        }
        if !self.offered.is_empty() {
            let mut tabs = row();
            for (index, tab) in self.offered.iter().enumerate() {
                tabs = tabs.child(
                    Button::new(("kusto-pack-tab", index))
                        .small()
                        .label(tab.tab.title.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm = this.offered.get(index).cloned();
                            cx.notify();
                        })),
                );
            }
            body = body
                .child(dim(localization::text(
                    "kusto_studio.saved_queries.choose_tab_to_add",
                )))
                .child(tabs);
        }
        body.children(grid_box(open.grid.as_ref()))
    }
}

impl Render for PacksPart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = part_body().child(dim(localization::text(
            "kusto_studio.saved_queries.packs_help",
        )));
        if self.accounts.is_empty() {
            return body.child(dim(localization::text(
                "kusto_studio.saved_queries.no_account",
            )));
        }
        body = body
            .child(self.account_row(cx))
            .children(note_line(self.note.as_ref()));
        if self.busy {
            body = body.child(crate::kusto_studio::kit::loading());
        }
        if let Some(packs) = &self.packs {
            body = body.child(dim(localization::format(
                "kusto_studio.saved_queries.packs_found",
                &[
                    ("packs", localization::count(packs.packs.len())),
                    ("subscriptions", localization::count(packs.subscriptions)),
                ],
            )));
            if packs.unread > 0 {
                body = body.child(dim(localization::format(
                    "kusto_studio.saved_queries.packs_unread",
                    &[
                        ("count", localization::count(packs.unread)),
                        ("error", packs.problem.clone().unwrap_or_default()),
                    ],
                )));
            }
            if !packs.packs.is_empty() {
                body = body
                    .child(
                        row().child(
                            Button::new("kusto-pack-show")
                                .small()
                                .disabled(self.busy)
                                .label(localization::text(
                                    "kusto_studio.saved_queries.show_queries_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.show_queries(cx))),
                        ),
                    )
                    .children(grid_box(self.grid.as_ref()));
            }
        }
        body.children(self.open.as_ref().map(|open| self.pack_body(open, cx)))
    }
}
