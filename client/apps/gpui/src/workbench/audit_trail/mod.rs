//! The audit log: its newest entries, a check of the whole chain, copies as
//! files, the systems it is sent to, and the Production rules.

mod settings;
mod verdict;

use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::audit_trail::export::{self, Exported, Filter, Format, Page};
use sqlly_services::audit_trail::forward::{self, Status, Target};
use sqlly_services::audit_trail::rules::Rules;
use sqlly_services::audit_trail::verify::{self, Anchor, Verification};
use sqlly_services::audit_trail::{AuditAction, AuditEntry, AuditError, Head, Trail};
use sqlly_services::tool_read::{ReadError, ToolTable};

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization::{deferred, format, input_placeholder, message, select_labels, text};
use crate::theme::Theme;
use settings::Settings;

/// Entries the list shows; the export has them all.
const SHOWN: usize = 1_000;

pub fn build(_: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| AuditTrail::new(window, cx)).into()
}

struct Log {
    head: Option<Head>,
    size_bytes: u64,
    page: Page,
    delivery: Delivery,
}

/// How far each copy of the log is.
#[derive(Debug, PartialEq, Eq)]
struct Delivery {
    /// The newest entry there is to send.
    newest: u64,
    targets: Vec<(Target, Status)>,
}

impl Delivery {
    fn read(trail: &Trail) -> Result<Self, AuditError> {
        Ok(Self {
            newest: trail.read_head()?.map_or(0, |head| head.seq),
            targets: forward::load_targets(trail)?
                .into_iter()
                .map(|target| {
                    let status = forward::status(trail, target.id);
                    (target, status)
                })
                .collect(),
        })
    }
}

impl Log {
    fn read(trail: &Trail, filter: &Filter) -> Result<Self, AuditError> {
        Ok(Self {
            head: trail.read_head()?.filter(|head| head.seq > 0),
            size_bytes: trail.size_bytes()?,
            page: export::newest(trail, filter, SHOWN)?,
            delivery: Delivery::read(trail)?,
        })
    }
}

/// How often the page looks how far the copies are.
const DELIVERY_EVERY: Duration = Duration::from_secs(3);

struct AuditTrail {
    trail: Trail,
    log: Load<Log>,
    grid: Option<Entity<SqllyDataTable>>,
    action: Entity<SelectState<Vec<String>>>,
    search: Entity<InputState>,
    /// A head noted down elsewhere, to check against.
    anchor: Entity<InputState>,
    check: Load<Verification>,
    /// How the last export or change ended.
    notice: Option<Result<String, String>>,
    settings: Settings,
    reading: Option<CancelOnDrop>,
    checking: Option<CancelOnDrop>,
    /// An export or a change; one at a time.
    working: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

/// Run blocking `work` off the UI thread.
fn off_thread<T: Send + 'static>(
    cx: &mut Context<AuditTrail>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(&mut AuditTrail, Result<T, ReadError>, &mut Context<AuditTrail>) + 'static,
) -> CancelOnDrop {
    let run = move |_| async move {
        tokio::task::spawn_blocking(work)
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            .map_err(ReadError::Failed)
    };
    kit::run_task(cx, run, done)
}

fn action_label(action: AuditAction) -> String {
    match action {
        AuditAction::Query => text("workbench.audit_trail.action_query"),
        AuditAction::Export => text("workbench.audit_trail.action_export"),
        AuditAction::Unmask => text("workbench.audit_trail.action_unmask"),
        AuditAction::AgentCall => text("workbench.audit_trail.action_agent_call"),
        AuditAction::Approval => text("workbench.audit_trail.action_approval"),
        AuditAction::Refusal => text("workbench.audit_trail.action_refusal"),
        AuditAction::Delivery => text("workbench.audit_trail.action_delivery"),
    }
}

impl AuditTrail {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let action = cx.new(|cx| {
            let labels = select_labels(window, cx, || {
                std::iter::once(text("workbench.audit_trail.every_action"))
                    .chain(AuditAction::ALL.map(action_label))
                    .collect()
            });
            SelectState::new(labels, Some(IndexPath::new(0)), window, cx)
        });
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(input_placeholder(
                window,
                cx,
                "workbench.audit_trail.search_placeholder",
            ))
        });
        let anchor = cx.new(|cx| {
            InputState::new(window, cx).placeholder(input_placeholder(
                window,
                cx,
                "workbench.audit_trail.head_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.read(cx);
                }
            }),
            // A new choice only re-reads when it differs from the last one.
            cx.observe(&action, |this, _, cx| {
                if this.wanted_action(cx) != this.settings.read_action {
                    this.read(cx);
                }
            }),
        ];
        let mut this = Self {
            trail: Trail::default_location(),
            log: Load::Idle,
            grid: None,
            action,
            search,
            anchor,
            check: Load::Idle,
            notice: None,
            settings: Settings::new(window, cx),
            reading: None,
            checking: None,
            working: None,
            _subscriptions: subscriptions,
        };
        this.read(cx);
        this.follow_delivery(cx);
        this
    }

    /// Entries go out in the background, so the page looks again while it is
    /// open.
    fn follow_delivery(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(DELIVERY_EVERY).await;
                let Ok(trail) = this.read_with(cx, |this, _| this.trail.clone()) else {
                    return;
                };
                let found = cx
                    .background_executor()
                    .spawn(async move { Delivery::read(&trail) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if let (Load::Ready(log), Ok(found)) = (&mut this.log, found)
                        && log.delivery != found
                    {
                        log.delivery = found;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn wanted_action(&self, cx: &App) -> Option<AuditAction> {
        let row = self.action.read(cx).selected_index(cx)?.row;
        AuditAction::ALL.get(row.checked_sub(1)?).copied()
    }

    fn filter(&self, cx: &App) -> Filter {
        Filter {
            action: self.wanted_action(cx),
            text: self.search.read(cx).value().to_string(),
            ..Filter::default()
        }
    }

    fn read(&mut self, cx: &mut Context<Self>) {
        let (trail, filter) = (self.trail.clone(), self.filter(cx));
        self.settings.read_action = filter.action;
        self.settings.origin = Rules::load_with_origin(&trail).1;
        self.log = Load::Loading;
        let work = move || Log::read(&trail, &filter).map_err(|e| e.to_string());
        self.reading = Some(off_thread(cx, work, |this, result, cx| {
            this.log = match result {
                Ok(log) => {
                    this.grid = kit::grid(&table(&log.page), cx);
                    Load::Ready(log)
                }
                Err(error) => {
                    this.grid = None;
                    Load::Error(error)
                }
            };
        }));
        cx.notify();
    }

    fn verify(&mut self, cx: &mut Context<Self>) {
        let noted = self.anchor.read(cx).value().trim().to_string();
        let anchor = match noted.as_str() {
            "" => None,
            noted => match noted.parse::<Anchor>() {
                Ok(anchor) => Some(anchor),
                Err(_) => {
                    self.notice = Some(Err(text("workbench.audit_trail.head_unreadable")));
                    cx.notify();
                    return;
                }
            },
        };
        let trail = self.trail.clone();
        self.notice = None;
        self.check = Load::Loading;
        let work = move || verify::verify(&trail, anchor.as_ref()).map_err(|e| e.to_string());
        self.checking = Some(off_thread(cx, work, |this, result, _| {
            this.check = match result {
                Ok(found) => Load::Ready(found),
                Err(error) => Load::Error(error),
            };
        }));
        cx.notify();
    }

    /// Run a change or an export; its words are shown when it ends. They come
    /// back untranslated: only the UI thread has the language.
    fn work(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> Result<Said, String> + Send + 'static,
    ) {
        self.notice = None;
        self.working = Some(off_thread(cx, work, |this, result, cx| {
            this.working = None;
            this.finish(result, cx);
        }));
        cx.notify();
    }

    fn finish(&mut self, result: Result<Said, ReadError>, cx: &mut Context<Self>) {
        let changed = result.is_ok();
        let said = result.map(|said| said.iter().map(message).collect::<Vec<_>>().join(" "));
        self.notice = Some(said.map_err(|e| match e {
            ReadError::Failed(why) => why,
            other => other.to_string(),
        }));
        if changed {
            self.read(cx);
        }
    }

    fn save(&mut self, how: Format, cx: &mut Context<Self>) {
        let name = format!("audit-log.{}", how.extension());
        let folder = crate::results::default_export_directory();
        let chosen = cx.prompt_for_new_path(&folder, Some(&name));
        let (trail, filter) = (self.trail.clone(), self.filter(cx));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.work(cx, move || write_copy(&trail, &filter, how, &path));
            });
        })
        .detach();
    }

    fn render_log(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let log = match &self.log {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(log) => log,
        };
        let head = log.head.as_ref().map(|head| {
            Anchor {
                seq: head.seq,
                hash: head.hash.clone(),
            }
            .to_string()
        });
        let entries = log.head.as_ref().map_or(0, |head| head.seq);
        let mut notes = Vec::new();
        if log.page.more {
            notes.push(format(
                "workbench.audit_trail.older_left_out",
                &[("count", SHOWN)],
            ));
        }
        if log.page.unreadable > 0 {
            notes.push(format(
                "workbench.audit_trail.unreadable",
                &[("count", log.page.unreadable)],
            ));
        }
        let filtered = !self.filter(cx).is_empty();
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                kit::card_row()
                    .child(kit::card(
                        text("workbench.audit_trail.entries"),
                        entries.to_string(),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        text("workbench.audit_trail.size"),
                        crate::background_tasks::human_bytes(log.size_bytes),
                        None,
                        None,
                    )),
            )
            .children(head.map(|head| {
                let copied = head.clone();
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(text("workbench.audit_trail.head")),
                    )
                    .child(
                        div()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .child(head),
                    )
                    .child(
                        Button::new("audit-copy-head")
                            .label(text("workbench.audit_trail.copy_head"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copied.clone(),
                                ));
                            }),
                    )
            }))
            .children(
                notes
                    .into_iter()
                    .map(|note| div().text_color(Theme::warning()).child(note)),
            )
            .child(match &self.grid {
                Some(grid) if !log.page.entries.is_empty() => div()
                    .h(px(s(360.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .child(grid.clone())
                    .into_any_element(),
                _ => div()
                    .text_color(Theme::text_dim())
                    .child(if filtered {
                        text("workbench.audit_trail.no_match")
                    } else {
                        text("workbench.audit_trail.empty")
                    })
                    .into_any_element(),
            })
            .into_any_element()
    }
}

/// What a finished job has to say, one message a sentence.
type Said = Vec<sqlly_core::DisplayMessage>;

/// Write the copy, then put the export itself on record.
fn write_copy(
    trail: &Trail,
    filter: &Filter,
    how: Format,
    path: &std::path::Path,
) -> Result<Said, String> {
    use std::io::Write as _;
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).map_err(failed)?);
    let done: Exported =
        export::export(trail, filter, how, &mut file).map_err(|e| e.to_string())?;
    file.flush().map_err(failed)?;
    trail
        .append(
            AuditEntry::new(AuditAction::Export)
                .subject(format!("Audit log to {}", path.display()))
                .rows(done.entries),
        )
        .map_err(|e| e.to_string())?;
    let mut said = vec![deferred(
        "workbench.audit_trail.exported",
        &[
            ("count", done.entries.to_string()),
            ("path", path.display().to_string()),
        ],
    )];
    if done.unreadable > 0 {
        said.push(deferred(
            "workbench.audit_trail.unreadable",
            &[("count", done.unreadable)],
        ));
    }
    Ok(said)
}

fn table(page: &Page) -> ToolTable {
    let column = |name: String, data_type: &str| ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: true,
    };
    let words = |text: &Option<String>| text.clone().map_or(CellValue::Null, CellValue::String);
    let number = |n: u64| CellValue::I64(i64::try_from(n).unwrap_or(i64::MAX));
    ToolTable {
        columns: vec![
            column(text("workbench.audit_trail.column_number"), "bigint"),
            column(text("workbench.audit_trail.column_time"), "text"),
            column(text("workbench.audit_trail.column_action"), "text"),
            column(text("workbench.audit_trail.column_who"), "text"),
            column(text("workbench.audit_trail.column_connection"), "text"),
            column(text("workbench.audit_trail.column_database"), "text"),
            column(text("workbench.audit_trail.column_subject"), "text"),
            column(text("workbench.audit_trail.column_reason"), "text"),
            column(text("workbench.audit_trail.column_rows"), "bigint"),
            column(text("workbench.audit_trail.column_sql"), "text"),
        ],
        rows: page
            .entries
            .iter()
            .map(|sealed| {
                let e = &sealed.entry;
                vec![
                    number(sealed.seq),
                    CellValue::String(e.at.format("%Y-%m-%d %H:%M:%S").to_string()),
                    CellValue::String(action_label(e.action)),
                    CellValue::String(e.actor.clone()),
                    words(&e.connection_name),
                    words(&e.database),
                    words(&e.subject),
                    words(&e.reason),
                    e.rows.map_or(CellValue::Null, number),
                    words(&e.sql_redacted),
                ]
            })
            .collect(),
        truncated: page.more,
    }
}

impl Render for AuditTrail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let busy = self.working.is_some();
        let row = || {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(s(8.0)))
        };
        kit::page(
            "audit-trail",
            text("workbench.audit_trail.tab_title"),
            text("workbench.audit_trail.summary"),
        )
        .child(
            div()
                .text_color(Theme::text_dim())
                .child(text("workbench.audit_trail.what_it_proves")),
        )
        .children(self.notice.as_ref().map(|notice| match notice {
            Ok(said) => div().text_color(Theme::success()).child(said.clone()),
            Err(why) => div().text_color(Theme::error()).child(why.clone()),
        }))
        .child(
            row()
                .child(div().w(px(s(200.0))).child(Select::new(&self.action)))
                .child(div().w(px(s(260.0))).child(Input::new(&self.search)))
                .child(
                    Button::new("audit-refresh")
                        .label(text("workbench.audit_trail.refresh"))
                        .loading(self.log.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.read(cx))),
                )
                .child(
                    Button::new("audit-export-csv")
                        .label(text("workbench.audit_trail.export_csv"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save(Format::Csv, cx))),
                )
                .child(
                    Button::new("audit-export-jsonl")
                        .label(text("workbench.audit_trail.export_jsonl"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save(Format::JsonLines, cx))),
                ),
        )
        .child(self.render_log(cx))
        .child(settings::heading(text(
            "workbench.audit_trail.verify_title",
        )))
        .child(
            row()
                .child(div().w(px(s(420.0))).child(Input::new(&self.anchor)))
                .child(
                    Button::new("audit-verify")
                        .primary()
                        .label(text("workbench.audit_trail.verify"))
                        .loading(self.check.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.verify(cx))),
                ),
        )
        .children(match &self.check {
            Load::Idle => None,
            Load::Loading => Some(kit::loading()),
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(found) => Some(verdict::render(found)),
        })
        .child(self.render_targets(cx))
        .child(self.render_rules(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn the_page_follows_what_was_sent(cx: &mut gpui::TestAppContext) {
        // The page reads the log on a thread of its own.
        cx.dispatcher.allow_parking();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path().join("log"));
        let add = || {
            trail
                .append(AuditEntry::new(AuditAction::Export).subject("a"))
                .unwrap()
        };
        add();
        let (page, cx) = cx.add_window_view(AuditTrail::new);
        page.update(cx, |page, _| {
            page.trail = trail.clone();
            page.reading = None;
            page.log = Load::Ready(Log::read(&trail, &Filter::default()).unwrap());
        });
        add();
        cx.executor()
            .advance_clock(DELIVERY_EVERY + Duration::from_millis(1));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let Load::Ready(log) = &page.log else {
                panic!("the log is there");
            };
            assert_eq!(log.delivery.newest, 2);
        });
    }

    #[test]
    fn a_copy_holds_every_entry_and_is_recorded_after() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path().join("log"));
        for name in ["a", "b"] {
            trail
                .append(AuditEntry::new(AuditAction::Export).subject(name))
                .unwrap();
        }
        let out = dir.path().join("copy.jsonl");
        write_copy(&trail, &Filter::default(), Format::JsonLines, &out).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2);
        let page = export::newest(&trail, &Filter::default(), 10).unwrap();
        assert_eq!(page.entries[0].entry.rows, Some(2));
        let log = Log::read(&trail, &Filter::default()).unwrap();
        let file = trail.dir().join("trail-000001.jsonl");
        assert_eq!(log.size_bytes, std::fs::metadata(file).unwrap().len());
        let shown = table(&page);
        assert_eq!(shown.rows.len(), 3);
        assert!(
            shown
                .rows
                .iter()
                .all(|row| row.len() == shown.columns.len())
        );
    }
}
