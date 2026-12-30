use gpui::{
    AnyElement, App, Context, Div, Hsla, IntoElement, KeyDownEvent, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_services::access_review::{
    AccessItem, AccessReview, AccountFlag, ChangeKind, Decision, Elevation, Gap, GapKind,
    GroupExpansion, GroupStatus, Notice, ReviewWarning, ScopeState, WarningLevel,
    current_decisions, server_address,
};

use super::{AccessFilter, AccessReviewView, Page, SheetQuestions, Work};
use crate::localization::{format, message, text};
use crate::theme::Theme;

/// Rows drawn in the lists that are not grids; the evidence files hold all of them.
const LIST_LIMIT: usize = 200;

pub(super) fn flag_key(flag: AccountFlag) -> &'static str {
    match flag {
        AccountFlag::Disabled => "access_review.flags.disabled",
        AccountFlag::Expired => "access_review.flags.expired",
        AccountFlag::TemporarilyLocked => "access_review.flags.temporarily_locked",
        AccountFlag::Orphaned => "access_review.flags.orphaned",
        AccountFlag::CannotConnect => "access_review.flags.cannot_connect",
        AccountFlag::Stale => "access_review.flags.stale",
        AccountFlag::System => "access_review.flags.system",
        AccountFlag::Public => "access_review.flags.public",
        AccountFlag::DirectoryGroup => "access_review.flags.directory_group",
    }
}

/// Whether the account itself needs a look, as opposed to only being of a special kind.
pub(super) fn has_account_problem(item: &AccessItem) -> bool {
    [
        AccountFlag::Disabled,
        AccountFlag::Expired,
        AccountFlag::Orphaned,
        AccountFlag::CannotConnect,
        AccountFlag::Stale,
    ]
    .into_iter()
    .any(|f| item.has_flag(f))
}

pub(super) fn elevation_key(elevation: Elevation) -> &'static str {
    match elevation {
        Elevation::None => "access_review.elevation.none",
        Elevation::Elevated => "access_review.elevation.elevated",
        Elevation::Critical => "access_review.elevation.critical",
    }
}

pub(super) fn decision_key(decision: Decision) -> &'static str {
    match decision {
        Decision::Keep => "access_review.decision.keep",
        Decision::Revoke => "access_review.decision.revoke",
        Decision::FollowUp => "access_review.decision.follow_up",
    }
}

pub(super) fn change_key(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Escalated => "access_review.change.escalated",
        ChangeKind::Added => "access_review.change.added",
        ChangeKind::MemberAdded => "access_review.change.member_added",
        ChangeKind::AccessStays => "access_review.change.access_stays",
        ChangeKind::Removed => "access_review.change.removed",
        ChangeKind::EffectUnknown => "access_review.change.effect_unknown",
        ChangeKind::MemberRemoved => "access_review.change.member_removed",
        ChangeKind::UnconfirmedAddition => "access_review.change.unconfirmed_addition",
        ChangeKind::UnconfirmedRemoval => "access_review.change.unconfirmed_removal",
    }
}

/// How many people stand behind a directory group; never a bare zero for one nobody could read.
pub(super) fn people_label(review: &AccessReview, item: &AccessItem) -> String {
    if !item.has_flag(AccountFlag::DirectoryGroup) {
        return String::new();
    }
    match review.group(&item.server, &item.principal) {
        Some(g) => group_label(g),
        None => text("access_review.people.not_known"),
    }
}

/// A right that leaves out some columns, in the reader's language.
pub(super) fn except(right: &str, columns: &[String]) -> String {
    if columns.is_empty() {
        return right.to_string();
    }
    format(
        "access_review.access.right_except",
        &[("right", right), ("columns", &columns.join(", "))],
    )
}

pub(super) fn right_text(item: &AccessItem) -> String {
    if item.exception {
        except(&item.describe_without_columns(), &item.columns)
    } else {
        item.describe()
    }
}

/// Several notices as one line in the reader's language.
pub(super) fn notice_line(notices: &[Notice]) -> String {
    let lines: Vec<String> = notices.iter().map(|n| message(n.message())).collect();
    lines.join(" ")
}

fn group_label(group: &GroupExpansion) -> String {
    let count = group.people().count().to_string();
    match group.status {
        GroupStatus::Expanded => format("access_review.people.count", &[("count", &count)]),
        GroupStatus::Unverified => format("access_review.people.unverified", &[("count", &count)]),
        GroupStatus::Partial => format("access_review.people.at_least", &[("count", &count)]),
        GroupStatus::NotExpanded => text("access_review.people.not_known"),
    }
}

fn warning_line(w: &ReviewWarning) -> Div {
    let place: Vec<&str> = [w.server.as_deref(), w.database.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    let line = message(w.message.message());
    dim(if place.is_empty() {
        line
    } else {
        std::format!("{}: {line}", place.join(" / "))
    })
}

fn gap() -> gpui::Pixels {
    px(Theme::scaled(8.0))
}

fn dim(content: impl Into<SharedString>) -> Div {
    div()
        .whitespace_normal()
        .text_color(Theme::text_dim())
        .child(content.into())
}

fn body(content: impl Into<SharedString>) -> Div {
    div().whitespace_normal().child(content.into())
}

fn toned(content: impl Into<SharedString>, tone: Hsla) -> Div {
    div()
        .whitespace_normal()
        .text_color(tone)
        .child(content.into())
}

fn heading(key: &str) -> Div {
    div()
        .text_size(px(Theme::font_size() * 1.1))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text(key))
}

fn field(key: &str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(dim(text(key)))
        .child(control)
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(gap())
}

fn section() -> Div {
    div().flex().flex_col().gap(gap())
}

fn scroller(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .p(px(Theme::scaled(16.0)))
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(20.0)))
}

impl AccessReviewView {
    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && !matches!(self.work, Work::Idle) {
            self.cancel_collection(cx);
            cx.stop_propagation();
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let mut header = row()
            .px(px(Theme::scaled(12.0)))
            .py(gap())
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg());
        match &self.work {
            Work::Preparing => {
                header = header
                    .child(body(text("access_review.header.signing_in")))
                    .child(self.cancel_button(cx));
            }
            Work::Collecting(progress) => {
                let line = match progress {
                    Some(p) => format(
                        "access_review.header.collecting",
                        &[
                            ("done", p.done.to_string().as_str()),
                            ("total", p.total.to_string().as_str()),
                            ("server", p.server.as_str()),
                            ("database", p.database.as_deref().unwrap_or("")),
                        ],
                    ),
                    None => text("access_review.header.starting"),
                };
                header = header.child(body(line)).child(self.cancel_button(cx));
            }
            Work::Idle => match &self.review {
                Some(r) => {
                    let decided = current_decisions(r).len().to_string();
                    let total = r.items.len().to_string();
                    header = header
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(r.library_name()),
                        )
                        .child(dim(format(
                            "access_review.header.collected_at",
                            &[("time", r.finished_at_utc.as_str())],
                        )))
                        .child(dim(format(
                            "access_review.header.decided",
                            &[("decided", &decided), ("total", &total)],
                        )));
                    if r.is_incomplete() {
                        header = header.child(
                            Button::new("ar-incomplete")
                                .small()
                                .outline()
                                .text_color(Theme::warning())
                                .label(text("access_review.header.incomplete"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.page = Page::Evidence;
                                    cx.notify();
                                })),
                        );
                    }
                }
                None => header = header.child(body(text("access_review.header.none_open"))),
            },
        }
        header
    }

    fn cancel_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("ar-cancel")
            .small()
            .outline()
            .label(text("access_review.header.cancel"))
            .on_click(cx.listener(|this, _, _, cx| this.cancel_collection(cx)))
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> Div {
        let mut rail = div()
            .w(px(Theme::scaled(176.0)))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .p(gap())
            .border_r_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg());
        for (n, page) in Page::ALL.into_iter().enumerate() {
            let disabled = page != Page::Setup && self.review.is_none();
            let mut label = text(page.label_key());
            if page == Page::Changes
                && let Some(c) = &self.comparison
            {
                label = std::format!("{label} ({})", c.changes.len());
            }
            let button = Button::new(("ar-nav", n))
                .w_full()
                .label(label)
                .disabled(disabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.page = page;
                    cx.notify();
                }));
            rail = rail.child(if self.page == page {
                button.primary()
            } else {
                button.ghost()
            });
        }
        rail
    }

    fn render_setup(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().flex().flex_col().gap(px(Theme::scaled(6.0)));
        if self.profiles.is_empty() {
            list = list.child(dim(text("access_review.setup.no_connections")));
        }
        for p in &self.profiles {
            let id = p.id.0;
            list = list.child(
                row()
                    .child(
                        Checkbox::new(SharedString::from(std::format!("ar-connection-{id}")))
                            .checked(self.selected.contains(&id))
                            .label(p.name.clone())
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                if *checked {
                                    this.selected.insert(id);
                                } else {
                                    this.selected.remove(&id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(dim(std::format!(
                        "{} · {}",
                        p.database_type.display_name(),
                        server_address(p)
                    ))),
            );
        }
        let groups = match &self.groups {
            Some((file, groups)) => row()
                .child(dim(format(
                    "access_review.setup.groups_file_loaded",
                    &[
                        ("file", file.as_str()),
                        ("count", groups.len().to_string().as_str()),
                    ],
                )))
                .child(
                    Button::new("ar-groups-clear")
                        .small()
                        .outline()
                        .label(text("access_review.setup.groups_file_clear"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.groups = None;
                            cx.notify();
                        })),
                ),
            None => row().child(
                Button::new("ar-groups")
                    .small()
                    .outline()
                    .label(text("access_review.setup.groups_file_choose"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_groups(cx))),
            ),
        };
        let form = section()
            .max_w(px(Theme::scaled(640.0)))
            .child(heading("access_review.setup.new_heading"))
            .child(dim(text("access_review.setup.new_intro")))
            .child(field(
                "access_review.setup.name_label",
                Input::new(&self.name_input),
            ))
            .child(field("access_review.setup.connections_label", list))
            .child(field(
                "access_review.setup.databases_label",
                Input::new(&self.databases_input),
            ))
            .child(
                Checkbox::new("ar-system")
                    .checked(self.skip_system)
                    .label(text("access_review.setup.skip_system"))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.skip_system = *checked;
                        cx.notify();
                    })),
            )
            .child(field("access_review.setup.groups_file_label", groups))
            .child(
                row().child(
                    Button::new("ar-collect")
                        .primary()
                        .label(text("access_review.setup.collect"))
                        .disabled(!matches!(self.work, Work::Idle))
                        .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
                ),
            );

        let mut saved = section()
            .child(heading("access_review.setup.saved_heading"))
            .child(
                row().child(
                    Button::new("ar-open-file")
                        .small()
                        .outline()
                        .label(text("access_review.setup.open_file"))
                        .on_click(cx.listener(|this, _, _, cx| this.open_review_file(cx))),
                ),
            );
        if self.saved.is_empty() {
            saved = saved.child(dim(text("access_review.setup.saved_empty")));
        }
        if self.unreadable > 0 {
            let count = self.unreadable.to_string();
            saved = saved.child(toned(
                format("access_review.setup.saved_unreadable", &[("count", &count)]),
                Theme::warning(),
            ));
        }
        for s in &self.saved {
            let (open, delete) = (s.id.clone(), s.id.clone());
            let confirming = self.confirm_delete.as_ref() == Some(&s.id);
            let delete_button =
                Button::new(SharedString::from(std::format!("ar-delete-{}", s.id))).small();
            saved =
                saved.child(
                    row()
                        .child(
                            Button::new(SharedString::from(std::format!("ar-open-{}", s.id)))
                                .small()
                                .outline()
                                .label(text("access_review.setup.saved_open"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_saved(open.clone(), cx)
                                })),
                        )
                        .child(body(s.name.clone()))
                        .child(dim(format(
                            "access_review.setup.saved_details",
                            &[
                                ("time", s.finished_at_utc.as_str()),
                                ("servers", s.servers.join(", ").as_str()),
                                ("decided", s.decided.to_string().as_str()),
                                ("total", s.items.to_string().as_str()),
                            ],
                        )))
                        .child(
                            if confirming {
                                delete_button
                                    .danger()
                                    .label(text("access_review.setup.saved_delete_confirm"))
                            } else {
                                delete_button
                                    .outline()
                                    .label(text("access_review.setup.saved_delete"))
                            }
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.delete_saved(delete.clone(), cx),
                            )),
                        ),
                );
        }
        scroller("ar-setup")
            .child(form)
            .child(saved)
            .into_any_element()
    }

    fn render_access(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(review) = &self.review else {
            return div().into_any_element();
        };
        let mut filters = row().p(gap()).child(
            div()
                .w(px(Theme::scaled(260.0)))
                .child(Input::new(&self.search_input)),
        );
        for (n, filter) in AccessFilter::ALL.into_iter().enumerate() {
            let button = Button::new(("ar-filter", n))
                .small()
                .label(text(filter.label_key()))
                .disabled(filter == AccessFilter::New && self.comparison.is_none())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = filter;
                    this.rebuild_access_grid(cx);
                    cx.notify();
                }));
            filters = filters.child(if self.filter == filter {
                button.primary()
            } else {
                button.outline()
            });
        }
        let builtin = review
            .items
            .iter()
            .filter(|i| i.has_flag(AccountFlag::System))
            .count();
        if builtin > 0 {
            filters = filters.child(
                Checkbox::new("ar-builtin")
                    .checked(self.show_builtin)
                    .label(format(
                        "access_review.access.show_builtin",
                        &[("count", &builtin.to_string())],
                    ))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.show_builtin = *checked;
                        this.rebuild_access_grid(cx);
                        cx.notify();
                    })),
            );
        }
        let shown = self.visible.len().to_string();
        filters = filters.child(dim(format(
            "access_review.access.shown",
            &[
                ("shown", &shown),
                ("total", &review.items.len().to_string()),
            ],
        )));

        let keys = self.selected_keys(cx);
        let selected = keys.len().to_string();
        let mut decide = row()
            .p(gap())
            .border_t_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(body(format(
                "access_review.access.selected",
                &[("count", &selected)],
            )))
            .child(
                div()
                    .w(px(Theme::scaled(180.0)))
                    .child(Input::new(&self.reviewer_input)),
            )
            .child(
                div()
                    .w(px(Theme::scaled(280.0)))
                    .child(Input::new(&self.note_input)),
            );
        for (id, decision, key) in [
            (
                "ar-keep",
                Decision::Keep,
                "access_review.access.keep_button",
            ),
            (
                "ar-revoke",
                Decision::Revoke,
                "access_review.access.revoke_button",
            ),
            (
                "ar-follow",
                Decision::FollowUp,
                "access_review.access.follow_up_button",
            ),
        ] {
            decide = decide.child(
                Button::new(id)
                    .outline()
                    .label(text(key))
                    .disabled(keys.is_empty())
                    .on_click(cx.listener(move |this, _, _, cx| this.decide(decision, cx))),
            );
        }

        let grid: AnyElement = match &self.access_grid {
            Some(grid) => div().size_full().child(grid.clone()).into_any_element(),
            None => div()
                .p(px(Theme::scaled(16.0)))
                .child(dim(text("access_review.access.nothing_shown")))
                .into_any_element(),
        };
        let detail = (keys.len() == 1)
            .then(|| review.item(&keys[0]))
            .flatten()
            .map(|item| self.render_detail(review, item));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(filters)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(div().flex_1().min_w_0().min_h_0().child(grid))
                    .children(detail),
            )
            .child(decide)
            .into_any_element()
    }

    fn render_detail(&self, review: &AccessReview, item: &AccessItem) -> AnyElement {
        let mut pane = div()
            .id("ar-detail")
            .w(px(Theme::scaled(340.0)))
            .flex_none()
            .min_h_0()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(Theme::border())
            .p(px(Theme::scaled(12.0)))
            .flex()
            .flex_col()
            .gap(gap())
            .child(
                div()
                    .whitespace_normal()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(item.principal.clone()),
            )
            .child(body(right_text(item)));
        if let Some(source) = item
            .elevation_source
            .as_deref()
            .filter(|_| item.is_elevated())
        {
            pane = pane.child(toned(
                format("access_review.detail.elevated_by", &[("source", source)]),
                Theme::warning(),
            ));
        }
        let facts = &item.facts;
        let created = (facts.created.as_ref())
            .map(|time| format("access_review.detail.created", &[("time", time)]));
        let last_login = (facts.last_login.as_ref())
            .map(|time| format("access_review.detail.last_login", &[("time", time)]));
        let password_changed = (facts.password_changed.as_ref())
            .map(|time| format("access_review.detail.password_changed", &[("time", time)]));
        let expires = (facts.expires.as_ref())
            .map(|time| format("access_review.detail.expires", &[("time", time)]));
        for line in [created, last_login, password_changed, expires] {
            pane = pane.children(line.map(dim));
        }
        if item.has_flag(AccountFlag::DirectoryGroup)
            && let Some(group) = review.group(&item.server, &item.principal)
        {
            pane = pane.child(self.render_group(group));
        }
        let history: Vec<_> = review
            .decisions
            .iter()
            .rev()
            .filter(|d| d.items.contains(&item.key))
            .collect();
        if !history.is_empty() {
            pane = pane.child(heading("access_review.detail.history_heading"));
        }
        for d in history {
            pane = pane.child(body(format(
                "access_review.detail.history_line",
                &[
                    ("decision", text(decision_key(d.decision)).as_str()),
                    ("reviewer", d.reviewer.as_str()),
                    ("time", d.decided_at_utc.as_str()),
                ],
            )));
            if !d.note.is_empty() {
                pane = pane.child(dim(d.note.clone()));
            }
        }
        pane.into_any_element()
    }

    fn render_group(&self, group: &GroupExpansion) -> Div {
        let mut out = section().child(
            row()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(group.group.clone()),
                )
                .child(if group.status == GroupStatus::Expanded {
                    dim(group_label(group))
                } else {
                    toned(group_label(group), Theme::warning())
                }),
        );
        for note in &group.notes {
            out = out.child(dim(message(note.message())));
        }
        let total = group.people().count();
        for m in group.people().take(LIST_LIMIT) {
            let through = if m.path.len() > 1 {
                std::format!("{}  ({})", m.name, m.path.join(" > "))
            } else {
                m.name.clone()
            };
            out = out.child(body(through));
        }
        if total > LIST_LIMIT {
            let more = (total - LIST_LIMIT).to_string();
            out = out.child(dim(format(
                "access_review.people.more",
                &[("count", &more)],
            )));
        }
        out
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(review) = &self.review else {
            return div().into_any_element();
        };
        let mut top = section()
            .p(px(Theme::scaled(12.0)))
            .child(dim(text("access_review.changes.choose_intro")));
        let mut choices = row();
        let shown = review.library_id();
        for s in (self.saved.iter()).filter(|s| s.id != shown).take(12) {
            let id = s.id.clone();
            let active = self
                .baseline
                .as_ref()
                .is_some_and(|b| b.library_id() == s.id);
            let day = s.finished_at_utc.get(..10).unwrap_or("").to_string();
            let button = Button::new(SharedString::from(std::format!("ar-baseline-{}", s.id)))
                .small()
                .label(std::format!("{} · {day}", s.name))
                .on_click(cx.listener(move |this, _, _, cx| this.load_baseline(id.clone(), cx)));
            choices = choices.child(if active {
                button.primary()
            } else {
                button.outline()
            });
        }
        top = if self.saved.iter().any(|s| s.id != shown) {
            top.child(choices)
        } else {
            top.child(body(text("access_review.changes.no_earlier")))
        };
        let Some(c) = &self.comparison else {
            return top.into_any_element();
        };
        for note in &c.notes {
            top = top.child(toned(message(note.message()), Theme::warning()));
        }
        if !c.outstanding_revokes.is_empty() {
            let count = c.outstanding_revokes.len().to_string();
            top = top.child(toned(
                format("access_review.changes.outstanding", &[("count", &count)]),
                Theme::warning(),
            ));
            for item in c
                .outstanding_revokes
                .iter()
                .filter_map(|k| review.item(k))
                .take(5)
            {
                top = top.child(body(std::format!(
                    "{} · {} · {}",
                    item.principal,
                    right_text(item),
                    item.database.as_deref().unwrap_or(&item.server)
                )));
            }
        }
        if self.review.as_ref().is_some_and(|r| c.has_unconfirmed(r)) {
            top = top.child(dim(text("access_review.changes.unconfirmed_note")));
        }
        let unchanged = c.unchanged.to_string();
        top = top.child(dim(format(
            "access_review.changes.unchanged",
            &[("count", &unchanged)],
        )));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top)
            .child(match &self.changes_grid {
                Some(grid) => div().flex_1().min_h_0().child(grid.clone()),
                None => div().p(px(Theme::scaled(12.0))).child(body(
                    match self.review.as_ref().and_then(|r| c.no_changes_but(r)) {
                        Some(but) => message(but.message()),
                        None => text("access_review.changes.none"),
                    },
                )),
            })
            .into_any_element()
    }

    fn render_people(&self, cx: &App) -> AnyElement {
        let Some(review) = &self.review else {
            return div().into_any_element();
        };
        let person = self.person_input.read(cx).value().trim().to_string();
        let mut lookup = section()
            .child(heading("access_review.people.lookup_heading"))
            .child(
                div()
                    .max_w(px(Theme::scaled(420.0)))
                    .child(Input::new(&self.person_input)),
            );
        if !person.is_empty() {
            let (access, unread) = review.access_for_person(&person);
            if access.is_empty() {
                lookup = lookup.child(body(format(
                    "access_review.people.no_access",
                    &[("person", &person)],
                )));
            }
            if !unread.is_empty() {
                lookup = lookup.child(toned(
                    format(
                        "access_review.people.unread_groups",
                        &[("groups", &unread.join(", "))],
                    ),
                    Theme::warning(),
                ));
            }
            if review.is_incomplete() {
                lookup = lookup.child(toned(
                    text("access_review.people.incomplete"),
                    Theme::warning(),
                ));
            }
            let total = access.len();
            for a in access.iter().take(LIST_LIMIT) {
                let right = match &a.resource {
                    Some(r) => except(
                        &std::format!("{} · {r}{}", a.entitlement, a.columns_only_text()),
                        &a.except,
                    ),
                    None => except(&a.entitlement, &a.except),
                };
                lookup = lookup.child(row().child(body(right)).child(dim(std::format!(
                    "{} · {}",
                    a.database.as_deref().unwrap_or(&a.server),
                    a.via.join(" > ")
                ))));
            }
            if total > LIST_LIMIT {
                let more = (total - LIST_LIMIT).to_string();
                lookup = lookup.child(dim(format(
                    "access_review.people.more_access",
                    &[("count", &more)],
                )));
            }
        }
        let mut groups = section().child(heading("access_review.people.groups_heading"));
        if review.groups.is_empty() {
            groups = groups.child(dim(text("access_review.people.no_groups")));
        }
        for g in &review.groups {
            groups = groups.child(self.render_group(g));
        }
        scroller("ar-people")
            .child(lookup)
            .child(groups)
            .into_any_element()
    }

    fn render_evidence(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(review) = &self.review else {
            return div().into_any_element();
        };
        let export = section()
            .child(heading("access_review.evidence.export_heading"))
            .child(dim(text("access_review.evidence.export_intro")))
            .child(
                row()
                    .child(
                        Button::new("ar-evidence")
                            .primary()
                            .label(text("access_review.evidence.write"))
                            .on_click(cx.listener(|this, _, _, cx| this.write_evidence(cx))),
                    )
                    .child(
                        Button::new("ar-export-review")
                            .outline()
                            .label(text("access_review.evidence.export_review"))
                            .on_click(cx.listener(|this, _, _, cx| this.export_review(cx))),
                    ),
            )
            .child(dim(text("access_review.evidence.not_certification")));
        let sheet = section()
            .child(heading("access_review.evidence.sheet_heading"))
            .child(dim(text("access_review.evidence.sheet_intro")))
            .child(
                row()
                    .child(
                        Button::new("ar-sheet-export")
                            .outline()
                            .label(text("access_review.evidence.sheet_export"))
                            .on_click(cx.listener(|this, _, _, cx| this.export_sheet(cx))),
                    )
                    .child(
                        Button::new("ar-sheet-import")
                            .outline()
                            .label(text("access_review.evidence.sheet_import"))
                            .on_click(cx.listener(|this, _, _, cx| this.import_sheet(cx))),
                    ),
            );

        let sheet = match &self.sheet_questions {
            Some(asked) => sheet.child(self.render_sheet_questions(asked, cx)),
            None => sheet,
        };

        let mut gaps = section().child(heading("access_review.evidence.gaps_heading"));
        let mut any = false;
        for s in review
            .scopes
            .iter()
            .filter(|s| s.state != ScopeState::Complete)
        {
            any = true;
            let place = match &s.database {
                Some(db) => std::format!("{} / {db}", s.server),
                None => s.server.clone(),
            };
            let line = if s.state == ScopeState::Failed {
                format("access_review.evidence.scope_failed", &[("place", &place)])
            } else {
                format("access_review.evidence.scope_partial", &[("place", &place)])
            };
            gaps = gaps
                .child(toned(line, Theme::warning()))
                .children(s.reasons.iter().map(|r| dim(message(r.message()))));
        }
        let warnings = |level: WarningLevel| {
            review
                .warnings
                .iter()
                .filter(move |w| w.level == level)
                .map(warning_line)
        };
        for warning in warnings(WarningLevel::Incomplete) {
            any = true;
            gaps = gaps.child(warning);
        }
        let mut limits = review.all_gaps();
        limits.extend(self.comparison.iter().flat_map(|c| c.server_gaps()));
        if !any {
            let only_databases = review.groups.is_empty()
                || review
                    .groups
                    .iter()
                    .any(|g| g.status != GroupStatus::Expanded);
            gaps = gaps.child(body(text(if only_databases {
                "access_review.evidence.gaps_none_databases"
            } else {
                "access_review.evidence.gaps_none"
            })));
        }
        let limits = (!limits.is_empty()).then(|| self.render_limits(review, &limits, cx));
        let not_covered = section()
            .child(heading("access_review.evidence.not_covered_heading"))
            .children(warnings(WarningLevel::NotCovered))
            .children(self.render_built_in_rights(review, cx));
        let mut notes = warnings(WarningLevel::Information).peekable();
        let notes = notes.peek().is_some().then(|| {
            section()
                .child(heading("access_review.evidence.notes_heading"))
                .children(notes)
        });

        let mut script = section()
            .child(heading("access_review.evidence.revoke_heading"))
            .child(dim(text("access_review.evidence.revoke_intro")));
        script = match self.revoke_text() {
            Some(sql) => script
                .child(
                    row()
                        .child(
                            Button::new("ar-script-copy")
                                .outline()
                                .label(text("access_review.evidence.revoke_copy"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.copy_revoke_script(cx)),
                                ),
                        )
                        .child(
                            Button::new("ar-script-save")
                                .outline()
                                .label(text("access_review.evidence.revoke_save"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.save_revoke_script(cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .p(px(Theme::scaled(12.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(px(Theme::scaled(4.0)))
                        .bg(Theme::input_bg())
                        .font_family(Theme::editor_font_family())
                        .children(
                            sql.lines()
                                .take(LIST_LIMIT)
                                .map(|l| div().whitespace_normal().child(l.to_string())),
                        ),
                ),
            None => script.child(body(text("access_review.evidence.revoke_none"))),
        };
        let hash = section()
            .child(heading("access_review.evidence.hash_heading"))
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(review.content_sha256.clone()),
            )
            .child(dim(text("access_review.evidence.hash_note")));
        scroller("ar-evidence")
            .child(gaps)
            .children(limits)
            .child(not_covered)
            .child(export)
            .child(sheet)
            .child(script)
            .children(notes)
            .child(hash)
            .into_any_element()
    }

    /// Each kind of limit once, with where it applies, how to close it, and who accepted it.
    fn render_limits(&self, review: &AccessReview, gaps: &[Gap], cx: &mut Context<Self>) -> Div {
        let mut limits = section().child(heading("access_review.evidence.may_hide_heading"));
        if gaps.iter().any(|g| review.acceptance_of(g).is_none()) {
            limits = limits
                .child(dim(text("access_review.evidence.accept_intro")))
                .child(
                    row()
                        .child(
                            div()
                                .w(px(Theme::scaled(200.0)))
                                .child(Input::new(&self.reviewer_input)),
                        )
                        .child(
                            div()
                                .w(px(Theme::scaled(360.0)))
                                .child(Input::new(&self.accept_reason_input)),
                        ),
                );
        }
        for kind in GapKind::ALL {
            let of_kind: Vec<&Gap> = gaps.iter().filter(|g| g.kind == kind).collect();
            if of_kind.is_empty() {
                continue;
            }
            for (n, gap) in of_kind.iter().enumerate() {
                let place = gap.place();
                // Each unread group is accepted on its own, so each can be ticked.
                let tick = kind == GapKind::UnreadGroups && review.acceptance_of(gap).is_none();
                limits = if tick {
                    let id = SharedString::from(std::format!("ar-unread-group-{n}"));
                    limits.child(
                        Checkbox::new(id)
                            .checked(self.ticked_groups.contains(&place))
                            .label(place.clone())
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                if *checked {
                                    this.ticked_groups.insert(place.clone());
                                } else {
                                    this.ticked_groups.remove(&place);
                                }
                                cx.notify();
                            })),
                    )
                } else {
                    limits.child(toned(place, Theme::warning()))
                };
                limits = limits.child(body(notice_line(&gap.reasons)));
                if let Some(a) = review.acceptance_of(gap) {
                    let line = format(
                        "access_review.evidence.accepted",
                        &[
                            ("name", a.accepted_by.as_str()),
                            ("time", a.accepted_at_utc.as_str()),
                        ],
                    );
                    limits = limits.child(body(if a.reason.is_empty() {
                        line
                    } else {
                        std::format!("{line} · {}", a.reason)
                    }));
                }
            }
            limits = limits.child(dim(message(kind.way_out().message())));
            if of_kind.iter().any(|g| review.acceptance_of(g).is_none()) {
                limits = limits.child(
                    row().child(
                        Button::new(SharedString::from(std::format!(
                            "ar-accept-{}",
                            kind.code()
                        )))
                        .small()
                        .outline()
                        .label(text("access_review.evidence.accept"))
                        .on_click(cx.listener(move |this, _, _, cx| this.accept(kind, cx))),
                    ),
                );
            }
        }
        limits
    }

    /// Rights nobody granted by hand. Folded away: a comparison reports any that changed.
    fn render_built_in_rights(&self, review: &AccessReview, cx: &mut Context<Self>) -> Option<Div> {
        let total = review.built_in.len();
        if total == 0 {
            return None;
        }
        let mut list = section().child(
            Checkbox::new("ar-built-in-rights")
                .checked(self.show_built_in_rights)
                .label(format(
                    "access_review.evidence.built_in_rights",
                    &[("count", &total.to_string())],
                ))
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.show_built_in_rights = *checked;
                    cx.notify();
                })),
        );
        if self.show_built_in_rights {
            for b in review.built_in.iter().take(LIST_LIMIT) {
                list = list.child(dim(std::format!(
                    "{} · {} · {} {}",
                    b.database.as_deref().unwrap_or(&b.server),
                    b.principal,
                    b.entitlement,
                    b.resource.as_deref().unwrap_or("")
                )));
            }
            if total > LIST_LIMIT {
                list = list.child(dim(format(
                    "access_review.evidence.built_in_more",
                    &[("count", &(total - LIST_LIMIT).to_string())],
                )));
            }
        }
        Some(list)
    }

    fn render_sheet_questions(&self, asked: &SheetQuestions, cx: &mut Context<Self>) -> Div {
        let mut list = section().child(toned(
            text("access_review.evidence.sheet_questions"),
            Theme::warning(),
        ));
        let shown = |(reviewer, note): &(String, String)| {
            if note.is_empty() {
                reviewer.clone()
            } else {
                std::format!("{reviewer}: {note}")
            }
        };
        for q in asked.questions.iter().take(LIST_LIMIT) {
            list = list.child(body(format(
                "access_review.evidence.sheet_question",
                &[
                    ("account", q.principal.as_str()),
                    ("access", q.access.as_str()),
                    ("recorded", shown(&q.recorded).as_str()),
                    ("sheet", shown(&q.in_sheet).as_str()),
                ],
            )));
        }
        if asked.questions.len() > LIST_LIMIT {
            let more = (asked.questions.len() - LIST_LIMIT).to_string();
            list = list.child(dim(format(
                "access_review.people.more_access",
                &[("count", &more)],
            )));
        }
        list.child(
            row()
                .child(
                    Button::new("ar-sheet-keep")
                        .outline()
                        .label(text("access_review.evidence.sheet_questions_keep"))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.answer_sheet_questions(false, cx)),
                        ),
                )
                .child(
                    Button::new("ar-sheet-take")
                        .outline()
                        .label(text("access_review.evidence.sheet_questions_take"))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.answer_sheet_questions(true, cx)),
                        ),
                ),
        )
    }

    /// Stays until the reviews are written, whatever else happens in the tab.
    fn render_unsaved(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (names, error) = self.saves.failed()?;
        let line = format(
            "access_review.header.unsaved",
            &[
                ("reviews", names.join(", ").as_str()),
                ("error", error.as_str()),
            ],
        );
        Some(
            row()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(6.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(toned(line, Theme::warning()))
                .child(
                    Button::new("ar-save-retry")
                        .small()
                        .outline()
                        .label(text("access_review.header.retry"))
                        .on_click(cx.listener(|this, _, _, cx| this.write_waiting(cx))),
                ),
        )
    }
}

impl Render for AccessReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.empty_outdated_search(window, cx);
        if self.grid_language != crate::localization::chrome_revision() {
            // Cell text is translated when a grid is built.
            self.rebuild_access_grid(cx);
            self.rebuild_changes_grid(cx);
        }
        let page = match self.page {
            Page::Setup => self.render_setup(cx),
            Page::Access => self.render_access(cx),
            Page::Changes => self.render_changes(cx),
            Page::People => self.render_people(cx),
            Page::Evidence => self.render_evidence(cx),
        };
        let status = self.status.as_ref().map(|s| {
            div()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(6.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(toned(
                    message(&s.message),
                    if s.failed {
                        Theme::warning()
                    } else {
                        Theme::text()
                    },
                ))
        });
        div()
            .id("access-review")
            .key_context("AccessReview")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .font_family(Theme::font_family())
            // The size buttons, inputs and checkboxes use, so text beside them matches.
            .text_size(px(Theme::font_size() * 0.875))
            .line_height(px(Theme::line_height()))
            .child(self.render_header(cx))
            .children(self.render_unsaved(cx))
            .children(status)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_nav(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(page),
                    ),
            )
    }
}
