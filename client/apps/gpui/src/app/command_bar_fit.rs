//! Query toolbar degradation. When the editor column is narrow (a small
//! window with a side panel such as the KQL debugger open), the
//! lowest-priority icon actions move into the ⋮ menu so Run and the
//! transaction controls always stay on the bar. Widths are measured after
//! layout (one frame behind), so the decision itself is a pure function.

use gpui::{App, Entity, IntoElement, Window, canvas, div, prelude::*};

use crate::theme::Theme;

/// An icon action of the command bar that may move into the ⋮ menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BarAction {
    Save,
    Format,
    RefreshSchema,
    KqlDebugger,
    PlsqlDebugger,
    /// The Explain options popover. It has no ⋮ fallback (a popover cannot
    /// open from a menu), so it is the first to go; the plan options stay
    /// reachable again once the column widens.
    ExplainOptions,
}

/// The first entry leaves the bar first: everything here also has a
/// shortcut or palette command, Run has neither alternative on screen.
pub(super) const DROP_ORDER: [BarAction; 6] = [
    BarAction::ExplainOptions,
    BarAction::RefreshSchema,
    BarAction::Format,
    BarAction::KqlDebugger,
    BarAction::PlsqlDebugger,
    BarAction::Save,
];

/// Measured widths, in logical pixels; zero until the first paint.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct CommandBarMeasure {
    /// The whole bar.
    pub bar: f32,
    /// The connection pickers at their natural width.
    pub chip: f32,
    /// The KQL time-range chip, when shown.
    pub time_chip: f32,
    /// Run plus the transaction controls.
    pub run_group: f32,
}

/// Which of `present` (in any order) must move into the ⋮ menu so the bar
/// fits: `fixed` is everything that never moves (pickers, chips, ⋮, Run,
/// padding), `icon` one action's width including its gap. Nothing moves
/// before the bar has been measured.
pub(super) fn hidden_actions(
    bar: f32,
    fixed: f32,
    icon: f32,
    present: &[BarAction],
) -> Vec<BarAction> {
    if bar <= 0.0 || icon <= 0.0 {
        return Vec::new();
    }
    let room = (bar - fixed).max(0.0);
    let keep = ((room / icon).floor() as usize).min(present.len());
    DROP_ORDER
        .iter()
        .copied()
        .filter(|a| present.contains(a))
        .take(present.len() - keep)
        .collect()
}

/// Width of one command-bar icon plus the bar's gap.
pub(super) fn icon_slot_width() -> f32 {
    Theme::toolbar_icon_size() + Theme::scaled(4.0) * 2.0 + Theme::scaled(2.0)
}

/// Everything on the bar that never moves, from the measured parts.
pub(super) fn fixed_width(m: &CommandBarMeasure) -> f32 {
    let overflow = Theme::toolbar_icon_size() / 0.75;
    // Bar padding, the gaps around the fixed children and a little slack
    // so a borderline fit does not flicker.
    let chrome = Theme::chrome_inline_px() * 2.0 + Theme::scaled(2.0) * 6.0 + Theme::scaled(12.0);
    m.chip + m.time_chip + overflow + m.run_group + chrome
}

/// Whether the KQL time chip shows only its icon: the bar is measured and
/// narrower than its fixed parts even after every icon moved into ⋮.
pub(super) fn compact_time_chip(bar: f32, fixed: f32) -> bool {
    bar > 0.0 && bar < fixed
}

/// The per-window measurement state.
pub(super) fn measure_state(window: &mut Window, cx: &mut App) -> Entity<CommandBarMeasure> {
    window.use_keyed_state("qbar-measure", cx, |_, _| CommandBarMeasure::default())
}

#[derive(Clone, Copy)]
pub(super) enum Part {
    Bar,
    Chip,
    TimeChip,
    RunGroup,
}

/// An invisible, hitbox-free canvas filling its parent that records the
/// parent's width into `part` and repaints once when it changed.
pub(super) fn measurer(state: Entity<CommandBarMeasure>, part: Part) -> impl IntoElement {
    canvas(
        move |bounds, window, app| {
            let w = f32::from(bounds.size.width);
            let changed = state.update(app, |m, _| {
                let slot = match part {
                    Part::Bar => &mut m.bar,
                    Part::Chip => &mut m.chip,
                    Part::TimeChip => &mut m.time_chip,
                    Part::RunGroup => &mut m.run_group,
                };
                let changed = (*slot - w).abs() > 0.5;
                *slot = w;
                changed
            });
            if changed {
                window.refresh();
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Wraps `child` so its own width is measured into `part`.
pub(super) fn measured(
    state: Entity<CommandBarMeasure>,
    part: Part,
    child: impl IntoElement,
) -> gpui::Div {
    div()
        .relative()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .child(child)
        .child(measurer(state, part))
}

/// Space between the KQL time chip and the ⋮ button after it. The bar's own
/// 2 px gap left "Last 7 Days" touching the ⋮ glyph (the ⋮ button is
/// compact, with no side padding of its own).
pub(super) fn time_chip_gap() -> f32 {
    Theme::scaled(8.0)
}

/// The KQL time chip's slot on the bar: measured into [`Part::TimeChip`]
/// (gap included, so the fit decision accounts for it) unless `compact`,
/// whose width is not measured so the choice does not flip back and forth
/// each frame.
pub(super) fn time_chip_slot(
    state: Entity<CommandBarMeasure>,
    compact: bool,
    chip: impl IntoElement,
) -> gpui::Div {
    let slot = if compact {
        div().flex_none().child(chip)
    } else {
        measured(state, Part::TimeChip, chip)
    };
    slot.pr(gpui::px(time_chip_gap()))
}

impl super::AppView {
    /// The ⋮ menu's leading items for the icons that left the bar, then a
    /// separator; the menu is unchanged when everything fits.
    pub(super) fn moved_bar_actions_menu(
        mut menu: gpui_component::menu::PopupMenu,
        moved: &[BarAction],
        this: Entity<super::AppView>,
    ) -> gpui_component::menu::PopupMenu {
        use gpui_component::menu::PopupMenuItem;
        if moved.is_empty() {
            return menu;
        }
        // Bar order, not drop order.
        for action in [
            BarAction::Save,
            BarAction::Format,
            BarAction::RefreshSchema,
            BarAction::KqlDebugger,
            BarAction::PlsqlDebugger,
        ] {
            if !moved.contains(&action) {
                continue;
            }
            let key = match action {
                BarAction::Save => "shell.query_tools.overflow_save",
                BarAction::Format => "shell.query_tools.overflow_format",
                BarAction::RefreshSchema => "shell.query_tools.overflow_refresh_schema",
                BarAction::KqlDebugger => "shell.query_tools.overflow_kql_debugger",
                BarAction::PlsqlDebugger => "plsql_debugger.shell.toolbar_tooltip",
                BarAction::ExplainOptions => continue,
            };
            let this = this.clone();
            menu = menu.item(PopupMenuItem::new(crate::localization::text(key)).on_click(
                move |_ev, window, app| {
                    this.update(app, |this, cx| match action {
                        BarAction::Save => this.handle_save_sql(&super::SaveSql, window, cx),
                        BarAction::Format => {
                            this.handle_format_active_query(&super::FormatActiveQuery, window, cx)
                        }
                        BarAction::RefreshSchema => this.handle_refresh_object_explorer(
                            &super::RefreshObjectExplorer,
                            window,
                            cx,
                        ),
                        BarAction::KqlDebugger => {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                let active = this.active_tab;
                                this.toggle_kql_debugger(active, window, cx);
                            }
                        }
                        BarAction::PlsqlDebugger => {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                let active = this.active_tab;
                                this.toggle_plsql_debugger(active, window, cx);
                            }
                        }
                        BarAction::ExplainOptions => {}
                    });
                },
            ));
        }
        menu.separator()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [BarAction; 4] = [
        BarAction::Save,
        BarAction::Format,
        BarAction::RefreshSchema,
        BarAction::KqlDebugger,
    ];

    #[test]
    fn nothing_moves_before_measurement_or_when_it_fits() {
        assert!(hidden_actions(0.0, 500.0, 28.0, &ALL).is_empty());
        assert!(hidden_actions(1400.0, 700.0, 28.0, &ALL).is_empty());
    }

    /// 1200 px window, explorer and the 440 px debugger open: the editor
    /// column is about 500 px, the pickers, ⋮ and Run take about 430.
    #[test]
    fn narrow_column_moves_the_lowest_priority_icons_first() {
        let hidden = hidden_actions(500.0, 430.0, 28.0, &ALL);
        assert_eq!(
            hidden,
            vec![BarAction::RefreshSchema, BarAction::Format],
            "two of four icons fit"
        );
        let hidden = hidden_actions(440.0, 430.0, 28.0, &ALL);
        let every: Vec<BarAction> = DROP_ORDER.into_iter().filter(|a| ALL.contains(a)).collect();
        assert_eq!(hidden, every, "no room: every icon moves");
        // Narrower than the fixed parts: still only the movable icons go;
        // Run is never in the list.
        assert_eq!(hidden_actions(200.0, 430.0, 28.0, &ALL).len(), 4);
    }

    /// The Explain options popover has no ⋮ fallback, so it leaves the bar
    /// before the icons that do.
    #[test]
    fn explain_options_leave_the_bar_first() {
        let present = [
            BarAction::Save,
            BarAction::Format,
            BarAction::RefreshSchema,
            BarAction::ExplainOptions,
        ];
        assert_eq!(
            hidden_actions(530.0, 430.0, 28.0, &present),
            vec![BarAction::ExplainOptions],
            "three of four icons fit"
        );
        assert!(hidden_actions(1400.0, 430.0, 28.0, &present).is_empty());
    }

    #[test]
    fn time_chip_goes_icon_only_only_when_nothing_else_can_move() {
        assert!(!compact_time_chip(0.0, 430.0), "not measured yet");
        assert!(!compact_time_chip(500.0, 430.0), "the icons can still move");
        assert!(compact_time_chip(400.0, 430.0));
    }

    // Regression (ED-N1): the "Last 7 Days" chip sat 2 px from the ⋮ menu.
    #[gpui::test]
    fn the_time_chip_keeps_a_gap_before_the_overflow_menu(cx: &mut gpui::TestAppContext) {
        struct Bar {
            compact: bool,
        }
        impl gpui::Render for Bar {
            fn render(
                &mut self,
                window: &mut Window,
                cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let state = measure_state(window, cx);
                div()
                    .flex()
                    .flex_row()
                    .gap(gpui::px(Theme::scaled(2.0)))
                    .child(time_chip_slot(
                        state,
                        self.compact,
                        div()
                            .debug_selector(|| "chip".into())
                            .w(gpui::px(80.0))
                            .h(gpui::px(20.0)),
                    ))
                    .child(
                        div()
                            .debug_selector(|| "overflow".into())
                            .w(gpui::px(20.0))
                            .h(gpui::px(20.0)),
                    )
            }
        }
        for compact in [false, true] {
            let (_, cx) = cx.add_window_view(|_, _| Bar { compact });
            cx.run_until_parked();
            let chip = cx.debug_bounds("chip").expect("chip painted");
            let overflow = cx.debug_bounds("overflow").expect("⋮ painted");
            let gap = f32::from(overflow.left() - chip.right());
            assert!(
                gap >= time_chip_gap(),
                "compact={compact}: only {gap}px between the chip and ⋮"
            );
        }
    }

    #[test]
    fn absent_actions_are_never_reported() {
        let present = [BarAction::Save, BarAction::Format, BarAction::RefreshSchema];
        let hidden = hidden_actions(470.0, 430.0, 28.0, &present);
        assert_eq!(hidden, vec![BarAction::RefreshSchema, BarAction::Format]);
        assert!(!hidden.contains(&BarAction::KqlDebugger));
    }
}
