//! What the Lakehouse tab draws.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, Hsla, Render, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, Textarea};
use gpui_component::select::Select;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::DatabaseType;
use sqlly_services::lakehouse::extensions::HOST;

use super::{Lakehouse, Notice, chosen};
use crate::app::production_rules::is_production;
use crate::background_tasks::human_bytes;
use crate::localization::{self, text};
use crate::theme::Theme;
use crate::workbench::kit;

pub(super) fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

/// Which columns are hidden, or `all` that there are.
fn masked_text(columns: &[String], all: bool) -> String {
    if all {
        return text("workbench.lakehouse.all_masked");
    }
    localization::format(
        "workbench.lakehouse.masked_columns",
        &[("columns", columns.join(", "))],
    )
}

pub(super) fn dim(words: String) -> Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(words)
}

pub(super) fn labelled(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(dim(label))
        .child(control)
}

fn section(title: String) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(8.0)))
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
}

fn line(words: String, tint: Hsla) -> Div {
    div().text_color(tint).child(words)
}

impl Lakehouse {
    fn status_view(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        if let Some(why) = &self.state_error {
            out.push(
                line(
                    localization::format(
                        "workbench.lakehouse.state_unreadable",
                        &[("error", why.as_str())],
                    ),
                    Theme::error(),
                )
                .into_any_element(),
            );
        }
        if let Some(why) = &self.open_error {
            out.push(
                row()
                    .child(line(why.clone(), Theme::error()))
                    .child(
                        Button::new("lake-open-again")
                            .small()
                            .outline()
                            .label(text("workbench.lakehouse.try_again_button"))
                            .on_click(cx.listener(|this, _, window, cx| this.open(window, cx))),
                    )
                    .into_any_element(),
            );
        }
        if crate::distribution::is_app_store() {
            out.push(dim(text("workbench.lakehouse.edition_local_only")).into_any_element());
        }
        if let Some(busy) = &self.busy {
            out.push(
                row()
                    .child(dim(busy.label.clone()))
                    .child(
                        Button::new("lake-stop")
                            .small()
                            .outline()
                            .disabled(busy.cancel.is_cancelled())
                            .label(text("workbench.lakehouse.stop_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                    )
                    .into_any_element(),
            );
        }
        match &self.notice {
            Some(Notice::Done(words)) => {
                out.push(line(words.clone(), Theme::success()).into_any_element());
            }
            Some(Notice::Failed(words)) => {
                out.push(line(words.clone(), Theme::error()).into_any_element());
            }
            None => {}
        }
        out
    }

    /// The question before any code is fetched.
    fn consent_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let consent = self.consent.as_ref()?;
        let session = self.session.as_ref()?;
        let store = session.extensions();
        let names: Vec<&str> = consent.extensions.iter().map(|e| e.name()).collect();
        let busy = self.busy.is_some();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(8.0)))
                .p(px(Theme::scaled(10.0)))
                .rounded(px(Theme::scaled(6.0)))
                .border_1()
                .border_color(Theme::warning())
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(text("workbench.lakehouse.consent_title")),
                )
                .child(localization::format(
                    "workbench.lakehouse.consent_body",
                    &[
                        ("names", names.join(", ")),
                        ("host", HOST.to_string()),
                        ("version", store.build().version.clone()),
                        ("platform", store.build().platform.clone()),
                    ],
                ))
                .child(dim(localization::format(
                    "workbench.lakehouse.consent_folder",
                    &[("folder", store.folder().display())],
                )))
                .child(
                    row()
                        .child(
                            Button::new("lake-download")
                                .small()
                                .primary()
                                .disabled(busy)
                                .label(text("workbench.lakehouse.download_button"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.download(window, cx)),
                                ),
                        )
                        .child(
                            Button::new("lake-extension-files")
                                .small()
                                .outline()
                                .disabled(busy)
                                .label(text("workbench.lakehouse.use_files_button"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.extension_files(window, cx);
                                })),
                        )
                        .child(
                            Button::new("lake-not-now")
                                .small()
                                .outline()
                                .disabled(busy)
                                .label(text("workbench.lakehouse.not_now_button"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.consent = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn sources_view(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some() || self.session.is_none();
        let mut view = section(text("workbench.lakehouse.sources_title"));
        if self.state.sources.is_empty() && self.form.is_none() {
            view = view.child(dim(text("workbench.lakehouse.sources_empty")));
        }
        for (at, source) in self.state.sources.iter().enumerate() {
            let (shown, removed) = (source.name.clone(), source.name.clone());
            view = view.child(
                row()
                    .child(source.name.clone())
                    .child(dim(source.format.name().to_string()))
                    .child(dim(source.location.uri()))
                    .children(self.tables.get(&source.id).map(|table| {
                        div()
                            .w(px(Theme::scaled(240.0)))
                            .child(Input::new(table).small())
                    }))
                    .child(
                        Button::new(("lake-source-preview", at))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.preview_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.preview(shown.clone(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("lake-source-remove", at))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.remove_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove(removed.clone(), window, cx);
                            })),
                    ),
            );
        }
        if self.form.is_some() {
            view.children(self.form_view(cx))
        } else {
            view.child(
                row().child(
                    Button::new("lake-add")
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(text("workbench.lakehouse.add_source_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_form(window, cx))),
                ),
            )
        }
    }

    fn extracts_view(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some() || self.session.is_none();
        let mut view = section(text("workbench.lakehouse.extracts_title"))
            .child(dim(text("workbench.lakehouse.extracts_note")));
        for (at, extract) in self.state.extracts.iter().enumerate() {
            let (shown, again, removed) = (
                extract.name.clone(),
                extract.name.clone(),
                extract.name.clone(),
            );
            let mut facts = localization::format(
                "workbench.lakehouse.extract_facts",
                &[
                    ("rows", localization::count(extract.rows)),
                    ("connection", extract.connection.clone()),
                ],
            );
            if extract.limited {
                facts.push(' ');
                facts.push_str(&text("workbench.lakehouse.extract_limited"));
            }
            view = view.child(
                row()
                    .child(extract.name.clone())
                    .child(dim(facts))
                    .when(!extract.masked.is_empty(), |line| {
                        line.child(dim(masked_text(
                            &extract.masked,
                            extract.engine.is_document_store(),
                        )))
                    })
                    .child(
                        Button::new(("lake-extract-preview", at))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.preview_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.preview(shown.clone(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("lake-extract-refresh", at))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.pull_again_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.refresh(&again, window, cx);
                            })),
                    )
                    .child(
                        Button::new(("lake-extract-remove", at))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.remove_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove(removed.clone(), window, cx);
                            })),
                    ),
            );
        }
        if self.connections.is_empty() {
            return view.child(dim(text("workbench.lakehouse.no_connections")));
        }
        let from = chosen(&self.pull_from, &self.connections, cx);
        let bigquery = from
            .as_ref()
            .is_some_and(|profile| profile.database_type == DatabaseType::BigQuery);
        let production = from.as_ref().is_some_and(is_production);
        view.child(labelled(
            text("workbench.lakehouse.pull_from_label"),
            Select::new(&self.pull_from).w_full(),
        ))
        .child(labelled(
            text("workbench.lakehouse.pull_sql_label"),
            Textarea::new(&self.pull_sql).font_family(Theme::editor_font_family()),
        ))
        .child(
            row()
                .child(labelled(
                    text("workbench.lakehouse.pull_name_label"),
                    Input::new(&self.pull_name),
                ))
                .child(labelled(
                    text("workbench.lakehouse.pull_rows_label"),
                    Input::new(&self.pull_rows),
                )),
        )
        .child(dim(text("workbench.lakehouse.pull_cost_note")))
        .when(production, |view| {
            view.child(
                div()
                    .text_color(Theme::warning())
                    .child(text("workbench.lakehouse.pull_production")),
            )
        })
        .child(
            row()
                .child(
                    Button::new("lake-pull")
                        .small()
                        .primary()
                        .disabled(busy)
                        .label(text("workbench.lakehouse.pull_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.pull(window, cx))),
                )
                .when(bigquery, |line| {
                    line.child(
                        Button::new("lake-estimate")
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.estimate_button"))
                            .on_click(cx.listener(|this, _, window, cx| this.estimate(window, cx))),
                    )
                }),
        )
    }

    fn sql_view(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some() || self.session.is_none();
        section(text("workbench.lakehouse.sql_title"))
            .child(Textarea::new(&self.sql).font_family(Theme::editor_font_family()))
            .child(
                row().child(
                    Button::new("lake-run")
                        .small()
                        .primary()
                        .disabled(busy)
                        .label(text("workbench.lakehouse.run_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                ),
            )
            .children(self.result_view())
    }

    fn result_view(&self) -> Option<Div> {
        let result = self.result.as_ref()?;
        let mut facts = localization::format(
            "workbench.lakehouse.rows_shown",
            &[("rows", localization::count(result.rows))],
        );
        if result.truncated {
            facts.push(' ');
            facts.push_str(&text("workbench.lakehouse.rows_cut"));
        }
        facts.push(' ');
        facts.push_str(&match result.bytes_read {
            // Some file systems do not report to DuckDB, so zero says nothing.
            None | Some(0) => text("workbench.lakehouse.bytes_unknown"),
            Some(bytes) => localization::format(
                "workbench.lakehouse.bytes_read",
                &[("size", human_bytes(bytes))],
            ),
        });
        Some(
            section(result.title.clone())
                .child(dim(facts))
                .when(!result.masked.is_empty(), |view| {
                    let all = result.masked.len() >= result.columns;
                    view.child(dim(masked_text(&result.masked, all)))
                })
                .children(
                    result
                        .grid
                        .clone()
                        .map(|grid| div().h(px(Theme::scaled(320.0))).child(grid)),
                ),
        )
    }

    fn translate_view(&self, cx: &mut Context<Self>) -> Div {
        let view = section(text("workbench.lakehouse.translate_title"))
            .child(dim(text("workbench.lakehouse.translate_note")));
        if self.warehouses.is_empty() {
            return view.child(dim(text("workbench.lakehouse.no_warehouses")));
        }
        let view = view.child(Select::new(&self.translate_to).w_full()).child(
            row().child(
                Button::new("lake-translate")
                    .small()
                    .primary()
                    .label(text("workbench.lakehouse.translate_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.translate(cx))),
            ),
        );
        let Some(done) = &self.translated else {
            return view;
        };
        let missing = &done.translation.untranslated;
        let mut view = view.child(if missing.is_empty() {
            line(
                localization::format(
                    "workbench.lakehouse.translated_all",
                    &[("target", done.target.name())],
                ),
                Theme::success(),
            )
        } else {
            line(
                localization::format(
                    "workbench.lakehouse.translated_partly",
                    &[
                        ("parts", localization::count(missing.len())),
                        ("target", done.target.name().to_string()),
                    ],
                ),
                Theme::warning(),
            )
        });
        for item in missing {
            view = view.child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .font_family(Theme::editor_font_family())
                            .child(item.construct.clone()),
                    )
                    .child(dim(localization::message(&item.why))),
            );
        }
        if !done.translation.review.is_empty() {
            view = view.child(text("workbench.lakehouse.review_title"));
            for note in &done.translation.review {
                view = view.child(dim(localization::message(note)));
            }
        }
        view.child(
            row().child(
                Button::new("lake-open-query")
                    .small()
                    .outline()
                    .label(localization::format(
                        "workbench.lakehouse.open_query_button",
                        &[("connection", done.profile.name.as_str())],
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.open_translated(cx))),
            ),
        )
    }

    fn storage_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        self.session.as_ref()?;
        Some(
            row()
                .child(dim(localization::format(
                    "workbench.lakehouse.disk_usage",
                    &[("size", human_bytes(self.disk_bytes))],
                )))
                .when(!crate::distribution::is_app_store(), |line| {
                    line.child(
                        Button::new("lake-remove-extensions")
                            .small()
                            .ghost()
                            .disabled(self.busy.is_some())
                            .label(text("workbench.lakehouse.remove_extensions_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.remove_extensions(cx))),
                    )
                }),
        )
    }
}

impl Render for Lakehouse {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        kit::page(
            "lakehouse",
            text("workbench.lakehouse.tab_title"),
            text("workbench.lakehouse.summary"),
        )
        .children(self.status_view(cx))
        .children(self.consent_view(cx))
        .child(self.sources_view(cx))
        .child(self.extracts_view(cx))
        .child(self.sql_view(cx))
        .child(self.translate_view(cx))
        .children(self.storage_view(cx))
    }
}
