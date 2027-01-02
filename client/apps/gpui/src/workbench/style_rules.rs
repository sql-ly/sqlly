//! Edits a team's SQL style file with a live preview: the file on one side,
//! a sample on the other, and what the rules and the layout make of it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, Render, Subscription, Task, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{InputEvent, Textarea, TextareaState};
use gpui_component::{Disableable, Sizable};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_intel::style_rules::{
    FILE_NAME, Finding, FixKind, FormatCheck, Lines, LintInput, NotChecked, Rule, Severity,
    StyleError, StyleFile, check_format, lint, set_rule_level, sqlfluff, starter,
};
use sqlly_lang::sqlformat::SqlDialect;
use sqlly_services::tool_read::ToolTable;

use super::{WorkbenchContext, kit};
use crate::editor::style_lint::{finding_text, gaps, rule_text, style_error_text};
use crate::form_controls::labeled_row;
use crate::localization::{format, text};
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// Long enough that typing does not check every letter.
const DEBOUNCE: Duration = Duration::from_millis(150);

const SAMPLE: &str = "select o.id, o.total * 1.2, c.name customer
from orders o, customers c
where o.customer_id = c.id and o.closed_at = null
order by 2;
";

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| StyleRules::new(&ctx, window, cx)).into()
}

/// What the style makes of the sample.
struct Checked {
    style: Result<StyleFile, StyleError>,
    findings: Vec<Finding>,
    not_checked: Vec<NotChecked>,
    skipped: Vec<Rule>,
    format: Option<FormatCheck>,
}

/// A line under the buttons: what the last action did.
enum Note {
    Done(String),
    Failed(String),
}

struct StyleRules {
    source: Entity<TextareaState>,
    sample: Entity<TextareaState>,
    preview: Entity<TextareaState>,
    /// Where the file is, once it has been opened or saved.
    path: Option<PathBuf>,
    /// The text as it is on disk.
    saved: String,
    note: Option<Note>,
    /// Settings an import could not carry over.
    left_out: Vec<String>,
    checked: Option<Checked>,
    grid: Option<Entity<SqllyDataTable>>,
    check: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl StyleRules {
    fn new(ctx: &WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let first = starter(dialect_of(ctx));
        let area = |value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                TextareaState::new(window, cx)
                    .soft_wrap(false)
                    .default_value(value)
            })
        };
        let source = area(first.clone(), window, cx);
        let sample = area(SAMPLE.to_string(), window, cx);
        let preview = area(String::new(), window, cx);
        let subscriptions = [&source, &sample]
            .into_iter()
            .map(|state| {
                cx.subscribe_in(
                    state,
                    window,
                    |this: &mut Self, _, event: &InputEvent, window, cx| {
                        if let InputEvent::Change = event {
                            this.schedule(window, cx);
                            cx.notify();
                        }
                    },
                )
            })
            .collect();
        let mut this = Self {
            source,
            sample,
            preview,
            path: None,
            saved: first,
            note: None,
            left_out: Vec::new(),
            checked: None,
            grid: None,
            check: None,
            _subscriptions: subscriptions,
        };
        this.schedule(window, cx);
        this
    }

    fn source_text(&self, cx: &App) -> String {
        self.source.read(cx).value().to_string()
    }

    fn unsaved(&self, cx: &App) -> bool {
        self.source_text(cx) != self.saved
    }

    fn set_source(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        self.source
            .update(cx, |state, cx| state.set_value(value, window, cx));
        self.schedule(window, cx);
        cx.notify();
    }

    /// Checks the sample again shortly; a newer call replaces this one.
    fn schedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.check = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let Ok((style, sample)) = this.update(cx, |this, cx| {
                (
                    this.source_text(cx),
                    this.sample.read(cx).value().to_string(),
                )
            }) else {
                return;
            };
            let work = sample.clone();
            let checked = cx
                .background_executor()
                .spawn(async move { check(&style, &work) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.show(checked, &sample, window, cx);
            })
            .ok();
        }));
    }

    fn show(
        &mut self,
        checked: Checked,
        sample: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let laid_out = match &checked.format {
            Some(FormatCheck::Differs(out)) => out.clone(),
            _ => sample.to_string(),
        };
        self.preview
            .update(cx, |state, cx| state.set_value(laid_out, window, cx));
        self.grid = (!checked.findings.is_empty())
            .then(|| kit::grid(&findings_table(&checked.findings, sample), cx))
            .flatten();
        self.checked = Some(checked);
        cx.notify();
    }

    fn set_level(
        &mut self,
        rule: Rule,
        level: Option<Severity>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match set_rule_level(&self.source_text(cx), rule, level) {
            Some(changed) => {
                self.note = None;
                self.set_source(changed, window, cx);
            }
            None => {
                self.note = Some(Note::Failed(text("workbench.style_rules.edit_by_hand")));
                cx.notify();
            }
        }
    }

    // ── Files ──────────────────────────────────────────────────────────

    fn pick(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, PathBuf, std::io::Result<String>, &mut Window, &mut Context<Self>)
        + 'static,
    ) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            crate::sandbox_access::remember(&path);
            let from = path.clone();
            let read = cx
                .background_executor()
                .spawn(async move { std::fs::read_to_string(from) })
                .await;
            this.update_in(cx, |this, window, cx| {
                done(this, path, read, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs `go`, which replaces the text, after asking when it is not saved.
    fn replacing(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        go: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        if !self.unsaved(cx) {
            go(self, window, cx);
            return;
        }
        let question = text("workbench.style_rules.replace_question");
        let (yes, no) = (
            text("workbench.style_rules.replace_confirm"),
            text("workbench.style_rules.replace_cancel"),
        );
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &question,
            None,
            &[
                gpui::PromptButton::new(&yes),
                gpui::PromptButton::cancel(&no),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, go).ok();
            }
        })
        .detach();
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = text("workbench.style_rules.open_prompt");
        self.pick(
            prompt,
            window,
            cx,
            |this, path, read, window, cx| match read {
                Ok(content) => {
                    this.path = Some(path);
                    this.note = None;
                    this.left_out.clear();
                    this.saved.clone_from(&content);
                    this.set_source(content, window, cx);
                }
                Err(e) => this.note = Some(failed(&path, &e)),
            },
        );
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = text("workbench.style_rules.import_prompt");
        self.pick(prompt, window, cx, |this, path, read, window, cx| {
            let content = match read {
                Ok(content) => content,
                Err(e) => {
                    this.note = Some(failed(&path, &e));
                    return;
                }
            };
            let Some(import) = sqlfluff::import(&content) else {
                this.note = Some(Note::Failed(text(
                    "workbench.style_rules.import_not_sqlfluff",
                )));
                return;
            };
            this.left_out = import
                .left_out
                .iter()
                .map(|left| {
                    let why = text(match left.reason {
                        sqlfluff::Reason::NoMatch => "workbench.style_rules.left_out.no_match",
                        sqlfluff::Reason::WholeFile => "workbench.style_rules.left_out.whole_file",
                        sqlfluff::Reason::Value => "workbench.style_rules.left_out.bad_value",
                    });
                    format!("{}: {why}", left.setting.replace('\n', " "))
                })
                .collect();
            this.note = Some(Note::Done(text("workbench.style_rules.imported")));
            this.set_source(import.style, window, cx);
        });
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.path.clone() {
            self.write(path, cx);
            return;
        }
        let folder = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let picked = cx.prompt_for_new_path(&folder, Some(FILE_NAME));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            crate::sandbox_access::remember(&path);
            this.update(cx, |this, cx| {
                // The system's own dialog asked before replacing a file.
                this.saved = std::fs::read_to_string(&path).unwrap_or_default();
                this.write(path, cx);
            })
            .ok();
        })
        .detach();
    }

    fn write(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let content = self.source_text(cx);
        // Someone else may have changed the file, by hand or with git.
        let on_disk = std::fs::read_to_string(&path);
        if on_disk
            .as_ref()
            .is_ok_and(|disk| *disk != self.saved && *disk != content)
        {
            self.note = Some(Note::Failed(text("workbench.style_rules.changed_on_disk")));
            cx.notify();
            return;
        }
        self.note = Some(match write_whole(&path, &content) {
            Ok(()) => {
                self.saved = content;
                let shown = path.display().to_string();
                self.path = Some(path);
                Note::Done(format("workbench.style_rules.saved", &[("path", &shown)]))
            }
            Err(e) => failed(&path, &e),
        });
        cx.notify();
    }

    // ── Pieces ─────────────────────────────────────────────────────────

    fn buttons(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let unsaved = self.path.is_none() || self.unsaved(cx);
        let place = match &self.path {
            Some(path) => path.display().to_string(),
            None => text("workbench.style_rules.not_saved_yet"),
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                Button::new("style-rules-save")
                    .primary()
                    .small()
                    .disabled(!unsaved)
                    .label(text("workbench.style_rules.save"))
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            )
            .child(
                Button::new("style-rules-open")
                    .small()
                    .label(text("workbench.style_rules.open"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.replacing(window, cx, Self::open)),
                    ),
            )
            .child(
                Button::new("style-rules-import")
                    .small()
                    .label(text("workbench.style_rules.import"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.replacing(window, cx, Self::import)),
                    ),
            )
            .child(div().text_color(Theme::text_dim()).child(place))
            .into_any_element()
    }

    fn notes(&self) -> Vec<AnyElement> {
        let line =
            |color, message: String| div().text_color(color).child(message).into_any_element();
        let mut out = Vec::new();
        match &self.note {
            Some(Note::Done(message)) => out.push(line(Theme::success(), message.clone())),
            Some(Note::Failed(message)) => out.push(line(Theme::error(), message.clone())),
            None => {}
        }
        if let Some(Checked {
            style: Err(error), ..
        }) = &self.checked
        {
            out.push(line(Theme::error(), style_error_text(error)));
        }
        if !self.left_out.is_empty() {
            out.push(line(
                Theme::warning(),
                text("workbench.style_rules.left_out.title"),
            ));
            out.extend(
                self.left_out
                    .iter()
                    .map(|left| line(Theme::text_dim(), left.clone())),
            );
        }
        out
    }

    fn area(label: String, state: &Entity<TextareaState>, readonly: bool) -> AnyElement {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(s(320.0)))
            .gap(px(s(4.0)))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(label.clone()),
            )
            .child(
                Textarea::new(state)
                    .aria_label(label)
                    .readonly(readonly)
                    .font_family(Theme::editor_font_family())
                    .h(px(s(280.0))),
            )
            .into_any_element()
    }

    /// How the sample came out: findings, then everything not checked.
    fn result(&self) -> AnyElement {
        let s = Theme::scaled;
        let column = div().flex().flex_col().gap(px(s(6.0)));
        let Some(checked) = &self.checked else {
            return column.child(kit::loading()).into_any_element();
        };
        if checked.style.is_err() {
            return column
                .child(text("workbench.style_rules.fix_the_file_first"))
                .into_any_element();
        }
        let dim = |message: String| div().text_color(Theme::text_dim()).child(message);
        let layout = match &checked.format {
            None => Some(text("workbench.style_rules.no_format_section")),
            Some(FormatCheck::Declined(_)) => Some(text("workbench.style_rules.not_formatted")),
            _ => None,
        };
        column
            .children(layout.map(dim))
            .map(|d| match &self.grid {
                Some(grid) => d.child(div().h(px(s(220.0))).child(grid.clone())),
                None => d.child(dim(text("workbench.style_rules.no_findings"))),
            })
            .children(gaps(&checked.not_checked).into_iter().map(dim))
            .when(!checked.skipped.is_empty(), |d| {
                let rules: Vec<&str> = checked.skipped.iter().map(|r| r.id()).collect();
                d.child(dim(format(
                    "workbench.style_rules.skipped",
                    &[("rules", &rules.join(", "))],
                )))
            })
            .into_any_element()
    }

    fn rules(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(Checked {
            style: Ok(style), ..
        }) = &self.checked
        else {
            return div().into_any_element();
        };
        let levels = [
            (None, text("workbench.style_rules.level.off")),
            (
                Some(Severity::Info),
                text("workbench.style_rules.level.info"),
            ),
            (
                Some(Severity::Warning),
                text("workbench.style_rules.level.warning"),
            ),
            (
                Some(Severity::Error),
                text("workbench.style_rules.level.error"),
            ),
        ];
        let rows: Vec<AnyElement> = Rule::ALL
            .iter()
            .map(|&rule| {
                let view = cx.entity();
                let mut note = rule.id().to_string();
                match rule.fix_kind() {
                    FixKind::Safe => {
                        note =
                            format!("{note} · {}", text("workbench.style_rules.fixed_by_itself"));
                    }
                    FixKind::Suggestion => {
                        note = format!("{note} · {}", text("workbench.style_rules.suggests_a_fix"));
                    }
                    FixKind::None => {}
                }
                if rule.needs_schema() {
                    note = format!("{note} · {}", text("workbench.style_rules.needs_a_schema"));
                }
                labeled_row(
                    div().flex().flex_col().child(rule_text(rule)).child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(note),
                    ),
                    segmented_control(
                        rule.id(),
                        levels.clone(),
                        style.rules().level(rule),
                        move |level, window, cx| {
                            view.update(cx, |this, cx| this.set_level(rule, level, window, cx));
                        },
                    ),
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(text("workbench.style_rules.rules_title")),
            )
            .children(rows)
            .into_any_element()
    }
}

impl Render for StyleRules {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let row = || div().flex().flex_wrap().gap(px(s(12.0)));
        kit::page(
            "style-rules",
            text("workbench.style_rules.title"),
            text("workbench.style_rules.summary"),
        )
        .child(self.buttons(cx))
        .children(self.notes())
        .child(
            row()
                .child(Self::area(
                    text("workbench.style_rules.style_file"),
                    &self.source,
                    false,
                ))
                .child(Self::area(
                    text("workbench.style_rules.sample"),
                    &self.sample,
                    false,
                ))
                .child(Self::area(
                    text("workbench.style_rules.sample_formatted"),
                    &self.preview,
                    true,
                )),
        )
        .child(self.result())
        .child(self.rules(cx))
    }
}

/// Replaces the file in one step; a link keeps pointing at it. The Mac App
/// Store edition may write only the file that was picked, not one beside it.
fn write_whole(path: &Path, content: &str) -> std::io::Result<()> {
    if crate::distribution::is_app_store() {
        return std::fs::write(path, content);
    }
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    crate::fs_safe::write_document_atomic(&target, content.as_bytes())
}

fn failed(path: &Path, error: &std::io::Error) -> Note {
    Note::Failed(format(
        "workbench.style_rules.file_failed",
        &[
            ("path", &path.display().to_string()),
            ("why", &error.to_string()),
        ],
    ))
}

fn dialect_of(ctx: &WorkbenchContext) -> SqlDialect {
    use sqlly_lang::sqlmodel::{DatabaseType, Dialect};
    let Some(db) = ctx.profile.as_ref().map(|p| p.database_type) else {
        return SqlDialect::AutoDetect;
    };
    if !db.speaks_sql() {
        return SqlDialect::AutoDetect;
    }
    match (db, db.family()) {
        (DatabaseType::Access | DatabaseType::DuckDb | DatabaseType::Spanner, _) => {
            SqlDialect::AutoDetect
        }
        (DatabaseType::BigQuery, _) => SqlDialect::Bigquery,
        (DatabaseType::ClickHouse, _) => SqlDialect::ClickHouse,
        (DatabaseType::Databricks, _) => SqlDialect::Databricks,
        (DatabaseType::Redshift, _) => SqlDialect::Redshift,
        (DatabaseType::Snowflake, _) => SqlDialect::Snowflake,
        (DatabaseType::Oracle, _) => SqlDialect::Oracle,
        (_, Dialect::SqlServer) => SqlDialect::Tsql,
        (_, Dialect::Postgres) => SqlDialect::Postgresql,
        (_, Dialect::MySql) => SqlDialect::Mysql,
        (_, Dialect::Sqlite) => SqlDialect::Sqlite,
        _ => SqlDialect::AutoDetect,
    }
}

/// Off the UI thread, so it returns facts and no words.
fn check(style: &str, sample: &str) -> Checked {
    let style = StyleFile::parse(style);
    let Ok(file) = &style else {
        return Checked {
            style,
            findings: Vec::new(),
            not_checked: Vec::new(),
            skipped: Vec::new(),
            format: None,
        };
    };
    let own = file.for_path("sample.sql");
    let report = lint(LintInput {
        text: sample,
        dialect: own.dialect,
        rules: &own.rules,
        schema: None,
    });
    let format = own.format.as_ref().map(|f| check_format(sample, f));
    Checked {
        style,
        findings: report.findings,
        not_checked: report.not_checked,
        skipped: report.skipped,
        format,
    }
}

fn findings_table(findings: &[Finding], sample: &str) -> ToolTable {
    let lines = Lines::new(sample);
    let column = |name: String, data_type: &str| ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: false,
    };
    ToolTable {
        columns: vec![
            column(text("workbench.style_rules.column.line"), "int"),
            column(text("workbench.style_rules.column.level"), "text"),
            column(text("workbench.style_rules.column.rule"), "text"),
            column(text("workbench.style_rules.column.message"), "text"),
        ],
        rows: findings
            .iter()
            .map(|f| {
                vec![
                    CellValue::I64(lines.line(f.start) as i64 + 1),
                    CellValue::String(text(match f.severity {
                        Severity::Info => "workbench.style_rules.level.info",
                        Severity::Warning => "workbench.style_rules.level.warning",
                        Severity::Error => "workbench.style_rules.level.error",
                    })),
                    CellValue::String(f.rule.id().to_string()),
                    CellValue::String(finding_text(f)),
                ]
            })
            .collect(),
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sample_shows_findings_and_a_new_layout() {
        let checked = check(&starter(SqlDialect::Postgresql), SAMPLE);
        assert!(checked.style.is_ok());
        for rule in [
            Rule::ImplicitJoin,
            Rule::NullComparison,
            Rule::ColumnAliasAs,
            Rule::PositionalReference,
        ] {
            assert!(checked.findings.iter().any(|f| f.rule == rule), "{rule:?}");
        }
        assert!(matches!(checked.format, Some(FormatCheck::Differs(_))));
        assert_eq!(
            findings_table(&checked.findings, SAMPLE).rows.len(),
            checked.findings.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_link_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("team.yml");
        let link = dir.path().join(FILE_NAME);
        std::fs::write(&real, "version: 1\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_whole(&link, "rules:\n").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "rules:\n");
    }

    #[test]
    fn a_mistake_in_the_file_gives_no_result_for_the_sample() {
        let checked = check("rules:\n  nope: error\n", SAMPLE);
        assert_eq!(checked.style.as_ref().unwrap_err().line, Some(2));
        assert!(checked.findings.is_empty());
        assert!(checked.format.is_none());
    }
}
