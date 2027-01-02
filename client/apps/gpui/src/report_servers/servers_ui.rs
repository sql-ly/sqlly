//! Saved report servers: the list, and the form to add or change one.

use gpui_component::input::{Textarea, TextareaState};
use sqlly_core::ConnectionEnvironment;
use sqlly_ssrs::profiles::SignIn;
use sqlly_ssrs::secret::Secret;

use super::*;
use crate::form_controls::labeled_row;
use crate::segmented::segmented_control;

pub(super) struct Editor {
    pub(super) profile: ServerProfile,
    new: bool,
    /// Asked once more before a server is removed.
    removing: bool,
    name: Entity<InputState>,
    url: Entity<InputState>,
    portal: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    replacements: Entity<TextareaState>,
}

/// One `old=new` pair per line. `Err` holds the first line that is not.
fn parse_replacements(text: &str) -> Result<Vec<(String, String)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.split_once('=')
                .map(|(from, to)| (from.trim().to_owned(), to.trim().to_owned()))
                .filter(|(from, to)| !from.is_empty() && !to.is_empty())
                .ok_or_else(|| line.to_owned())
        })
        .collect()
}

fn filled(input: &Entity<InputState>, cx: &App) -> Option<String> {
    let text = input.read(cx).value().trim().to_owned();
    (!text.is_empty()).then_some(text)
}

impl ReportServersView {
    pub(super) fn choose_ca_file(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.editor.as_ref().map(|e| e.name.entity_id()) else {
            return;
        };
        self.choose_path(
            false,
            t("report_servers.editor.ca_prompt"),
            cx,
            move |this, file, cx| {
                // Each opened server has fields of its own.
                if let Some(editor) = &mut this.editor
                    && editor.name.entity_id() == form
                {
                    editor.profile.ca_file = Some(file);
                    cx.notify();
                }
            },
        );
    }

    pub(super) fn edit_server(
        &mut self,
        profile: Option<ServerProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new = profile.is_none();
        let profile = profile.unwrap_or_default();
        let input =
            |value: &str, key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
                let value = value.to_owned();
                cx.new(|cx| {
                    let mut state = InputState::new(window, cx)
                        .placeholder(crate::localization::input_placeholder(window, cx, key));
                    state.set_value(value, window, cx);
                    state
                })
            };
        let replacements = profile
            .server_names
            .iter()
            .map(|(from, to)| format!("{from}={to}"))
            .collect::<Vec<_>>()
            .join("\n");
        let editor = Editor {
            name: input(
                &profile.name,
                "report_servers.editor.name_placeholder",
                window,
                cx,
            ),
            url: input(
                &profile.url,
                "report_servers.editor.url_placeholder",
                window,
                cx,
            ),
            portal: input(
                profile.portal_url.as_deref().unwrap_or_default(),
                "report_servers.editor.portal_placeholder",
                window,
                cx,
            ),
            user: input(
                &profile.user_name,
                "report_servers.editor.user_placeholder",
                window,
                cx,
            ),
            password: {
                let password = input(
                    "",
                    if new {
                        "report_servers.editor.password_placeholder"
                    } else {
                        "report_servers.editor.password_keep_placeholder"
                    },
                    window,
                    cx,
                );
                password.update(cx, |state, cx| state.set_masked(true, window, cx));
                password
            },
            replacements: cx.new(|cx| {
                let mut state = TextareaState::new(window, cx).auto_grow(2, 6).placeholder(
                    crate::localization::input_placeholder(
                        window,
                        cx,
                        "report_servers.editor.replacements_placeholder",
                    ),
                );
                state.set_value(replacements, window, cx);
                state
            }),
            profile,
            new,
            removing: false,
        };
        editor.name.update(cx, |state, cx| state.focus(window, cx));
        self.editor = Some(editor);
        self.notice = None;
        cx.notify();
    }

    fn save_server(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        let mut profile = editor.profile.clone();
        profile.name = filled(&editor.name, cx).unwrap_or_default();
        profile.url = filled(&editor.url, cx).unwrap_or_default();
        profile.portal_url = filled(&editor.portal, cx);
        profile.user_name = filled(&editor.user, cx).unwrap_or_default();
        match parse_replacements(&editor.replacements.read(cx).value()) {
            Ok(pairs) => profile.server_names = pairs,
            Err(line) => {
                self.notice = Some(Notice {
                    problem: true,
                    text: tf(
                        "report_servers.editor.replacement_error",
                        &[("line", line.as_str())],
                    ),
                });
                cx.notify();
                return;
            }
        }
        let password = editor.password.read(cx).value().to_string();
        let saved = self.saved.store.save(&profile).and_then(|()| {
            if password.is_empty() {
                Ok(())
            } else {
                self.saved
                    .secrets
                    .set(&profile.password_account(), &Secret::new(password))
            }
        });
        match saved {
            Ok(()) => {
                self.editor = None;
                self.reload_profiles();
                self.test(profile, cx);
            }
            Err(error) => self.fail(&error),
        }
        cx.notify();
    }

    fn test(&mut self, profile: ServerProfile, cx: &mut Context<Self>) {
        let label = tf(
            "report_servers.jobs.testing",
            &[("name", profile.name.as_str())],
        );
        let name = profile.name.clone();
        let saved = self.saved.clone();
        self.start(
            label,
            false,
            cx,
            move |_| work::test_server(profile, saved),
            move |this, result, _| match result {
                Ok(info) => {
                    let server = format!("{} {} {}", info.product, info.version, info.edition);
                    let mut text = tf(
                        "report_servers.notices.connected",
                        &[("name", name.as_str()), ("server", server.trim())],
                    );
                    if let Some(problem) = &info.rest_problem {
                        text.push(' ');
                        text.push_str(&tf(
                            "report_servers.notices.no_portal",
                            &[("detail", problem.as_str())],
                        ));
                    }
                    this.tell(text);
                }
                Err(error) => this.fail(&error),
            },
        );
    }

    fn remove_server(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        if !editor.removing {
            editor.removing = true;
            cx.notify();
            return;
        }
        let id = editor.profile.id.clone();
        match self.saved.store.remove(&id, self.saved.secrets.as_ref()) {
            Ok(()) => {
                self.editor = None;
                if self.place == Some(PlaceRef::Server(id)) {
                    self.place = None;
                    self.opened = None;
                }
                self.reload_profiles();
            }
            Err(error) => self.fail(&error),
        }
        cx.notify();
    }

    pub(super) fn render_servers(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = match &self.editor {
            Some(editor) => self.render_editor(editor, cx),
            None => self.render_server_list(cx),
        };
        div()
            .size_full()
            .overflow_y_scrollbar()
            .child(body)
            .into_any_element()
    }

    fn render_server_list(&self, cx: &mut Context<Self>) -> Div {
        let writing = self.job.as_ref().is_some_and(|j| j.writes);
        let add = Button::new("report-add-server")
            .small()
            .label(t("report_servers.servers.add_button"))
            .on_click(cx.listener(|this, _, window, cx| this.edit_server(None, window, cx)));
        if self.profiles.is_empty() {
            return page()
                .child(heading(t("report_servers.servers.empty_title")))
                .child(hint(t("report_servers.servers.empty_body")))
                .child(row().child(add.primary()));
        }
        let rows = self.profiles.iter().enumerate().map(|(ix, profile)| {
            let (open, test, edit) = (
                PlaceRef::Server(profile.id.clone()),
                profile.clone(),
                profile.clone(),
            );
            let warnings = profile.warnings();
            div()
                .flex()
                .flex_col()
                .gap(s(2.0))
                .py(s(8.0))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(10.0))
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(profile.name.clone()),
                        )
                        .when(profile.environment != ConnectionEnvironment::Unset, |d| {
                            d.child(crate::notebook::connection::environment_badge(
                                profile.environment,
                            ))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(Theme::text_dim())
                                .child(profile.url.clone()),
                        )
                        .child(
                            Button::new(("report-server-open", ix))
                                .small()
                                .outline()
                                .disabled(writing)
                                .label(t("report_servers.servers.open_button"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_place(open.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new(("report-server-test", ix))
                                .small()
                                .outline()
                                .disabled(writing)
                                .label(t("report_servers.servers.test_button"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.test(test.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new(("report-server-edit", ix))
                                .small()
                                .outline()
                                .label(t("report_servers.servers.edit_button"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_server(Some(edit.clone()), window, cx);
                                })),
                        ),
                )
                .children(
                    warnings
                        .into_iter()
                        .map(|w| div().text_color(Theme::warning()).child(say(&w))),
                )
        });
        page()
            .child(row().child(add.outline()))
            .child(div().flex().flex_col().children(rows))
    }

    fn render_editor(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let view = cx.entity();
        let sign_in = segmented_control(
            "report-sign-in",
            [
                (SignIn::Windows, t("report_servers.editor.sign_in_windows")),
                (SignIn::Basic, t("report_servers.editor.sign_in_basic")),
                (SignIn::Anonymous, t("report_servers.editor.sign_in_none")),
            ],
            editor.profile.sign_in,
            {
                let view = view.clone();
                move |sign_in, _, app| {
                    view.update(app, |this, cx| {
                        if let Some(editor) = &mut this.editor {
                            editor.profile.sign_in = sign_in;
                        }
                        cx.notify();
                    });
                }
            },
        );
        let environment = segmented_control(
            "report-environment",
            [
                ConnectionEnvironment::Unset,
                ConnectionEnvironment::Local,
                ConnectionEnvironment::Dev,
                ConnectionEnvironment::Test,
                ConnectionEnvironment::Staging,
                ConnectionEnvironment::Production,
            ]
            .map(|e| (e, crate::status_bar::localized_environment_label(e))),
            editor.profile.environment,
            move |environment, _, app| {
                view.update(app, |this, cx| {
                    if let Some(editor) = &mut this.editor {
                        editor.profile.environment = environment;
                    }
                    cx.notify();
                });
            },
        );
        let anonymous = editor.profile.sign_in == SignIn::Anonymous;
        let plain = filled(&editor.url, cx)
            .into_iter()
            .chain(filled(&editor.portal, cx))
            .any(|u| u.to_ascii_lowercase().starts_with("http://"));
        let ca_file = editor
            .profile
            .ca_file
            .as_ref()
            .map(|f| f.display().to_string());
        let change = |set: fn(&mut ServerProfile, bool)| {
            move |this: &mut Self, on: bool| {
                if let Some(editor) = &mut this.editor {
                    set(&mut editor.profile, on);
                }
            }
        };
        page()
            .max_w(s(760.0))
            .child(heading(if editor.new {
                t("report_servers.editor.new_title")
            } else {
                t("report_servers.editor.edit_title")
            }))
            .child(field(t("report_servers.editor.name_label"), &editor.name))
            .child(field(t("report_servers.editor.url_label"), &editor.url))
            .child(field(
                t("report_servers.editor.portal_label"),
                &editor.portal,
            ))
            .child(labeled_row(
                t("report_servers.editor.environment_label"),
                environment,
            ))
            .child(labeled_row(
                t("report_servers.editor.sign_in_label"),
                sign_in,
            ))
            .when(!anonymous, |d| {
                d.child(field(t("report_servers.editor.user_label"), &editor.user))
                    .child(field(
                        t("report_servers.editor.password_label"),
                        &editor.password,
                    ))
                    .child(hint(t("report_servers.editor.password_hint")))
            })
            .when(plain && !anonymous, |d| {
                d.child(toggle(
                    "report-allow-plain",
                    t("report_servers.editor.allow_plain_checkbox"),
                    editor.profile.allow_plain_auth,
                    false,
                    cx,
                    change(|p, on| p.allow_plain_auth = on),
                ))
            })
            .child(labeled_row(
                t("report_servers.editor.ca_label"),
                row()
                    .children(ca_file.map(|f| div().text_color(Theme::text_dim()).child(f)))
                    .child(
                        Button::new("report-ca-choose")
                            .small()
                            .outline()
                            .label(t("report_servers.editor.ca_choose_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.choose_ca_file(cx))),
                    )
                    .when(editor.profile.ca_file.is_some(), |d| {
                        d.child(
                            Button::new("report-ca-clear")
                                .small()
                                .outline()
                                .label(t("report_servers.editor.ca_clear_button"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        editor.profile.ca_file = None;
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            ))
            .child(toggle(
                "report-any-certificate",
                t("report_servers.editor.any_certificate_checkbox"),
                editor.profile.accept_any_certificate,
                false,
                cx,
                change(|p, on| p.accept_any_certificate = on),
            ))
            .child(labeled_row(
                t("report_servers.editor.replacements_label"),
                crate::form_controls::field(Textarea::new(&editor.replacements)).w(s(420.0)),
            ))
            .child(hint(t("report_servers.editor.replacements_hint")))
            .child(
                row()
                    .pt(s(8.0))
                    .child(
                        Button::new("report-server-save")
                            .small()
                            .primary()
                            .label(t("report_servers.editor.save_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.save_server(cx))),
                    )
                    .child(
                        Button::new("report-server-cancel")
                            .small()
                            .outline()
                            .label(t("report_servers.editor.cancel_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                cx.notify();
                            })),
                    )
                    .when(!editor.new, |d| {
                        d.child(
                            Button::new("report-server-remove")
                                .small()
                                .danger()
                                .label(if editor.removing {
                                    t("report_servers.editor.remove_confirm_button")
                                } else {
                                    t("report_servers.editor.remove_button")
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.remove_server(cx))),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::parse_replacements;

    #[test]
    fn server_name_pairs() {
        assert_eq!(
            parse_replacements(" db1 = db2 \n\nSQL\\A=SQL\\B"),
            Ok(vec![
                ("db1".into(), "db2".into()),
                ("SQL\\A".into(), "SQL\\B".into())
            ])
        );
        assert_eq!(parse_replacements("db1"), Err("db1".into()));
        assert_eq!(parse_replacements("db1="), Err("db1=".into()));
    }
}
