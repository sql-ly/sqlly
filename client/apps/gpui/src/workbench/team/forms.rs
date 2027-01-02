//! The two forms of the team library: a query, and a link to one.

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, Textarea};
use gpui_component::select::{Select, SelectState};
use gpui_component::{Disableable as _, IndexPath, Sizable as _};
use sqlly_services::team_client::{
    LinkDraft, LinkLimits, LinkParameter, People, TeamDraft, TeamProfile,
};

use super::*;
use crate::segmented::segmented_control;

/// Types a parameter can have, by the server's names.
const KINDS: [(&str, &str); 6] = [
    ("text", "team.link.kind_text"),
    ("integer", "team.link.kind_integer"),
    ("number", "team.link.kind_number"),
    ("date", "team.link.kind_date"),
    ("datetime", "team.link.kind_datetime"),
    ("boolean", "team.link.kind_boolean"),
];

fn input(value: &str, window: &mut Window, cx: &mut Context<TeamView>) -> Entity<InputState> {
    let value = value.to_string();
    cx.new(|cx| {
        let mut state = InputState::new(window, cx);
        state.set_value(value, window, cx);
        state
    })
}

fn area(
    value: &str,
    rows: (usize, usize),
    window: &mut Window,
    cx: &mut Context<TeamView>,
) -> Entity<TextareaState> {
    let value = value.to_string();
    cx.new(|cx| {
        let mut state = TextareaState::new(window, cx).auto_grow(rows.0, rows.1);
        state.set_value(value, window, cx);
        state
    })
}

fn select(
    items: Vec<String>,
    window: &mut Window,
    cx: &mut Context<TeamView>,
) -> Entity<SelectState<Vec<String>>> {
    let first = (!items.is_empty()).then(|| IndexPath::new(0));
    cx.new(|cx| SelectState::new(items, first, window, cx))
}

fn value(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_string()
}

fn filled(input: &Entity<InputState>, cx: &App) -> Option<String> {
    Some(value(input, cx)).filter(|text| !text.is_empty())
}

/// One name per line: a group's name can hold commas.
fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn labeled(label: String, control: impl IntoElement) -> Div {
    column()
        .gap(px(Theme::scaled(4.0)))
        .min_w(px(Theme::scaled(200.0)))
        .flex_1()
        .child(label)
        .child(control)
}

fn buttons(action: String, busy: bool, cx: &mut Context<TeamView>) -> Div {
    row()
        .child(
            Button::new("team-form-save")
                .primary()
                .label(action)
                .loading(busy)
                .disabled(busy)
                .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
        )
        .child(
            Button::new("team-form-cancel")
                .ghost()
                .label(t("team_queries.cancel"))
                .disabled(busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.form = Form::None;
                    this.problem = None;
                    cx.notify();
                })),
        )
}

pub(super) struct Editor {
    /// The query as it was when its text was read; `None` shares a new one.
    base: Option<Box<TeamQuery>>,
    /// What someone else saved since.
    theirs: Option<Box<TeamQuery>>,
    /// `theirs` still has to be put in its box.
    unsettled: bool,
    profiles: Vec<TeamProfile>,
    profile: Entity<SelectState<Vec<String>>>,
    name: Entity<InputState>,
    folder: Entity<InputState>,
    description: Entity<TextareaState>,
    connection: Entity<InputState>,
    database: Entity<InputState>,
    sql: Entity<TextareaState>,
    their_sql: Entity<TextareaState>,
}

impl Editor {
    pub(super) fn for_new(
        profiles: Vec<TeamProfile>,
        window: &mut Window,
        cx: &mut Context<TeamView>,
    ) -> Self {
        Self::build(None, profiles, window, cx)
    }

    pub(super) fn of(query: TeamQuery, window: &mut Window, cx: &mut Context<TeamView>) -> Self {
        Self::build(Some(Box::new(query)), Vec::new(), window, cx)
    }

    fn build(
        base: Option<Box<TeamQuery>>,
        profiles: Vec<TeamProfile>,
        window: &mut Window,
        cx: &mut Context<TeamView>,
    ) -> Self {
        let old = base.as_deref();
        let of = |read: fn(&TeamQuery) -> Option<&str>| old.and_then(read).unwrap_or_default();
        let names = profiles.iter().map(|p| p.name.clone()).collect();
        let name = input(of(|q| Some(&q.name)), window, cx);
        name.update(cx, |state, cx| state.focus(window, cx));
        Self {
            profile: select(names, window, cx),
            profiles,
            name,
            folder: input(of(|q| Some(&q.folder)), window, cx),
            description: area(of(|q| Some(&q.description)), (2, 5), window, cx),
            connection: input(of(|q| q.connection.as_deref()), window, cx),
            database: input(of(|q| q.database.as_deref()), window, cx),
            sql: area(of(|q| Some(&q.sql)), (8, 24), window, cx),
            their_sql: area("", (4, 16), window, cx),
            theirs: None,
            unsettled: false,
            base,
        }
    }

    pub(super) fn conflict(&mut self, current: TeamQuery) {
        self.theirs = Some(Box::new(current));
        self.unsettled = true;
    }

    /// Show their text, now that there is a window.
    pub(super) fn settle(&mut self, window: &mut Window, cx: &mut Context<TeamView>) {
        if std::mem::take(&mut self.unsettled)
            && let Some(theirs) = &self.theirs
        {
            let sql = theirs.sql.clone();
            self.their_sql
                .update(cx, |state, cx| state.set_value(sql, window, cx));
        }
    }

    fn draft(&self, cx: &App) -> TeamDraft {
        TeamDraft {
            name: value(&self.name, cx),
            sql: self.sql.read(cx).value().to_string(),
            connection: filled(&self.connection, cx),
            database: filled(&self.database, cx),
            description: Some(self.description.read(cx).value().trim().to_string()),
            folder: Some(value(&self.folder, cx)),
            revision: self.base.as_ref().map_or(0, |q| q.revision),
        }
    }

    pub(super) fn render(&self, busy: bool, cx: &mut Context<TeamView>) -> Div {
        let mut form = column();
        if let Some(theirs) = &self.theirs {
            form = form
                .child(
                    div()
                        .text_color(Theme::warning())
                        .child(t("team.conflict.body")),
                )
                .child(labeled(
                    format!(
                        "{} · {} · {}",
                        t("team.conflict.theirs"),
                        theirs.updated_by,
                        when(theirs.updated_at)
                    ),
                    Textarea::new(&self.their_sql)
                        .readonly(true)
                        .font_family(Theme::editor_font_family()),
                ))
                .child(
                    row()
                        .child(
                            Button::new("team-keep-mine")
                                .small()
                                .label(t("workbench.team.keep_mine"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Form::Edit(editor) = &mut this.form {
                                        editor.base = editor.theirs.take();
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("team-use-theirs")
                                .small()
                                .label(t("workbench.team.use_theirs"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.form = Form::None;
                                    if let Some(id) = this.selected.clone() {
                                        this.select(id, cx);
                                    }
                                    cx.notify();
                                })),
                        ),
                );
        }
        form.child(
            row()
                .items_start()
                .child(labeled(t("team.library.name"), Input::new(&self.name)))
                .child(labeled(t("team.library.folder"), Input::new(&self.folder))),
        )
        .when(self.profiles.len() > 1, |d| {
            d.child(labeled(
                t("workbench.team.profile"),
                Select::new(&self.profile),
            ))
        })
        .child(labeled(
            t("team.library.description"),
            Textarea::new(&self.description),
        ))
        .child(
            row()
                .items_start()
                .child(labeled(
                    t("workbench.team.connection"),
                    Input::new(&self.connection),
                ))
                .child(labeled(
                    t("team.library.database"),
                    Input::new(&self.database),
                )),
        )
        .child(labeled(
            t("team.library.sql"),
            Textarea::new(&self.sql).font_family(Theme::editor_font_family()),
        ))
        // While their version waits for an answer, saving would only meet it
        // again.
        .child(buttons(
            t("team.library.save"),
            busy || self.theirs.is_some(),
            cx,
        ))
    }
}

struct Field {
    name: String,
    label: Entity<InputState>,
    kind: Entity<SelectState<Vec<String>>>,
    required: bool,
    default: Entity<InputState>,
    choices: Entity<TextareaState>,
}

impl Field {
    fn render(&self, ix: usize, cx: &mut Context<TeamView>) -> Div {
        column()
            .p(px(Theme::scaled(10.0)))
            .rounded(px(Theme::scaled(6.0)))
            .border_1()
            .border_color(Theme::border())
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(self.name.clone()),
            )
            .child(
                row()
                    .items_start()
                    .child(labeled(t("team.link.label"), Input::new(&self.label)))
                    .child(labeled(t("team.link.kind"), Select::new(&self.kind)))
                    .child(labeled(t("team.link.default"), Input::new(&self.default))),
            )
            .child(labeled(
                t("team.link.choices"),
                Textarea::new(&self.choices),
            ))
            .child(crate::form_controls::checkbox_row(
                Checkbox::new(("team-required", ix))
                    .checked(self.required)
                    .label(t("team.link.required"))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        if let Form::Link(form) = &mut this.form
                            && let Some(field) = form.fields.get_mut(ix)
                        {
                            field.required = *on;
                        }
                        cx.notify();
                    })),
            ))
    }
}

pub(super) struct LinkForm {
    query: String,
    title: Entity<InputState>,
    description: Entity<TextareaState>,
    fields: Vec<Field>,
    /// Off until it is chosen; named people then have to be named.
    everyone: bool,
    users: Entity<TextareaState>,
    groups: Entity<TextareaState>,
    rows: Entity<InputState>,
    seconds: Entity<InputState>,
    at_once: Entity<InputState>,
    days: Entity<InputState>,
    hide: Entity<TextareaState>,
}

impl LinkForm {
    pub(super) fn new(
        query: &TeamQuery,
        names: Vec<String>,
        window: &mut Window,
        cx: &mut Context<TeamView>,
    ) -> Self {
        let limits = LinkLimits::default();
        let fields = names
            .into_iter()
            .map(|name| Field {
                label: input(&name, window, cx),
                kind: select(KINDS.iter().map(|(_, key)| t(key)).collect(), window, cx),
                required: true,
                default: input("", window, cx),
                choices: area("", (1, 4), window, cx),
                name,
            })
            .collect();
        Self {
            query: query.id.clone(),
            title: input(&query.name, window, cx),
            description: area(&query.description, (2, 5), window, cx),
            fields,
            everyone: false,
            users: area("", (2, 5), window, cx),
            groups: area("", (2, 5), window, cx),
            rows: input(&limits.rows.to_string(), window, cx),
            seconds: input(&limits.seconds.to_string(), window, cx),
            at_once: input(&limits.at_once.to_string(), window, cx),
            days: input("30", window, cx),
            hide: area("", (1, 4), window, cx),
        }
    }

    fn draft(&self, cx: &App) -> Reply<LinkDraft> {
        let refused = |code: &str| TeamError::Refused(code.into());
        let number = |input: &Entity<InputState>| {
            value(input, cx)
                .parse::<u32>()
                .map_err(|_| refused("invalid_limits"))
        };
        let list = |area: &Entity<TextareaState>| lines(&area.read(cx).value());
        let people = (!self.everyone).then(|| People {
            users: list(&self.users),
            groups: list(&self.groups),
        });
        if people
            .as_ref()
            .is_some_and(|p| p.users.is_empty() && p.groups.is_empty())
        {
            return Err(refused("invalid_people"));
        }
        let parameters = self
            .fields
            .iter()
            .map(|field| {
                let kind = field.kind.read(cx).selected_index(cx);
                LinkParameter {
                    name: field.name.clone(),
                    label: value(&field.label, cx),
                    kind: KINDS[kind.map_or(0, |ix| ix.row)].0.to_string(),
                    required: field.required,
                    default: value(&field.default, cx),
                    choices: list(&field.choices),
                }
            })
            .collect();
        Ok(LinkDraft {
            title: value(&self.title, cx),
            description: self.description.read(cx).value().trim().to_string(),
            people,
            limits: LinkLimits {
                rows: number(&self.rows)?,
                seconds: number(&self.seconds)?,
                at_once: number(&self.at_once)?,
            },
            days: match filled(&self.days, cx) {
                Some(days) => Some(days.parse().map_err(|_| refused("invalid_expires"))?),
                None => None,
            },
            parameters,
            hide: list(&self.hide),
        })
    }

    pub(super) fn render(&self, busy: bool, cx: &mut Context<TeamView>) -> Div {
        let view = cx.entity();
        let audience = segmented_control(
            "team-audience",
            [
                (false, t("team.library.only")),
                (true, t("team.link.everyone")),
            ],
            self.everyone,
            move |everyone, _, app| {
                view.update(app, |this, cx| {
                    if let Form::Link(form) = &mut this.form {
                        form.everyone = everyone;
                    }
                    cx.notify();
                });
            },
        );
        let mut form = column()
            .child(heading(t("team.link.make")))
            .child(dim(t("team.link.note")))
            .child(labeled(t("team.link.title"), Input::new(&self.title)))
            .child(labeled(
                t("team.library.description"),
                Textarea::new(&self.description),
            ));
        for (ix, field) in self.fields.iter().enumerate() {
            form = form.child(field.render(ix, cx));
        }
        form.child(heading(t("team.link.audience")))
            .child(row().child(audience))
            .when(!self.everyone, |d| {
                d.child(
                    row()
                        .items_start()
                        .child(labeled(t("team.link.users"), Textarea::new(&self.users)))
                        .child(labeled(t("team.link.groups"), Textarea::new(&self.groups))),
                )
            })
            .child(
                row()
                    .items_start()
                    .child(labeled(t("team.link.rows"), Input::new(&self.rows)))
                    .child(labeled(t("team.link.seconds"), Input::new(&self.seconds)))
                    .child(labeled(t("team.link.at_once"), Input::new(&self.at_once)))
                    .child(labeled(t("team.link.days"), Input::new(&self.days))),
            )
            .child(labeled(t("team.link.hide"), Textarea::new(&self.hide)))
            .child(buttons(t("team.link.make"), busy, cx))
    }
}

impl TeamView {
    /// Send the open form.
    fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else { return };
        match &self.form {
            Form::None => {}
            Form::Edit(editor) => {
                let draft = editor.draft(cx);
                let id = editor.base.as_ref().map(|q| q.id.clone());
                let profile = editor.profile.read(cx).selected_index(cx);
                let profile = editor.profiles.get(profile.map_or(0, |ix| ix.row));
                let profile = profile.map(|p| p.id.clone()).unwrap_or_default();
                let work = async move {
                    match id {
                        Some(id) => client.update(&id, &draft).await,
                        None => client.share(&profile, &draft).await,
                    }
                };
                self.change(work, cx, Self::saved);
            }
            Form::Link(form) => {
                let draft = match form.draft(cx) {
                    Ok(draft) => draft,
                    Err(error) => {
                        self.problem = Some(error);
                        cx.notify();
                        return;
                    }
                };
                let id = form.query.clone();
                let work = async move { client.make_link(&id, &draft).await };
                self.change(work, cx, |this, link, cx| {
                    this.form = Form::None;
                    // Copied at once: sending it is what it was made for.
                    this.copy(link.url.clone(), cx);
                    match &mut this.links {
                        Links::Ready(links) => links.insert(0, link),
                        _ => this.links = Links::Ready(vec![link]),
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_one_per_line_because_groups_hold_commas() {
        assert_eq!(
            lines(" cn=sales,ou=eu \n\r\nana@example.com\n"),
            ["cn=sales,ou=eu", "ana@example.com"]
        );
    }

    #[test]
    fn every_type_has_a_name() {
        for (code, key) in KINDS {
            assert_eq!(key, format!("team.link.kind_{code}"));
            assert_ne!(t(key), key);
        }
    }
}
