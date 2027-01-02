//! What the team library looks like: the connect page, the list, one query.

use gpui::{AnyElement, Render};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, Textarea};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_services::team_client::keys_page;

use super::*;

/// Rows of the list drawn at once; the search narrows it.
const LIST_CAP: usize = 400;

impl TeamView {
    fn render_messages(&self) -> Div {
        column()
            .children(self.problem.as_ref().map(|error| {
                let (message, detail) = explain(error);
                column()
                    .gap(px(Theme::scaled(2.0)))
                    .child(div().text_color(Theme::error()).child(message))
                    .when(!detail.is_empty(), |d| d.child(dim(detail)))
            }))
            .children(
                self.note
                    .clone()
                    .map(|note| div().text_color(Theme::success()).child(note)),
            )
    }

    /// The question before a change that is hard to take back.
    fn render_confirm(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (question, action) = match self.confirming.as_ref()? {
            Confirm::Disconnect => (
                t("workbench.team.disconnect_question"),
                t("workbench.team.disconnect"),
            ),
            Confirm::Delete => (t("team.library.delete_note"), t("team.library.delete")),
            Confirm::Restore(version) => (
                tf(
                    "workbench.team.restore_question",
                    &[("number", version.to_string())],
                ),
                t("team.library.restore"),
            ),
            Confirm::Revoke(_) => (t("workbench.team.revoke_question"), t("team.link.revoke")),
        };
        Some(
            row()
                .p(px(Theme::scaled(8.0)))
                .rounded(px(Theme::scaled(6.0)))
                .border_1()
                .border_color(Theme::warning())
                .child(question)
                .child(
                    Button::new("team-confirm")
                        .small()
                        .danger()
                        .label(action)
                        .loading(self.busy)
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                )
                .child(
                    Button::new("team-confirm-cancel")
                        .small()
                        .ghost()
                        .label(t("team_queries.cancel"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn ask_first(&mut self, what: Confirm, cx: &mut Context<Self>) {
        self.confirming = Some(what);
        self.problem = None;
        self.note = None;
        cx.notify();
    }

    fn render_connect(&self, cx: &mut Context<Self>) -> AnyElement {
        let field = |label: String, input: &Entity<InputState>| {
            column()
                .gap(px(Theme::scaled(4.0)))
                .max_w(px(Theme::scaled(480.0)))
                .child(label)
                .child(Input::new(input))
        };
        kit::page(
            "team-connect",
            t("workbench.team.tab_title"),
            t("workbench.team.connect.intro"),
        )
        .child(field(t("team.keys.server"), &self.url))
        .child(field(t("team.keys.key"), &self.key))
        .child(
            row()
                .child(
                    Button::new("team-connect-go")
                        .primary()
                        .label(t("workbench.team.connect.action"))
                        .loading(self.busy)
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                )
                .child(
                    Button::new("team-connect-key")
                        .ghost()
                        .label(t("workbench.team.connect.make_key"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            match keys_page(&this.url.read(cx).value()) {
                                Ok(page) => this.ctx.open_url(page, cx),
                                Err(error) => this.problem = Some(error),
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(self.render_messages())
        .into_any_element()
    }

    fn render_header(&self, address: &str, cx: &mut Context<Self>) -> Div {
        let user = self.library.as_ref().map(|l| l.user.clone());
        row()
            .p(px(Theme::scaled(10.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(t("workbench.team.tab_title")),
            )
            .child(dim(address.to_string()).flex_1().truncate())
            .children(user.map(dim))
            .child(
                Button::new("team-new")
                    .small()
                    .primary()
                    .label(t("workbench.team.new"))
                    // An open form is not thrown away by a click beside it.
                    .disabled(
                        !matches!(self.form, Form::None)
                            || self.library.as_ref().is_none_or(|l| l.profiles.is_empty()),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        let profiles = this
                            .library
                            .as_ref()
                            .map(|l| l.profiles.clone())
                            .unwrap_or_default();
                        this.problem = None;
                        this.note = None;
                        this.confirming = None;
                        this.form = Form::Edit(Box::new(Editor::for_new(profiles, window, cx)));
                        cx.notify();
                    })),
            )
            .child(
                Button::new("team-refresh")
                    .small()
                    .label(t("workbench.team.refresh"))
                    .loading(self.loading)
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.problem = None;
                        this.refresh(cx);
                    })),
            )
            .child(
                Button::new("team-disconnect")
                    .small()
                    .ghost()
                    .label(t("workbench.team.disconnect"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ask_first(Confirm::Disconnect, cx);
                    })),
            )
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mut list = div()
            .id("team-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();
        let note = |message: String| dim(message).p(px(s(10.0)));
        if let Some(library) = &self.library {
            let words = self.search.read(cx).value();
            let folders = by_folder(&library.queries, &words);
            if library.queries.is_empty() {
                list = list.child(note(t("workbench.team.empty")));
            } else if folders.is_empty() {
                list = list.child(note(t("team.library.no_match")));
            }
            let total: usize = folders.values().map(Vec::len).sum();
            let mut left = LIST_CAP;
            for (folder, queries) in &folders {
                if left == 0 {
                    break;
                }
                if !folder.is_empty() {
                    list = list.child(
                        dim((*folder).to_string())
                            .px(px(s(10.0)))
                            .pt(px(s(8.0)))
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .truncate(),
                    );
                }
                for query in queries.iter().take(left) {
                    list = list.child(self.render_row(query, cx));
                }
                left -= queries.len().min(left);
            }
            if total > LIST_CAP {
                list = list.child(note(tf(
                    "workbench.team.more",
                    &[("count", (total - LIST_CAP).to_string())],
                )));
            }
        } else if self.loading {
            list = list.child(div().p(px(s(10.0))).child(kit::loading()));
        }
        div()
            .w(px(s(300.0)))
            .flex_none()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(Theme::border())
            .child(
                div()
                    .p(px(s(8.0)))
                    .child(Input::new(&self.search).cleanable(true).small()),
            )
            .child(list)
    }

    fn render_row(&self, query: &TeamQuery, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let selected = self.selected.as_ref() == Some(&query.id);
        let id = query.id.clone();
        div()
            .id(format!("team-row:{}", query.id))
            .px(px(s(10.0)))
            .py(px(s(4.0)))
            .cursor_pointer()
            .map(|d| {
                if selected {
                    d.bg(Theme::selection_fill())
                } else {
                    d.hover(|d| d.bg(Theme::row_hover()))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                // Typed text is not thrown away by a click beside it.
                if this.busy || !matches!(this.form, Form::None) {
                    return;
                }
                this.problem = None;
                this.note = None;
                this.select(id.clone(), cx);
            }))
            .child(
                div()
                    .truncate()
                    .text_color(Theme::selection_fg(selected, Theme::text()))
                    .child(query.name.clone()),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::selection_fg(selected, Theme::text_dim()))
                    .child(if query.description.is_empty() {
                        query.author.clone()
                    } else {
                        query.description.replace('\n', " ")
                    }),
            )
    }

    fn render_detail(&self, query: &TeamQuery, cx: &mut Context<Self>) -> Div {
        let version = |number: u64| tf("team.library.version", &[("number", number.to_string())]);
        let opens_on = target(query, &self.ctx.connections(), self.ctx.profile.as_ref());
        let mut actions = row();
        match opens_on {
            Some(profile) => {
                let title = query.name.clone();
                actions = actions.child(
                    Button::new("team-open")
                        .small()
                        .primary()
                        .label(tf(
                            "workbench.team.open_on",
                            &[("connection", profile.name.as_str())],
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let sql = this.preview.read(cx).value().to_string();
                            this.ctx.open_query(&profile, title.clone(), sql, cx);
                        })),
                );
            }
            None => actions = actions.child(dim(t("workbench.team.no_connection"))),
        }
        if query.editable {
            actions = actions
                .child(
                    Button::new("team-edit")
                        .small()
                        .label(t("workbench.team.edit"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let Some(query) = this.current().cloned() else {
                                return;
                            };
                            this.problem = None;
                            this.note = None;
                            this.confirming = None;
                            this.form = Form::Edit(Box::new(Editor::of(query, window, cx)));
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("team-link")
                        .small()
                        .label(t("team.link.make"))
                        .loading(self.busy)
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.start_link(cx))),
                );
        }
        if let Some(client) = self.client() {
            let page = client.page(&query.id);
            actions = actions.child(
                Button::new("team-page")
                    .small()
                    .ghost()
                    .label(t(if query.managed {
                        "workbench.team.people_on_server"
                    } else {
                        "workbench.team.on_server"
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ctx.open_url(page.clone(), cx);
                    })),
            );
        }
        if query.managed {
            actions = actions.child(
                Button::new("team-delete")
                    .small()
                    .ghost()
                    .label(t("team.library.delete"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.ask_first(Confirm::Delete, cx))),
            );
        }
        let mut detail = column()
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.2)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(query.name.clone()),
            )
            .when(!query.description.is_empty(), |d| {
                d.child(query.description.clone())
            })
            .child(dim(format!(
                "{} · {} · {}",
                version(query.revision),
                query.updated_by,
                when(query.updated_at)
            )))
            .child(actions);
        if let Some(older) = self.older {
            detail = detail.child(
                row()
                    .child(version(older))
                    .when(query.editable, |d| {
                        d.child(
                            Button::new("team-restore")
                                .small()
                                .label(t("team.library.restore"))
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ask_first(Confirm::Restore(older), cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("team-current")
                            .small()
                            .ghost()
                            .label(t("workbench.team.show_current"))
                            .on_click(cx.listener(|this, _, _, cx| this.show_current(cx))),
                    ),
            );
        }
        detail = detail
            .child(
                Textarea::new(&self.preview)
                    .readonly(true)
                    .font_family(Theme::editor_font_family()),
            )
            .child(heading(t("team.library.history")));
        if query.versions.is_empty() {
            detail = detail.child(dim(t("team.library.no_history")));
        }
        for earlier in &query.versions {
            let number = earlier.revision;
            detail = detail.child(
                row()
                    .child(
                        Button::new(("team-version", number))
                            .small()
                            .label(version(number))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.show_version(number, cx);
                            })),
                    )
                    .child(dim(format!("{} · {}", earlier.by, when(earlier.at)))),
            );
        }
        if query.editable {
            detail = detail
                .child(heading(t("team.link.section")))
                .child(dim(t("team.link.note")))
                .child(self.render_links(cx));
        }
        detail
    }

    fn render_links(&self, cx: &mut Context<Self>) -> Div {
        let links = match &self.links {
            Links::Loading => return column().child(kit::loading()),
            Links::Failed(error) => {
                let (message, detail) = explain(error);
                return column()
                    .child(div().text_color(Theme::error()).child(message))
                    .when(!detail.is_empty(), |d| d.child(dim(detail)));
            }
            Links::Ready(links) => links,
        };
        let mut list = column();
        if links.is_empty() {
            list = list.child(dim(t("workbench.team.no_links")));
        }
        for (ix, link) in links.iter().enumerate() {
            let mut facts = vec![t(if link.live {
                "team.link.live"
            } else {
                "team.link.ended"
            })];
            if let Some(revision) = link.revision {
                facts.push(tf(
                    "team.library.version",
                    &[("number", revision.to_string())],
                ));
            }
            if let Some(ends) = link.expires_at {
                facts.push(format!("{} {}", t("team.link.ends"), when(ends)));
            }
            let mut line = row()
                .child(link.title.clone())
                .child(dim(facts.join(" · ")));
            if link.live {
                let (url, id) = (link.url.clone(), link.id.clone());
                line = line
                    .child(
                        Button::new(("team-link-copy", ix))
                            .small()
                            .label(t("workbench.team.copy_link"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(url.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new(("team-link-revoke", ix))
                            .small()
                            .ghost()
                            .label(t("team.link.revoke"))
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ask_first(Confirm::Revoke(id.clone()), cx);
                            })),
                    );
            }
            list = list.child(line);
        }
        list
    }
}

impl Render for TeamView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(text) = self.preview_text.take() {
            self.preview
                .update(cx, |state, cx| state.set_value(text, window, cx));
        }
        if let Some((query, names)) = self.starting.take() {
            self.form = Form::Link(Box::new(LinkForm::new(&query, names, window, cx)));
        }
        if let Form::Edit(editor) = &mut self.form {
            editor.settle(window, cx);
        }
        let address = match &self.server {
            Server::Opening => {
                return div()
                    .p(px(Theme::scaled(14.0)))
                    .child(kit::loading())
                    .into_any_element();
            }
            Server::Out => return self.render_connect(cx),
            Server::In(client) => client.address().to_string(),
        };
        let body = match &self.form {
            Form::Edit(editor) => editor.render(self.busy, cx),
            Form::Link(form) => form.render(self.busy, cx),
            Form::None => match self.current() {
                Some(query) => self.render_detail(query, cx),
                None => column().when(
                    self.library.as_ref().is_some_and(|l| !l.queries.is_empty()),
                    |d| d.child(dim(t("workbench.team.pick"))),
                ),
            },
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.render_header(&address, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_list(cx))
                    .child(
                        div()
                            .id("team-detail")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .p(px(Theme::scaled(14.0)))
                            .flex()
                            .flex_col()
                            .gap(px(Theme::scaled(10.0)))
                            .child(self.render_messages())
                            .children(self.render_confirm(cx))
                            .child(body),
                    ),
            )
            .into_any_element()
    }
}
