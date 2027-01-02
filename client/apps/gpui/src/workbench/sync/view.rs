//! How the Verified Sync surface looks.

use gpui::prelude::*;
use gpui::{Context, Div, Hsla, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, Textarea};
use gpui_component::select::Select;
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_core::DisplayMessage;
use sqlly_services::sync_job::guard::Light;
use sqlly_services::sync_job::lock::{FILE_LOCKED, TABLES_LOCKED};
use sqlly_services::sync_job::plan::{Commit, Mask, Mode};
use sqlly_services::sync_job::receipt::{Judged, State};
use sqlly_services::sync_job::resolve::OTHERS_CHANGES;
use sqlly_services::sync_job::run::Phase;

use super::{Busy, Grid, SyncView};
use crate::localization::{count, format, message, text};
use crate::migration_check::{form_row, heading, small};
use crate::theme::Theme;
use crate::workbench::kit;

/// Tables drawn at once; the filter reaches the others.
const TABLES_SHOWN: usize = 200;
const NOTES_SHOWN: usize = 100;

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(8.0)))
}

fn tinted(line: String, color: Hsla) -> Div {
    div().text_color(color).child(line)
}

fn framed(grid: &Grid, height: f32) -> Div {
    div()
        .h(px(Theme::scaled(height)))
        .border_1()
        .border_color(Theme::border())
        .child(grid.clone())
}

fn mode_text(mode: Mode) -> String {
    match mode {
        Mode::Merge => text("workbench.sync.mode_merge"),
        Mode::Mirror => text("workbench.sync.mode_mirror"),
        Mode::Replace => text("workbench.sync.mode_replace"),
    }
}

/// How a column travels, as one of the buttons next to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Travels {
    Copied,
    Emptied,
    Hashed,
    LeftOut,
}

impl Travels {
    const ALL: [Self; 4] = [Self::Copied, Self::Emptied, Self::Hashed, Self::LeftOut];

    fn label(self) -> String {
        match self {
            Self::Copied => text("workbench.sync.column_copy"),
            Self::Emptied => text("workbench.sync.column_empty"),
            Self::Hashed => text("workbench.sync.column_hash"),
            Self::LeftOut => text("workbench.sync.column_leave_out"),
        }
    }
}

impl Render for SyncView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.fill_controls(window, cx);
        kit::page(
            "workbench-sync",
            text("workbench.sync.tab_title"),
            text("workbench.sync.summary"),
        )
        .child(self.render_choose(cx))
        .children(
            self.errors
                .iter()
                .map(|e| tinted(e.clone(), Theme::error())),
        )
        .children(self.notice.clone().map(|n| tinted(n, Theme::success())))
        .children(self.render_busy(cx))
        .children(self.render_receipt(cx))
        .children(self.found.is_some().then(|| self.render_tables(cx)))
        .children(self.render_notes())
        .when(self.is_moved(), |d| {
            d.child(
                row().child(
                    Button::new("sync-use-these")
                        .label(text("workbench.sync.use_these"))
                        .disabled(self.busy.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.use_these(cx))),
                ),
            )
        })
        .children(self.render_actions(cx))
        .children(self.render_preview(cx))
    }
}

impl SyncView {
    fn render_choose(&self, cx: &mut Context<Self>) -> Div {
        let idle = self.busy.is_none();
        let side = |title: &str, end: usize| {
            let pick = &self.picks[end];
            column()
                .flex_1()
                .min_w(px(Theme::scaled(320.0)))
                .child(heading(text(title)))
                .child(form_row(
                    text("results.migration_check.connection_label"),
                    Select::new(&pick.profile_select).w_full().disabled(!idle),
                ))
                .child(form_row(
                    text("results.migration_check.database_label"),
                    Select::new(&pick.database_select)
                        .w_full()
                        .disabled(!idle || pick.databases.is_empty()),
                ))
        };
        let guard = self.guard().map(|guard| {
            let color = match guard.light {
                Light::Green => Theme::success(),
                Light::Unmarked => Theme::warning(),
                Light::Red => Theme::error(),
            };
            row()
                .child(div().size(px(Theme::scaled(10.0))).rounded_full().bg(color))
                .child(tinted(message(guard.why), color))
        });
        column()
            .child(
                row()
                    .items_start()
                    .child(side("workbench.sync.source_title", 0))
                    .child(side("workbench.sync.target_title", 1)),
            )
            .children(guard)
            .child(
                Checkbox::new("sync-from-query")
                    .label(text("workbench.sync.from_query"))
                    .checked(self.from_query)
                    .disabled(!idle)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.from_query = *on;
                        this.forget(cx);
                    })),
            )
            .when(self.from_query, |d| {
                d.child(
                    div()
                        .h(px(Theme::scaled(110.0)))
                        .child(Textarea::new(&self.query).disabled(!idle).h_full()),
                )
                .child(form_row(
                    text("workbench.sync.into_label"),
                    Input::new(&self.into).disabled(!idle),
                ))
            })
            .child(
                row()
                    .child(
                        Button::new("sync-compare")
                            .primary()
                            .label(text("workbench.sync.compare"))
                            .disabled(!idle)
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                    .child(
                        Button::new("sync-open")
                            .label(text("workbench.sync.open_file"))
                            .disabled(!idle)
                            .on_click(cx.listener(|this, _, _, cx| this.open_file(cx))),
                    )
                    .child(small(text("workbench.sync.profile_label")))
                    .child(
                        div()
                            .w(px(Theme::scaled(240.0)))
                            .child(Select::new(&self.saved).w_full().disabled(!idle)),
                    )
                    .children(self.saved.read(cx).selected_value().cloned().map(|name| {
                        Button::new("sync-delete-profile")
                            .label(text("workbench.sync.delete_profile"))
                            .disabled(!idle)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_profile(&name, cx);
                            }))
                    })),
            )
    }

    fn render_busy(&self, cx: &mut Context<Self>) -> Option<Div> {
        let busy = self.busy?;
        let what = match self.step.as_ref().map(|step| step.phase) {
            Some(Phase::Locking) => text("workbench.sync.phase_locking"),
            Some(Phase::Reading) => text("workbench.sync.phase_reading"),
            Some(Phase::Writing) => text("workbench.sync.phase_writing"),
            Some(Phase::Removing) => text("workbench.sync.phase_removing"),
            Some(Phase::Saving) => text("workbench.sync.phase_saving"),
            Some(Phase::Proving) => text("workbench.sync.phase_proving"),
            None => match busy {
                Busy::Checking => text("workbench.sync.phase_proving"),
                Busy::Comparing | Busy::Previewing | Busy::Syncing => {
                    text("workbench.sync.phase_reading")
                }
            },
        };
        let place = self.step.as_ref().filter(|step| !step.table.is_empty());
        Some(
            row()
                .child(what)
                .children(place.map(|step| {
                    small(format(
                        "workbench.sync.progress",
                        &[
                            ("table_name", step.table.clone()),
                            ("row_count", count(step.rows)),
                        ],
                    ))
                }))
                .child(
                    Button::new("sync-stop")
                        .small()
                        .label(text("workbench.sync.stop"))
                        .disabled(self.stop.is_cancelled())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stop.cancel();
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_tables(&self, cx: &mut Context<Self>) -> Div {
        let idle = self.busy.is_none();
        let filter = self.filter.read(cx).value().trim().to_lowercase();
        let fits: Vec<usize> = (0..self.offered.len())
            .filter(|at| {
                let table = &self.offered[*at];
                filter.is_empty()
                    || table.source.to_string().to_lowercase().contains(&filter)
                    || table.target.to_string().to_lowercase().contains(&filter)
            })
            .collect();
        let hidden = fits.len().saturating_sub(TABLES_SHOWN);
        let by_query = self.plan.as_ref().is_some_and(|p| p.query.is_some());
        let every = |id: &'static str, key: &str, on: bool, cx: &mut Context<Self>| {
            let fits = fits.clone();
            Button::new(id)
                .small()
                .label(text(key))
                .disabled(!idle)
                .on_click(cx.listener(move |this, _, _, cx| {
                    for at in &fits {
                        if on {
                            this.chosen.insert(*at);
                        } else {
                            this.chosen.remove(at);
                        }
                    }
                    this.changed(cx);
                }))
        };
        let all = every("sync-all", "workbench.sync.choose_all", true, cx);
        let none = every("sync-none", "workbench.sync.choose_none", false, cx);
        column()
            .child(heading(text("workbench.sync.tables_title")))
            .when(self.offered.is_empty(), |d| {
                d.child(small(text("workbench.sync.no_tables")))
            })
            .when(!by_query && !self.offered.is_empty(), |d| {
                d.child(
                    row()
                        .child(
                            div()
                                .w(px(Theme::scaled(280.0)))
                                .child(Input::new(&self.filter)),
                        )
                        .child(all)
                        .child(none)
                        .child(small(format(
                            "workbench.sync.chosen_count",
                            &[
                                ("chosen_count", count(self.chosen.len())),
                                ("table_count", count(self.offered.len())),
                            ],
                        ))),
                )
            })
            .children(
                fits.iter()
                    .take(TABLES_SHOWN)
                    .map(|at| self.render_table(*at, by_query, cx))
                    .collect::<Vec<_>>(),
            )
            .when(hidden > 0, |d| {
                d.child(small(format(
                    "workbench.sync.more_tables",
                    &[("table_count", count(hidden))],
                )))
            })
    }

    fn render_table(&self, at: usize, by_query: bool, cx: &mut Context<Self>) -> Div {
        let idle = self.busy.is_none();
        let table = &self.offered[at];
        let chosen = self.chosen.contains(&at);
        let catalog = self.found.as_ref().map(|f| &f.target.catalog);
        let missing = catalog.is_some_and(|c| !c.tables.iter().any(|t| t.name == table.target));
        let label = if by_query {
            table.target.to_string()
        } else {
            std::format!("{} → {}", table.source, table.target)
        };
        let modes = Mode::ALL.into_iter().enumerate().map(|(n, mode)| {
            Button::new(("sync-mode", at * Mode::ALL.len() + n))
                .small()
                .label(mode_text(mode))
                .selected(table.mode == mode)
                .disabled(!idle)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.edit(at, |table| table.mode = mode, cx);
                }))
        });
        let modes: Vec<_> = modes.collect();
        let open = self.open == Some(at);
        column()
            .child(
                row()
                    .child(
                        Checkbox::new(("sync-table", at))
                            .label(label)
                            .checked(chosen)
                            .disabled(!idle || by_query)
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                if *on {
                                    this.chosen.insert(at);
                                } else {
                                    this.chosen.remove(&at);
                                }
                                this.changed(cx);
                            })),
                    )
                    .when(chosen, |d| {
                        d.children(modes)
                            .when(missing, |d| {
                                d.child(
                                    Checkbox::new(("sync-create", at))
                                        .label(text("workbench.sync.create_table"))
                                        .checked(table.create)
                                        .disabled(!idle)
                                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                            let on = *on;
                                            this.edit(at, |table| table.create = on, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new(("sync-columns", at))
                                    .small()
                                    .label(text("workbench.sync.columns"))
                                    .selected(open)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open = (this.open != Some(at)).then_some(at);
                                        cx.notify();
                                    })),
                            )
                    }),
            )
            .when(chosen && open, |d| d.child(self.render_columns(at, cx)))
    }

    /// Every source column: where it goes, as what, and how.
    fn render_columns(&self, at: usize, cx: &mut Context<Self>) -> Div {
        let idle = self.busy.is_none();
        let table = &self.offered[at];
        let Some(found) = &self.found else {
            return div();
        };
        let names: Vec<String> = match &found.query {
            Some(columns) => columns.iter().map(|c| c.name.clone()).collect(),
            None => {
                let tables = &found.source.catalog.tables;
                let own = tables.iter().find(|t| t.name == table.source);
                own.map(|t| t.columns.iter().map(|c| c.name.clone()).collect())
                    .unwrap_or_default()
            }
        };
        let resolved = self
            .resolution
            .as_ref()
            .and_then(|r| r.tables.iter().find(|t| t.table.target == table.target));
        let mut lines = Vec::new();
        for (n, name) in names.into_iter().enumerate() {
            let carry = resolved.and_then(|t| t.carries.iter().find(|c| c.source.name == name));
            let goes = carry.map_or_else(
                || text("workbench.sync.column_not_copied"),
                |c| {
                    std::format!(
                        "{} → {} ({})",
                        c.source.ty.declared,
                        c.target.name,
                        c.target.ty.declared
                    )
                },
            );
            let now = if table.leave_out.contains(&name) {
                Some(Travels::LeftOut)
            } else {
                match table.mask(&name) {
                    None | Some(Mask::Real) => Some(Travels::Copied),
                    Some(Mask::Null) => Some(Travels::Emptied),
                    Some(Mask::Hash) => Some(Travels::Hashed),
                    // From a plan file; any button here replaces it.
                    Some(Mask::Fixed { .. }) => None,
                }
            };
            // A masking rule covers it, and nobody chose otherwise.
            let covered =
                table.mask(&name).is_none() && carry.is_some_and(|c| c.hidden && !c.is_key);
            let buttons: Vec<_> = Travels::ALL
                .into_iter()
                .enumerate()
                .map(|(m, travels)| {
                    let name = name.clone();
                    Button::new(("sync-column", n * Travels::ALL.len() + m))
                        .small()
                        .label(travels.label())
                        .selected(now == Some(travels) && !(covered && travels == Travels::Copied))
                        .disabled(!idle)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let name = name.clone();
                            this.edit(
                                at,
                                move |table| {
                                    table.leave_out.retain(|c| *c != name);
                                    let mask = match travels {
                                        // Said out loud, or a rule masks it.
                                        Travels::Copied if covered => Some(Mask::Real),
                                        Travels::Copied => None,
                                        Travels::Emptied => Some(Mask::Null),
                                        Travels::Hashed => Some(Mask::Hash),
                                        Travels::LeftOut => {
                                            table.leave_out.push(name.clone());
                                            None
                                        }
                                    };
                                    table.set_mask(&name, mask);
                                },
                                cx,
                            );
                        }))
                })
                .collect();
            lines.push(
                row()
                    .child(
                        div()
                            .w(px(Theme::scaled(180.0)))
                            .truncate()
                            .child(name.clone()),
                    )
                    .child(small(goes).w(px(Theme::scaled(280.0))).truncate())
                    .children(buttons)
                    .when(covered, |d| {
                        d.child(small(text("workbench.sync.column_covered")))
                    }),
            );
        }
        column().pl(px(Theme::scaled(24.0))).children(lines)
    }

    fn render_notes(&self) -> Option<Div> {
        let resolution = self.resolution.as_ref()?;
        let list = |title: &str, notes: &[DisplayMessage], color: Hsla| {
            let more = notes.len().saturating_sub(NOTES_SHOWN);
            (!notes.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(3.0)))
                    .child(heading(text(title)))
                    .children(
                        notes
                            .iter()
                            .take(NOTES_SHOWN)
                            .map(|note| tinted(message(note), color)),
                    )
                    .when(more > 0, |d| {
                        d.child(small(format(
                            "workbench.sync.more_notes",
                            &[("note_count", count(more))],
                        )))
                    })
            })
        };
        Some(
            column()
                .children(list(
                    "workbench.sync.blockers_title",
                    &resolution.blockers,
                    Theme::error(),
                ))
                .children(list(
                    "workbench.sync.warnings_title",
                    &resolution.warnings,
                    Theme::text_dim(),
                )),
        )
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let plan = self.plan.as_ref()?;
        self.found.as_ref()?;
        let idle = self.busy.is_none();
        let some = !plan.tables.is_empty();
        let clear = self
            .resolution
            .as_ref()
            .is_some_and(|r| r.blockers.is_empty());
        let refusals = self
            .resolution
            .as_ref()
            .map(|r| r.lock_refusals.as_slice())
            .unwrap_or_default();
        Some(
            column()
                .child(
                    Checkbox::new("sync-per-table")
                        .label(text("workbench.sync.per_table"))
                        .checked(plan.commit == Commit::PerTable)
                        .disabled(!idle)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(plan) = &mut this.plan {
                                plan.commit = if *on { Commit::PerTable } else { Commit::Whole };
                                this.changed(cx);
                            }
                        })),
                )
                .child(
                    Checkbox::new("sync-lock")
                        .label(text("workbench.sync.lock_target"))
                        .checked(plan.lock_target)
                        // Always free to be turned off again.
                        .disabled(!idle || !plan.lock_target && !refusals.is_empty())
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(plan) = &mut this.plan {
                                plan.lock_target = *on;
                                this.changed(cx);
                            }
                        })),
                )
                .when(!plan.lock_target, |d| {
                    d.children(refusals.iter().map(|why| small(message(why))))
                })
                .child(
                    Checkbox::new("sync-different")
                        .label(text("workbench.sync.different_databases"))
                        .checked(plan.different_databases)
                        .disabled(!idle)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(plan) = &mut this.plan {
                                plan.different_databases = *on;
                                this.changed(cx);
                            }
                        })),
                )
                .child(
                    row()
                        .child(
                            Button::new("sync-preview")
                                .primary()
                                .label(text("workbench.sync.preview"))
                                .disabled(!(idle && some && clear))
                                .on_click(cx.listener(|this, _, _, cx| this.try_out(cx))),
                        )
                        .child(
                            div()
                                .w(px(Theme::scaled(220.0)))
                                .child(Input::new(&self.name)),
                        )
                        .child(
                            Button::new("sync-save-profile")
                                .label(text("workbench.sync.save_profile"))
                                .disabled(!(idle && some))
                                .on_click(cx.listener(|this, _, _, cx| this.save_profile(cx))),
                        )
                        .child(
                            Button::new("sync-save-plan")
                                .label(text("workbench.sync.save_plan"))
                                .disabled(!(idle && some))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(plan) = this.named_plan(cx) {
                                        this.save_file("sync-plan.json", plan.to_json(), cx);
                                    }
                                })),
                        ),
                ),
        )
    }

    /// What a run would do, and the one button that does it.
    fn render_preview(&self, cx: &mut Context<Self>) -> Option<Div> {
        let seen = self.preview.as_ref()?;
        let target = self.picks[1].profile.as_ref()?;
        let guard = self.guard()?;
        let sum = |of: fn(&sqlly_services::sync_job::receipt::Wrote) -> u64| -> u64 {
            seen.tables.iter().map(|t| of(&t.counts)).sum()
        };
        let place = match &self.picks[1].database {
            Some(database) => std::format!("{} / {database}", target.name),
            None => target.name.clone(),
        };
        let removals = seen.removals();
        let grids = self
            .preview_grids
            .iter()
            .enumerate()
            .map(|(n, (title, grid))| {
                column()
                    .child(heading(title.clone()))
                    .child(framed(grid, if n == 0 { 200.0 } else { 160.0 }))
            });
        Some(
            column()
                .children(grids)
                .child(heading(text("workbench.sync.confirm_title")))
                .child(format(
                    "workbench.sync.confirm_effect",
                    &[
                        ("target_name", place),
                        ("added_count", count(sum(|c| c.added))),
                        ("changed_count", count(sum(|c| c.changed))),
                        ("removed_count", count(removals)),
                    ],
                ))
                .when(removals > 0, |d| {
                    d.child(
                        Checkbox::new("sync-agree")
                            .label(format(
                                "workbench.sync.agree_removals",
                                &[("removed_count", count(removals))],
                            ))
                            .checked(self.agreed)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.agreed = *on;
                                cx.notify();
                            })),
                    )
                })
                .when(guard.light == Light::Red, |d| {
                    d.child(tinted(message(&guard.why), Theme::error()))
                })
                .when(guard.light == Light::Unmarked, |d| {
                    d.child(form_row(
                        format(
                            "workbench.sync.type_name",
                            &[("connection_name", &target.name)],
                        ),
                        Input::new(&self.typed),
                    ))
                })
                .children(
                    self.resolution
                        .iter()
                        .flat_map(|r| &r.warnings)
                        .filter(|w| {
                            [OTHERS_CHANGES, TABLES_LOCKED, FILE_LOCKED]
                                .map(Some)
                                .contains(&w.key())
                        })
                        .map(|w| tinted(message(w), Theme::warning())),
                )
                .child(
                    row().child(
                        Button::new("sync-run")
                            .danger()
                            .label(text("workbench.sync.run"))
                            .disabled(!self.is_ready(cx))
                            .on_click(cx.listener(|this, _, _, cx| this.sync(cx))),
                    ),
                ),
        )
    }

    fn render_receipt(&self, cx: &mut Context<Self>) -> Option<Div> {
        let receipt = self.receipt.as_ref()?;
        let idle = self.busy.is_none();
        let state = match receipt.state {
            State::Saved => Theme::success(),
            State::Nothing | State::RolledBack => Theme::warning(),
            State::Part | State::Unknown => Theme::error(),
        };
        let judged = receipt.is_compared().then(|| {
            let judged = receipt.judge();
            let color = match judged {
                Judged::Matches => Theme::success(),
                Judged::MatchesExcept { .. } | Judged::NotProven => Theme::warning(),
                Judged::Different { .. } => Theme::error(),
            };
            tinted(message(judged.message()), color)
        });
        let not_compared = judged
            .is_none()
            .then(|| tinted(text("workbench.sync.not_compared"), Theme::warning()));
        Some(
            column()
                .child(heading(text("workbench.sync.receipt_title")))
                .child(tinted(message(receipt.state.message()), state))
                .children(judged)
                .children(not_compared)
                .children(receipt.lock_message().map(|m| small(message(m))))
                .child(small(format(
                    "workbench.sync.receipt_times",
                    &[
                        ("started_at", &receipt.started_at),
                        ("finished_at", &receipt.finished_at),
                    ],
                )))
                .child(small(text("workbench.sync.structure_not_compared")))
                .children(
                    receipt
                        .error
                        .iter()
                        .chain(&receipt.proof_error)
                        .chain(&receipt.notes)
                        .map(|e| tinted(e.clone(), Theme::error())),
                )
                .when(!receipt.made.is_empty(), |d| {
                    d.child(small(format(
                        "workbench.sync.tables_made",
                        &[("table_names", receipt.made.join(", "))],
                    )))
                })
                .children(self.receipt_grid.as_ref().map(|grid| framed(grid, 220.0)))
                .child(
                    row()
                        .child(
                            Button::new("sync-check-again")
                                .label(text("workbench.sync.check_again"))
                                .disabled(!idle)
                                .on_click(cx.listener(|this, _, _, cx| this.check_again(cx))),
                        )
                        .child(
                            Button::new("sync-save-receipt")
                                .label(text("workbench.sync.save_receipt"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(receipt) = &this.receipt {
                                        let text = receipt.to_json();
                                        this.save_file("sync-receipt.json", text, cx);
                                    }
                                })),
                        ),
                ),
        )
    }
}
