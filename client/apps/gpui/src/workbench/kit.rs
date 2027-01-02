//! Pieces the workbench surfaces share: running a read, the load and error
//! states, cards, and a grid over a result.

use gpui::prelude::*;
use gpui::{AnyElement, App, AsyncApp, Context, Div, Entity, Hsla, WeakEntity, div, px};
use gpui_component::{Icon, IconName};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_services::masking::MaskingRules;
use sqlly_services::tool_read::{ErrorMask, ReadError, ToolTable, read_table};
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::sign_in::{can_expire, renewed};
use crate::localization;
use crate::theme::Theme;

/// Rows a surface keeps from one read unless it asks for another number.
pub const ROW_CAP: usize = 5_000;

#[derive(Clone, Debug, Default)]
pub enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Error(ReadError),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

/// Stops its work when dropped. Keep it in the view next to the [`Load`] it
/// belongs to, so closing the tab ends the work on the server.
pub struct CancelOnDrop {
    closed: CancellationToken,
    stop: CancellationToken,
}

impl CancelOnDrop {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            closed: cancel.clone(),
            stop: cancel,
        }
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.closed.cancel();
        self.stop.cancel();
    }
}

/// How [`run_signed_with`] runs its work.
#[derive(Default)]
pub struct How {
    /// Nobody asked for it just now, so no sign-in window opens.
    pub by_itself: bool,
    /// The page's Stop button. The work gets this token, and `done` still
    /// hears that it was stopped.
    pub stop: Option<CancellationToken>,
}

/// What takes stored values out of the errors of `profile`'s server, by the
/// masking rules as they are saved now. [`run_read`] uses it by itself.
pub fn error_mask(profile: &ConnectionProfile) -> ErrorMask {
    let rules = <MaskingRules as crate::preferences::MaskingRulesFile>::load();
    ErrorMask::new(rules, profile)
}

/// Run one read and hand its first result set to `done` on the view. Anything
/// that is not a read is refused without being sent. Dropping the returned
/// guard cancels the read, and `done` is then not called.
#[must_use]
pub fn run_read<V: 'static>(
    ctx: &WorkbenchContext,
    profile: &ConnectionProfile,
    sql: impl Into<String>,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<ToolTable, ReadError>, &mut Context<V>) + 'static,
) -> CancelOnDrop {
    let executor = ctx.services(profile).queries.clone();
    let sql = sql.into();
    let mask = error_mask(profile);
    run_signed(
        ctx,
        [profile.clone()],
        cx,
        move |[profile], cancel| async move {
            read_table(executor, &profile, &sql, ROW_CAP, &cancel)
                .await
                .map_err(|error| mask.error(&sql, error))
        },
        done,
    )
}

/// Run `work` off the UI thread and hand its result to `done` on the view.
/// `work` gets the token the returned guard cancels. Work that opens a
/// connection belongs in [`run_signed`].
#[must_use]
pub fn run_task<V: 'static, T, F>(
    cx: &mut Context<V>,
    work: impl FnOnce(CancellationToken) -> F,
    done: impl FnOnce(&mut V, Result<T, ReadError>, &mut Context<V>) + 'static,
) -> CancelOnDrop
where
    T: Send + 'static,
    F: Future<Output = Result<T, ReadError>> + Send + 'static,
{
    let cancel = CancellationToken::new();
    let task = crate::tokio_handle().spawn(work(cancel.clone()));
    let closed = cancel.clone();
    cx.spawn(async move |this, cx| {
        let result = finished(task).await;
        tell(&this, &closed, result, done, cx);
    })
    .detach();
    CancelOnDrop::new(cancel)
}

/// [`run_task`] for work on `profiles`, which it gets with sign-ins that work
/// now. When one has to be renewed first, `work` starts only after that, and
/// not at all if the guard was dropped meanwhile. `work` is called on the UI
/// thread, so it can check there what may have changed during the wait.
#[must_use]
pub fn run_signed<V: 'static, T, F, const N: usize>(
    ctx: &WorkbenchContext,
    profiles: [ConnectionProfile; N],
    cx: &mut Context<V>,
    work: impl FnOnce([ConnectionProfile; N], CancellationToken) -> F + 'static,
    done: impl FnOnce(&mut V, Result<T, ReadError>, &mut Context<V>) + 'static,
) -> CancelOnDrop
where
    T: Send + 'static,
    F: Future<Output = Result<T, ReadError>> + Send + 'static,
{
    run_signed_with(ctx, profiles, How::default(), cx, work, done)
}

#[must_use]
pub fn run_signed_with<V: 'static, T, F, const N: usize>(
    ctx: &WorkbenchContext,
    profiles: [ConnectionProfile; N],
    how: How,
    cx: &mut Context<V>,
    work: impl FnOnce([ConnectionProfile; N], CancellationToken) -> F + 'static,
    done: impl FnOnce(&mut V, Result<T, ReadError>, &mut Context<V>) + 'static,
) -> CancelOnDrop
where
    T: Send + 'static,
    F: Future<Output = Result<T, ReadError>> + Send + 'static,
{
    let closed = CancellationToken::new();
    let stop = how.stop.unwrap_or_else(|| closed.clone());
    let guard = CancelOnDrop {
        closed: closed.clone(),
        stop: stop.clone(),
    };
    if !profiles.iter().any(can_expire) {
        let task = crate::tokio_handle().spawn(work(profiles, stop));
        cx.spawn(async move |this, cx| {
            let result = finished(task).await;
            tell(&this, &closed, result, done, cx);
        })
        .detach();
        return guard;
    }
    let ctx = ctx.clone();
    cx.spawn(async move |this, cx| {
        let signed = tokio::select! {
            biased;
            _ = closed.cancelled() => return,
            _ = stop.cancelled() => Err(ReadError::Cancelled),
            signed = renewed(&ctx, profiles, !how.by_itself, cx) => signed,
        };
        // Nothing can close the page between the wait and this line; from
        // here on the work has the token.
        let result = match signed {
            Ok(profiles) => finished(crate::tokio_handle().spawn(work(profiles, stop))).await,
            Err(error) => Err(error),
        };
        tell(&this, &closed, result, done, cx);
    })
    .detach();
    guard
}

async fn finished<T>(task: tokio::task::JoinHandle<Result<T, ReadError>>) -> Result<T, ReadError> {
    task.await
        .unwrap_or_else(|e| Err(ReadError::Failed(e.to_string())))
}

fn tell<V: 'static, T>(
    this: &WeakEntity<V>,
    closed: &CancellationToken,
    result: Result<T, ReadError>,
    done: impl FnOnce(&mut V, Result<T, ReadError>, &mut Context<V>),
    cx: &mut AsyncApp,
) {
    if closed.is_cancelled() {
        return;
    }
    let _ = this.update(cx, |this, cx| {
        done(this, result, cx);
        cx.notify();
    });
}

/// A grid over `table`, through the app's shared tool grid (theme, formats,
/// and newlines collapsed: the text shaper panics on one). `None` for a
/// result with no columns. For rows of the user's own tables, mask first.
pub fn grid(table: &ToolTable, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    crate::tool_dialog::build_result_grid_from_slices(&table.columns, &table.rows, cx)
}

/// The scrolling body of a surface: a heading, one line on what it shows,
/// and its content.
pub fn page(id: &'static str, title: String, summary: String) -> gpui::Stateful<Div> {
    let s = Theme::scaled;
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(s(12.0)))
        .p(px(s(14.0)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(1.2)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(div().text_color(Theme::text_dim()).child(summary)),
        )
}

/// One figure: a small label over a large value, with an optional note.
pub fn card(label: String, value: String, note: Option<String>, tint: Option<Hsla>) -> Div {
    let s = Theme::scaled;
    div()
        .min_w(px(s(140.0)))
        .p(px(s(10.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::border())
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(1.3)))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(tint.unwrap_or_else(Theme::text))
                .child(value),
        )
        .children(note.map(|note| {
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(note)
        }))
}

pub fn card_row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(10.0)))
}

pub fn loading() -> AnyElement {
    div()
        .text_color(Theme::text_dim())
        .child(localization::text("workbench.shared.loading"))
        .into_any_element()
}

/// Why a read gave nothing, in the app's words, then the server's own.
pub fn error_block(error: &ReadError) -> AnyElement {
    let s = Theme::scaled;
    let (title, server) = match error {
        ReadError::NotARead(why) => ("workbench.shared.not_a_read", why.as_str()),
        ReadError::EndedEarly => ("workbench.shared.ended_early", ""),
        ReadError::Cancelled => ("workbench.shared.cancelled", ""),
        ReadError::Failed(why) => ("workbench.shared.failed", why.as_str()),
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(s(8.0)))
        .child(
            Icon::new(IconName::CircleX)
                .size(px(Theme::inline_icon_size()))
                .text_color(Theme::error()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(s(2.0)))
                .child(localization::text(title))
                .when(!server.trim().is_empty(), |d| {
                    d.child(
                        div()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(server.trim().to_string()),
                    )
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::super::{Surface, menu_groups};

    /// Boards has an item of its own in the Tools menu.
    #[test]
    fn every_surface_is_once_in_the_tools_menu() {
        let listed: Vec<_> = menu_groups().flat_map(|(_, surfaces)| surfaces).collect();
        for surface in Surface::ALL {
            let expected = usize::from(surface.is_released() && surface != Surface::Boards);
            let count = listed.iter().filter(|s| **s == surface).count();
            assert_eq!(count, expected, "{surface:?}");
        }
    }

    #[test]
    fn every_surface_opens_from_its_own_command() {
        for surface in Surface::ALL {
            assert_eq!(
                Surface::from_command(&surface.command_id()),
                surface.is_released().then_some(surface)
            );
        }
    }

    /// How a page keeps masked values to itself.
    enum Kept {
        /// Tests that send a marker through it: the file, below `client`, and
        /// the name.
        Tested(&'static [(&'static str, &'static str)]),
        /// It shows no value of a masked column, and why.
        NoValues(&'static str),
    }

    fn kept(surface: Surface) -> Kept {
        use Kept::{NoValues, Tested};
        match surface {
            Surface::AgentHub => NoValues("shows what agents asked and how much they read"),
            Surface::Privacy => NoValues("shows settings"),
            Surface::PgCockpit => Tested(&[
                (
                    "crates/sqlly-services/src/pg_cockpit/map.rs",
                    "an_error_shows_no_masked_key",
                ),
                (
                    "crates/sqlly-services/src/pg_cockpit/tuning.rs",
                    "an_error_shows_no_masked_key_the_searches_were_given",
                ),
                (
                    "crates/sqlly-services/src/pg_cockpit/policies.rs",
                    "an_error_of_a_policy_shows_no_stored_value",
                ),
            ]),
            Surface::AuditTrail => NoValues("shows the log of statements, no result"),
            Surface::Vault => NoValues("reads no database"),
            Surface::Team => Tested(&[(
                "apps/cli/tests/team_viewer_cli.rs",
                "a_link_shows_no_masked_value_in_a_row_or_an_error",
            )]),
            Surface::TeamServers => NoValues("shows shared connections, reads no table"),
            Surface::Sync => Tested(&[
                (
                    "crates/sqlly-services/src/sync_job/run_tests.rs",
                    "a_masked_column_is_never_copied_and_never_called_a_match",
                ),
                (
                    "crates/sqlly-services/src/sync_job/run_tests.rs",
                    "an_error_does_not_quote_a_masked_column_the_statement_leaves_out",
                ),
            ]),
            Surface::StagedImport => NoValues("shows the file of the user, and only inserts"),
            Surface::Drift | Surface::Dictionary => NoValues("read the server's catalog"),
            Surface::Spend => NoValues("reads the warehouse's records of its queries"),
            Surface::Lakehouse => Tested(&[
                (
                    "crates/sqlly-services/src/lakehouse/session/tests.rs",
                    "an_extract_is_masked_before_it_is_stored",
                ),
                (
                    "crates/sqlly-services/src/lakehouse/session/tests.rs",
                    "an_error_does_not_quote_a_masked_value",
                ),
            ]),
            Surface::Publish => Tested(&[(
                "crates/sqlly-services/src/publish/tests.rs",
                "a_masked_column_stays_out_even_under_another_name",
            )]),
            Surface::Boards => Tested(&[
                (
                    "crates/sqlly-services/src/boards/run.rs",
                    "others_never_get_a_masked_column_under_another_name",
                ),
                (
                    "crates/sqlly-services/src/boards/run.rs",
                    "an_error_of_a_tile_quotes_no_masked_value",
                ),
            ]),
            Surface::StyleRules => NoValues("reads SQL files"),
            Surface::Refactor => NoValues("reads SQL files and the server's catalog"),
            Surface::Workload => Tested(&[(
                "crates/sqlly-services/src/workload/capture.rs",
                "an_error_shows_no_stored_value_of_a_masked_column",
            )]),
            Surface::Documents => Tested(&[(
                "apps/gpui/src/workbench/documents/model.rs",
                "a_server_error_about_a_hidden_field_is_not_repeated",
            )]),
            Surface::Queues => Tested(&[(
                "crates/sqlly-services/src/redis_queues/payload.rs",
                "values_stay_hidden_until_asked_and_rules_still_apply_after",
            )]),
            Surface::Jobs => Tested(&[
                (
                    "crates/sqlly-services/src/jobs/run_tests.rs",
                    "masked_values_are_not_in_a_message_or_the_history",
                ),
                (
                    "apps/cli/src/workbench_cmd/jobs/host.rs",
                    "a_job_marks_masked_columns_and_quotes_no_value_of_one",
                ),
            ]),
        }
    }

    /// A new page does not build until it is in `kept`, and a test named there
    /// cannot go away unnoticed.
    #[test]
    fn every_page_has_its_test_for_masked_values() {
        let client = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for surface in Surface::ALL {
            match kept(surface) {
                Kept::Tested(tests) => {
                    assert!(!tests.is_empty(), "{surface:?}");
                    for (file, name) in tests {
                        let source = std::fs::read_to_string(client.join(file)).expect(file);
                        assert!(source.contains(&format!("fn {name}(")), "{file}: {name}");
                    }
                }
                Kept::NoValues(why) => assert!(!why.is_empty(), "{surface:?}"),
            }
        }
    }
}
