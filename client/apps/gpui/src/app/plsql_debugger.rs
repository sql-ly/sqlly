//! Wiring for the per-tab PL/SQL debugger panel: toggle, commands, events
//! and the right-hand split beside the editor.

use super::*;
use crate::plsql_debugger::keys::{self, DebugCommand};
use crate::plsql_debugger::{
    DEFAULT_PANEL_WIDTH, MAX_PANEL_WIDTH, MIN_PANEL_WIDTH, PlsqlDebuggerEvent, PlsqlDebuggerPanel,
};

impl AppView {
    /// Whether the active tab can host the debugger (an Oracle query tab).
    pub(super) fn plsql_debugger_available(&self) -> bool {
        PlsqlDebuggerPanel::available_for(self.active_profile.as_ref())
            && self.active_tab().is_some_and(|tab| {
                // Run is refused on a snapshot too.
                super::kql_debugger::tab_hosts_kql_debugger(tab) && !tab.snapshot_only
            })
    }

    pub(super) fn toggle_plsql_debugger(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.plsql_debugger.is_some())
        {
            self.close_plsql_debugger(tab_idx, cx);
        } else {
            self.open_plsql_debugger(tab_idx, window, cx);
        }
    }

    pub(super) fn open_plsql_debugger(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PlsqlDebuggerPanel>> {
        if !self.plsql_debugger_available() {
            if self.tabs.get(tab_idx).is_some_and(|tab| tab.snapshot_only) {
                self.say_snapshot_is_read_only();
            } else {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("plsql_debugger.shell.not_oracle_status"),
                );
            }
            cx.notify();
            return None;
        }
        if self.connection_is_gone(tab_idx, cx) {
            self.refuses_other_connection(tab_idx, cx);
            return None;
        }
        let editor = self.tabs.get(tab_idx)?.editor.clone();
        let profile = self.active_profile.clone();
        let production = profile.as_ref().map(|p| self.production_check(p, cx).1);
        let panel = cx.new(|cx| PlsqlDebuggerPanel::new(editor, profile, production, window, cx));
        cx.subscribe_in(&panel, window, Self::handle_plsql_debugger_event)
            .detach();
        let focus = panel.read(cx).focus_handle().clone();
        self.tabs.get_mut(tab_idx)?.plsql_debugger = Some(panel.clone());
        window.focus(&focus, cx);
        cx.notify();
        Some(panel)
    }

    /// Dropping the panel drops its session, which stops the program and
    /// rolls its work back.
    pub(super) fn close_plsql_debugger(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(panel) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|tab| tab.plsql_debugger.take())
        else {
            return;
        };
        if panel.read(cx).is_live() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("plsql_debugger.shell.closed_while_running"),
            );
        }
        cx.notify();
    }

    fn handle_plsql_debugger_event(
        &mut self,
        panel: &Entity<PlsqlDebuggerPanel>,
        event: &PlsqlDebuggerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = self
            .tabs
            .iter()
            .position(|tab| tab.plsql_debugger.as_ref() == Some(panel));
        match event {
            PlsqlDebuggerEvent::Closed => {
                if let Some(tab_idx) = owner {
                    self.close_plsql_debugger(tab_idx, cx);
                }
            }
            PlsqlDebuggerEvent::ReviewRun(program) => {
                if let Some(tab_idx) = owner {
                    self.review_debug_run(tab_idx, panel, program, cx);
                }
            }
            PlsqlDebuggerEvent::OpenCaller(block) => {
                let carried = panel.read(cx).carry_over();
                self.new_tab(cx, Some(block.clone()));
                let tab_idx = self.active_tab;
                if let Some(opened) = self.open_plsql_debugger(tab_idx, window, cx) {
                    opened.update(cx, |p, cx| p.adopt(carried, cx));
                }
            }
        }
    }

    /// The checks and questions Run has, for a program about to be debugged.
    fn review_debug_run(
        &mut self,
        tab_idx: usize,
        panel: &Entity<PlsqlDebuggerPanel>,
        program: &str,
        cx: &mut Context<Self>,
    ) {
        use super::execute::{ExecuteOrigin, RunGateDecision, run_gate_decision};
        let Some((tab_id, snapshot)) = self
            .tabs
            .get(tab_idx)
            .map(|tab| (tab.id.clone(), tab.snapshot_only))
        else {
            return;
        };
        if snapshot {
            let refusal = crate::localization::deferred_text("shell.execute.snapshot_read_only");
            return self.answer_debug_review(tab_idx, program.to_string(), Err(refusal), cx);
        }
        let (Some(profile), editor) = ({
            let panel = panel.read(cx);
            (panel.profile().cloned(), panel.editor().clone())
        }) else {
            return;
        };
        // As it is saved now: an inactive pane's panel can hold older settings.
        let profile = match crate::connection::ConnectionStore::global().get(profile.id.0) {
            Some(saved) => sqlly_core::ConnectionProfile {
                database: profile.database.clone(),
                ..saved
            },
            None => profile,
        };
        let tenant = crate::tenant_scoping::execute_block_for_fail_closed(
            &profile,
            editor.read(cx).validation_diagnostics(),
        );
        let decision = run_gate_decision(
            program,
            &ExecuteOrigin::UserRun,
            &tab_id,
            self.pending.mutation_review.as_ref(),
            Some(&profile),
            tenant.as_deref(),
            crate::connection::ConnectionStore::global(),
            self.production_unlock(&profile),
            sqlly_intel::query::safety::Instant::now(),
        );
        let answer = match decision {
            RunGateDecision::Proceed => Ok(()),
            RunGateDecision::ConfirmMutation {
                bottom_line,
                has_unbounded,
                ai_review_required,
                production,
                ..
            } => {
                self.mutation_review_generation += 1;
                let generation = self.mutation_review_generation;
                self.pending.mutation_review = Some(pending_dialogs::PendingMutationReview {
                    sql: program.to_string(),
                    tab_id,
                    bottom_line,
                    has_unbounded,
                    ai_review_required,
                    production,
                    ai_explanation: None,
                    ai_generation: generation,
                    agents: false,
                    notebook_cell: None,
                    notebook_target: None,
                    run_on: None,
                    places: vec![own_connection::place_on(&profile)],
                    debugger: true,
                    multi_targets: None,
                    redis_wholesale: false,
                    skip_flush: false,
                    profile_id: None,
                });
                self.say_review_is_open(ai_review_required);
                if ai_review_required {
                    self.spawn_ai_mutation_review(program.to_string(), generation, cx);
                }
                cx.notify();
                return;
            }
            RunGateDecision::BlockTenant { message }
            | RunGateDecision::BlockProductionReadOnly { message } => {
                Err(sqlly_core::DisplayMessage::raw(message))
            }
            RunGateDecision::BlockedPendingReview | RunGateDecision::BlockAutoRefresh => Err(
                crate::localization::deferred_text("shell.execute.review_pending"),
            ),
        };
        self.answer_debug_review(tab_idx, program.to_string(), answer, cx);
    }

    /// Deferred: the panel asks this view for the production lock.
    pub(super) fn answer_debug_review(
        &mut self,
        tab_idx: usize,
        program: String,
        answer: Result<(), sqlly_core::DisplayMessage>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.plsql_debugger.clone())
        else {
            return;
        };
        cx.defer(move |app| {
            panel.update(app, |panel, cx| panel.reviewed(&program, answer, cx));
        });
    }

    /// A debugger key or palette command. Opens the panel when there is none.
    pub(super) fn run_plsql_command(
        &mut self,
        command: DebugCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_idx = self.active_tab;
        let Some(open) = self.tabs.get(tab_idx).map(|tab| tab.plsql_debugger.clone()) else {
            return;
        };
        let Some(panel) = open.or_else(|| self.open_plsql_debugger(tab_idx, window, cx)) else {
            return;
        };
        // Deferred: the panel asks this view for the production lock.
        window.defer(cx, move |window, app| {
            panel.update(app, |p, cx| p.run_command(command, window, cx));
        });
    }

    /// The debugger split (divider + panel) for `tab_idx`, if open.
    pub(super) fn plsql_debugger_section(
        &self,
        tab_idx: usize,
        pane_tag: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let tab = self.tabs.get(tab_idx)?;
        let panel = tab.plsql_debugger.clone()?;
        let width = tab.plsql_debugger_width;
        // `active_profile` belongs to the active tab only, and not even to that
        // one while its own connection is not back.
        let profile = self.connection_to_debug_on(tab_idx, cx);
        if tab_idx == self.active_tab
            && (profile.is_none() || self.other_connection(tab_idx, cx).is_none())
            && !panel.read(cx).connection_is(profile.as_ref())
        {
            let production = profile.as_ref().map(|p| self.production_check(p, cx).1);
            panel.update(cx, |p, cx| p.set_connection(profile, production, cx));
        }
        let this = cx.entity();
        let divider = PaneDivider::vertical(
            format!("plsql-debugger-divider-{pane_tag}"),
            CollapseDirection::Right,
        )
        .label(crate::localization::text("plsql_debugger.panel.divider"))
        .on_drag_start({
            let this = this.clone();
            move |pos: f32, _window, app| {
                this.update(app, |this, cx| {
                    let width = this
                        .tabs
                        .get(tab_idx)
                        .map_or(DEFAULT_PANEL_WIDTH, |tab| tab.plsql_debugger_width);
                    this.plsql_debugger_drag = Some((tab_idx, pos, width));
                    cx.notify();
                });
            }
        })
        .on_toggle(move |_toggle, _window, app| {
            this.update(app, |this, cx| this.close_plsql_debugger(tab_idx, cx));
        });
        Some(
            div()
                .flex()
                .flex_row()
                .h_full()
                .flex_shrink_0()
                .child(divider)
                .child(div().w(px(width)).h_full().child(panel)),
        )
    }

    /// Divider drag: the panel sits on the right, so dragging left widens it.
    pub(super) fn drag_plsql_debugger(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((tab_idx, start, width)) = self.plsql_debugger_drag else {
            return;
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.plsql_debugger_width = (width + start - x).clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
        }
        cx.notify();
    }

    pub(super) fn plsql_debugger_tooltip() -> SharedString {
        let label = crate::localization::text("plsql_debugger.shell.toolbar_tooltip");
        // The two debuggers share a key; the tab's engine decides.
        let hint = crate::keybindings::shortcut_hint("view.toggleKqlDebugger");
        if hint.is_empty() {
            label.into()
        } else {
            format!("{label} ({hint})").into()
        }
    }

    pub(super) fn plsql_command(id: &str) -> Option<DebugCommand> {
        keys::command(id)
    }
}

macro_rules! debugger_actions {
    ($($handler:ident: $action:ident => $command:ident),* $(,)?) => {
        impl AppView {
            $(
                pub(super) fn $handler(
                    &mut self,
                    _: &keys::$action,
                    window: &mut Window,
                    cx: &mut Context<Self>,
                ) {
                    self.run_plsql_command(DebugCommand::$command, window, cx);
                }
            )*
        }
    };
}

debugger_actions! {
    handle_plsql_toggle_breakpoint: ToggleBreakpoint => ToggleBreakpoint,
    handle_plsql_continue: Continue => Continue,
    handle_plsql_step_over: StepOver => StepOver,
    handle_plsql_step_into: StepInto => StepInto,
    handle_plsql_step_out: StepOut => StepOut,
    handle_plsql_run_to_cursor: RunToCursor => RunToCursor,
    handle_plsql_add_watch: AddWatch => AddWatch,
    handle_plsql_stop: StopDebugging => Stop,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn open_app(cx: &mut TestAppContext) -> (gpui::Entity<AppView>, &mut gpui::VisualTestContext) {
        crate::ensure_test_tokio_runtime();
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            let status = crate::update_status::handle(cx);
            status.update(cx, |s, _| {
                s.state = crate::update_status::UpdateCheckState::Checking;
            });
        });
        let (root, vcx) = cx.add_window_view(|window, cx| {
            let services = sqlly_services::Services::new();
            let app = cx.new(|cx| AppView::new(services, window, cx));
            gpui_component::Root::new(app, window, cx)
        });
        let app = vcx.update(|_, cx| {
            root.read(cx)
                .view()
                .clone()
                .downcast::<AppView>()
                .expect("root hosts the AppView")
        });
        (app, vcx)
    }

    /// A connection the store knows, for this process only.
    fn oracle(confirm: bool) -> sqlly_core::ConnectionProfile {
        let profile = sqlly_core::ConnectionProfile {
            database_type: sqlly_core::DatabaseType::Oracle,
            block_all_but_select: false,
            auto_wrap_rollback: false,
            confirm_data_changes: confirm,
            ..sqlly_core::ConnectionProfile::sql_login(
                "demo",
                "oracle.invalid",
                "app",
                sqlly_core::SecretRef {
                    provider: sqlly_core::SecretProvider::InMemory,
                    key: "pw".into(),
                },
            )
        };
        crate::connection::ConnectionStore::global().add_unsaved(profile.clone());
        profile
    }

    /// The pane without the focus does not hear of edited settings, and still
    /// goes by them.
    #[gpui::test]
    fn a_paused_program_in_the_other_pane_obeys_edited_settings(cx: &mut TestAppContext) {
        type Edit = fn(&mut sqlly_core::ConnectionProfile);
        let edits: [(Edit, Option<&str>); 4] = [
            (|_| {}, None),
            (
                |p| p.block_all_but_select = true,
                Some("services.plsql_debug.read_only_connection"),
            ),
            (
                |p| p.auto_wrap_rollback = true,
                Some("services.plsql_debug.read_only_connection"),
            ),
            (
                |p| p.production_override = Some(true),
                Some("plsql_debugger.problem.production_locked"),
            ),
        ];
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let profile = oracle(false);
        let panel = cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.active_profile = Some(profile.clone());
                this.new_tab(cx, Some("SELECT 1 FROM dual".into()));
                this.new_tab(cx, Some("BEGIN app.pkg.run; END;".into()));
                let tab_idx = this.active_tab;
                let panel = this.open_plsql_debugger(tab_idx, window, cx).unwrap();
                panel.update(cx, |panel, _| panel.pretend_paused());
                this.split_editor(crate::editor_groups::SplitAxis::Vertical, window, cx);
                assert!(this.split.is_some());
                assert_ne!(this.active_tab, tab_idx);
                this.active_profile = Some(oracle(false));
                panel
            })
        });
        for (edit, expected) in edits {
            let mut edited = profile.clone();
            edit(&mut edited);
            crate::connection::ConnectionStore::global()
                .change_in_memory(profile.id.0, Some(edited));
            cx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    assert_eq!(panel.profile(), Some(&profile), "it was not told");
                    panel.run_command(DebugCommand::StepOver, window, cx);
                    assert_eq!(panel.problem().and_then(|p| p.key()), expected);
                });
            });
        }
    }

    #[gpui::test]
    fn production_is_debugged_with_its_own_unlock(cx: &mut TestAppContext) {
        use sqlly_intel::query::safety::{Instant, UnlockWindow, WriteUnlock};
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let mut profile = oracle(false);
        profile.production_override = Some(true);
        crate::connection::ConnectionStore::global()
            .change_in_memory(profile.id.0, Some(profile.clone()));
        let panel = cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.active_profile = Some(profile.clone());
                this.new_tab(cx, Some("DELETE FROM t WHERE id = 1".into()));
                let tab_idx = this.active_tab;
                this.open_plsql_debugger(tab_idx, window, cx).unwrap()
            })
        });
        let locked = Some("plsql_debugger.problem.production_locked");
        for (unlocked, runs_on, problem) in [
            (oracle(false), None, locked),
            (profile, Some("demo".to_string()), None),
        ] {
            app.update(cx, |this, _| {
                let unlock = WriteUnlock::start(UnlockWindow::OneMinute, Instant::now());
                this.production_unlocks.give(&unlocked, unlock);
            });
            cx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.run_command(DebugCommand::Continue, window, cx);
                    assert_eq!(panel.problem().and_then(|p| p.key()), problem);
                })
            });
            let review = |this: &AppView, _: &gpui::App| this.pending.mutation_review.clone();
            assert!(app.read_with(cx, review).is_none(), "not before the yes");
            // On production the panel first says what debugging does there.
            cx.update(|_, cx| panel.update(cx, |panel, cx| panel.answer_yes(cx)));
            let review = app.read_with(cx, review);
            assert_eq!(review.map(|review| review.places.join(", ")), runs_on);
        }
    }

    /// The debugger's Start asks what Run would ask for the same text, and
    /// runs exactly the text that was agreed to.
    #[gpui::test]
    fn starting_goes_through_the_same_review_as_a_run(cx: &mut TestAppContext) {
        const PROGRAM: &str = "DELETE FROM t";
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let panel = cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.active_profile = Some(oracle(true));
                this.new_tab(cx, Some(PROGRAM.into()));
                let tab_idx = this.active_tab;
                this.open_plsql_debugger(tab_idx, window, cx).unwrap()
            })
        });
        let start = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.run_command(DebugCommand::Continue, window, cx)
                })
            });
        };
        start(cx);
        cx.update(|_, cx| {
            assert!(!panel.read(cx).is_live(), "it waits for the answer");
            let review = app.read(cx).pending.mutation_review.clone().unwrap();
            assert!(review.debugger && review.has_unbounded);
            assert_eq!(review.sql, PROGRAM);
            app.update(cx, |this, cx| this.cancel_mutation(cx));
        });
        assert!(!cx.update(|_, cx| panel.read(cx).is_live()));

        start(cx);
        cx.update(|_, cx| {
            let editor = panel.read(cx).editor().clone();
            editor.update(cx, |editor, cx| editor.set_text("DELETE FROM other", cx));
            app.update(cx, |this, cx| this.confirm_mutation(cx));
        });
        cx.update(|_, cx| {
            assert!(app.read(cx).pending.mutation_review.is_none());
            assert!(panel.read(cx).is_live());
            assert_eq!(panel.read(cx).running_block(), PROGRAM);
        });
    }

    /// A connection that may be written on and asks for no confirmation runs a
    /// block at once, though the SELECT-only check would refuse the text.
    #[gpui::test]
    fn a_writable_connection_debugs_a_block_without_questions(cx: &mut TestAppContext) {
        const PROGRAM: &str = "BEGIN app.pkg.run; END;";
        let refused = sqlly_intel::query::safety::classify_select_only_for(
            sqlly_core::DatabaseType::Oracle,
            PROGRAM,
        );
        assert!(!refused.select_only);
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        for select_only in [true, false] {
            let panel = cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    let mut profile = oracle(false);
                    profile.block_all_but_select = select_only;
                    this.active_profile = Some(profile);
                    this.new_tab(cx, Some(PROGRAM.into()));
                    let tab_idx = this.active_tab;
                    this.open_plsql_debugger(tab_idx, window, cx).unwrap()
                })
            });
            cx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.run_command(DebugCommand::Continue, window, cx)
                })
            });
            cx.update(|_, cx| {
                assert_eq!(panel.read(cx).is_live(), !select_only);
                assert_eq!(panel.read(cx).problem().is_some(), select_only);
                assert!(app.read(cx).pending.mutation_review.is_none());
            });
        }
    }

    /// Run is refused on a read-only snapshot, so the debugger is too, also
    /// when its panel was open before.
    #[gpui::test]
    fn a_snapshot_tab_has_no_debugger(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let panel = cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.active_profile = Some(oracle(false));
                this.new_tab(cx, Some("BEGIN NULL; END;".into()));
                let tab_idx = this.active_tab;
                let panel = this.open_plsql_debugger(tab_idx, window, cx).unwrap();
                this.tabs[tab_idx].snapshot_only = true;
                panel
            })
        });
        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_command(DebugCommand::Continue, window, cx)
            })
        });
        cx.update(|window, cx| {
            assert!(!panel.read(cx).is_live());
            assert_eq!(
                panel.read(cx).problem().and_then(|p| p.key()),
                Some("shell.execute.snapshot_read_only")
            );
            app.update(cx, |this, cx| {
                let tab_idx = this.active_tab;
                this.close_plsql_debugger(tab_idx, cx);
                assert!(!this.plsql_debugger_available());
                assert!(this.open_plsql_debugger(tab_idx, window, cx).is_none());
            });
        });
    }

    /// A tab whose connection was deleted does not debug on the window's.
    #[gpui::test]
    fn no_debugging_for_a_deleted_connection(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                let window_on = oracle(false);
                this.active_profile = Some(window_on.clone());
                this.new_tab(cx, Some("BEGIN NULL; END;".into()));
                let tab_idx = this.active_tab;
                let panel = this.open_plsql_debugger(tab_idx, window, cx).unwrap();
                assert!(panel.read(cx).connection_is(Some(&window_on)));
                this.tabs[tab_idx].connection_target = Some(crate::tabs::TabConnectionTarget {
                    profile_id: uuid::Uuid::new_v4(),
                    database: None,
                });
                assert!(this.plsql_debugger_section(tab_idx, "test", cx).is_some());
                assert!(panel.read(cx).connection_is(None));
                this.close_plsql_debugger(tab_idx, cx);
                assert!(this.open_plsql_debugger(tab_idx, window, cx).is_none());
                let status = &this.status_message;
                assert!(status.starts_with("Nothing was run."), "{status}");
            })
        });
    }

    #[gpui::test]
    fn ddl_never_starts_in_the_debugger(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let panel = cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.active_profile = Some(oracle(false));
                this.new_tab(cx, Some("DROP TABLE t".into()));
                let tab_idx = this.active_tab;
                this.open_plsql_debugger(tab_idx, window, cx).unwrap()
            })
        });
        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_command(DebugCommand::Continue, window, cx)
            })
        });
        cx.update(|_, cx| {
            assert!(!panel.read(cx).is_live());
            assert!(app.read(cx).pending.mutation_review.is_none());
            assert_eq!(
                panel.read(cx).problem().and_then(|p| p.key()),
                Some("services.plsql_debug.not_debuggable")
            );
        });
    }
}
