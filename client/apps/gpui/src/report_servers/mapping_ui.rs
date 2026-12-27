//! How data sources change on their way to one server: another connection
//! string, and the login a report server never gives back.

use gpui::uniform_list;
use sqlly_ssrs::model::{DataSourceDefinition, ItemKind, path_key};
use sqlly_ssrs::plan::SourceKey;
use sqlly_ssrs::profiles::SavedMapping;
use sqlly_ssrs::report::Inventory;
use sqlly_ssrs::secret::Secret;

use super::*;

pub(super) struct MappingEditor {
    server: String,
    sources: Vec<(SourceKey, DataSourceDefinition)>,
    picked: Option<usize>,
    /// Fields still show another data source.
    stale: bool,
    connect_string: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    windows: bool,
    /// The plan on show was made before a change here.
    changed: bool,
}

/// Shared data sources, then the ones inside reports.
fn data_sources(inventory: &Inventory) -> Vec<(SourceKey, DataSourceDefinition)> {
    let shared = inventory
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::DataSource)
        .map(|i| {
            let definition = inventory
                .data_sources
                .get(&path_key(&i.path))
                .cloned()
                .unwrap_or_default();
            (SourceKey::shared(&i.path), definition)
        });
    let embedded = inventory.entries.iter().flat_map(|e| {
        e.sources
            .iter()
            .filter(|s| s.shared_path.is_none() && !s.broken)
            .filter_map(|s| Some((SourceKey::embedded(&e.path, &s.name), s.definition.clone()?)))
    });
    shared.chain(embedded).collect()
}

fn same_key(a: &SourceKey, b: &SourceKey) -> bool {
    a.to_string().to_lowercase() == b.to_string().to_lowercase()
}

impl ReportServersView {
    pub(super) fn edit_mapping(
        &mut self,
        server: &str,
        key: Option<SourceKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(opened) = &self.opened else { return };
        let sources = data_sources(&opened.inventory);
        let picked = key
            .and_then(|key| sources.iter().position(|(k, _)| same_key(k, &key)))
            .or((!sources.is_empty()).then_some(0));
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let password = input("report_servers.mapping.password_placeholder", window, cx);
        password.update(cx, |state, cx| state.set_masked(true, window, cx));
        self.mapping = Some(MappingEditor {
            server: server.to_owned(),
            sources,
            picked,
            stale: true,
            connect_string: input("report_servers.mapping.connection_placeholder", window, cx),
            user: input("report_servers.mapping.user_placeholder", window, cx),
            password,
            windows: false,
            changed: false,
        });
        self.notice = None;
        cx.notify();
    }

    fn fill_mapping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.mapping.as_mut().filter(|e| e.stale) else {
            return;
        };
        editor.stale = false;
        let Some((key, definition)) = editor.picked.and_then(|at| editor.sources.get(at)) else {
            return;
        };
        let saved = self
            .profiles
            .iter()
            .find(|p| p.id == editor.server)
            .and_then(|p| p.mappings.iter().find(|m| same_key(&m.key, key)));
        let connect_string = saved
            .and_then(|m| m.connect_string.clone())
            .unwrap_or_default();
        let user = saved
            .and_then(|m| m.user_name.clone())
            .or_else(|| {
                definition
                    .user_name
                    .clone()
                    .filter(|_| definition.needs_password())
            })
            .unwrap_or_default();
        editor.windows = saved.map_or(definition.windows_credentials, |m| m.windows);
        for (input, value) in [
            (&editor.connect_string, connect_string),
            (&editor.user, user),
            (&editor.password, String::new()),
        ] {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn save_mapping(&mut self, clear: bool, cx: &mut Context<Self>) {
        let Some(editor) = &self.mapping else { return };
        let Some((key, _)) = editor.picked.and_then(|at| editor.sources.get(at)) else {
            return;
        };
        let read = |input: &Entity<InputState>| {
            let text = input.read(cx).value().trim().to_owned();
            (!text.is_empty()).then_some(text)
        };
        let (key, windows) = (key.clone(), editor.windows);
        let connect_string = read(&editor.connect_string);
        let password = editor.password.read(cx).value().to_string();
        let user = read(&editor.user);
        let secrets = self.saved.secrets.clone();
        let result = self
            .saved
            .store
            .find(&editor.server)
            .and_then(|mut profile| {
                let account = profile.mapping_account(&key);
                let known = secrets.get(&account)?.is_some();
                // An account name without a password changes nothing, so it is
                // only kept with one.
                let user = user.filter(|_| !clear && (known || !password.is_empty()));
                profile.mappings.retain(|m| !same_key(&m.key, &key));
                if user.is_none() {
                    secrets.delete(&account)?;
                } else if !password.is_empty() {
                    secrets.set(&account, &Secret::new(password.clone()))?;
                }
                let connect_string = connect_string.filter(|_| !clear);
                if user.is_some() || connect_string.is_some() {
                    profile.mappings.push(SavedMapping {
                        key,
                        connect_string,
                        user_name: user,
                        windows,
                    });
                }
                self.saved.store.save(&profile)
            });
        match result {
            Ok(()) => {
                self.reload_profiles();
                self.tell(if clear {
                    t("report_servers.mapping.cleared")
                } else {
                    t("report_servers.mapping.saved")
                });
                if let Some(editor) = &mut self.mapping {
                    editor.stale = true;
                    editor.changed = true;
                }
            }
            Err(error) => self.fail(&error),
        }
        cx.notify();
    }

    fn close_mapping(&mut self, cx: &mut Context<Self>) {
        let changed = self.mapping.take().is_some_and(|e| e.changed);
        // The plan on show no longer says what would be written.
        if changed && let Transfer::Review(prepared) = &self.transfer {
            if prepared.is_retry {
                self.finish_run(prepared.record.clone(), cx);
            } else {
                self.make_plan(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn render_mapping(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.fill_mapping(window, cx);
        let Some(editor) = &self.mapping else {
            return div().into_any_element();
        };
        let Some(profile) = self.profile(&editor.server) else {
            return div().into_any_element();
        };
        let list = uniform_list(
            "report-mapping-sources",
            editor.sources.len(),
            cx.processor(|this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                let Some(editor) = &this.mapping else {
                    return Vec::new();
                };
                let mappings = this
                    .profile(&editor.server)
                    .map(|p| p.mappings.as_slice())
                    .unwrap_or_default();
                range
                    .filter_map(|ix| editor.sources.get(ix).map(|source| (ix, source)))
                    .map(|(ix, (key, definition))| {
                        let active = editor.picked == Some(ix);
                        let mapping = mappings.iter().find(|m| same_key(&m.key, key));
                        let state = match mapping {
                            Some(m) if m.user_name.is_some() || !definition.needs_password() => {
                                t("report_servers.mapping.state_set")
                            }
                            _ if definition.needs_password() => {
                                t("report_servers.mapping.state_needs_login")
                            }
                            _ => String::new(),
                        };
                        div()
                            .id(("report-mapping-source", ix))
                            .h(px(Theme::row_height()))
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(8.0))
                            .px(s(8.0))
                            .cursor_pointer()
                            .whitespace_nowrap()
                            .text_color(Theme::selection_fg(active, Theme::text()))
                            .map(|d| {
                                if active {
                                    d.bg(Theme::selection_fill())
                                } else {
                                    d.hover(|st| st.bg(Theme::row_hover()))
                                }
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(editor) = &mut this.mapping {
                                    editor.picked = Some(ix);
                                    editor.stale = true;
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(key.to_string()),
                            )
                            .child(div().flex_none().child(state))
                    })
                    .collect()
            }),
        )
        .h(px(Theme::row_height()
            * editor.sources.len().clamp(1, 8) as f32
            + 2.0))
        .border_1()
        .border_color(Theme::border())
        .rounded(s(4.0));
        let picked = editor.picked.and_then(|at| editor.sources.get(at));
        let form = picked.map(|(_, definition)| {
            let now = sqlly_ssrs::rdl::redact_connect_string(&definition.connect_string).0;
            div()
                .flex()
                .flex_col()
                .gap(s(6.0))
                .child(hint(tf(
                    "report_servers.mapping.connection_now",
                    &[("connection", now.as_str())],
                )))
                .child(field(
                    t("report_servers.mapping.connection_label"),
                    &editor.connect_string,
                ))
                .child(field(t("report_servers.mapping.user_label"), &editor.user))
                .child(field(
                    t("report_servers.mapping.password_label"),
                    &editor.password,
                ))
                .child(toggle(
                    "report-mapping-windows",
                    t("report_servers.mapping.windows_checkbox"),
                    editor.windows,
                    false,
                    cx,
                    |this, on| {
                        if let Some(editor) = &mut this.mapping {
                            editor.windows = on;
                        }
                    },
                ))
                .child(
                    row()
                        .child(
                            Button::new("report-mapping-save")
                                .small()
                                .primary()
                                .label(t("report_servers.mapping.save_button"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_mapping(false, cx);
                                })),
                        )
                        .child(
                            Button::new("report-mapping-clear")
                                .small()
                                .outline()
                                .label(t("report_servers.mapping.clear_button"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_mapping(true, cx);
                                })),
                        ),
                )
        });
        div()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                page()
                    .child(
                        row()
                            .child(
                                Button::new("report-mapping-back")
                                    .small()
                                    .outline()
                                    .label(t("report_servers.mapping.back_button"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_mapping(cx);
                                    })),
                            )
                            .child(heading(tf(
                                "report_servers.mapping.title",
                                &[("name", profile.name.as_str())],
                            ))),
                    )
                    .child(hint(t("report_servers.mapping.intro")))
                    .when(editor.sources.is_empty(), |d| {
                        d.child(hint(t("report_servers.mapping.none")))
                    })
                    .when(!editor.sources.is_empty(), |d| d.child(list))
                    .children(form),
            )
            .into_any_element()
    }
}
