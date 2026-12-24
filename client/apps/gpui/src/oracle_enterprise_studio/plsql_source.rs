//! The studio's PL/SQL source view: the outline of one stored package,
//! procedure or function, the differences between a package's specification
//! and body, and a test script for the selected routine.

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_core::{CellValue, DatabaseType, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_intel::query::oracle_plsql::{
    PackageOutlineEntry, ParityDifference, ParityIssue, ParityProblem, PlsqlHarnessTarget,
    PlsqlMember, PlsqlMemberKind, PlsqlParamMode, PlsqlUnit, PlsqlUnitKind,
    check_package_spec_body_parity, generate_plsql_test_harness_for, package_outline,
    parse_plsql_outline, plsql_name_key,
};
use sqlly_services::oracle_enterprise::{plsql_arguments_sql, plsql_source_sql};

use crate::localization::{format, text};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent, ToolQuerySet};

/// Source lines read for one object. Oracle's own largest packages stay well
/// below it.
const MAX_SOURCE_LINES: usize = 200_000;

/// The object picked in the list, named as the dictionary names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceObject {
    pub owner: String,
    pub name: String,
    pub object_type: String,
}

/// What reading a package's body told about its agreement with the
/// specification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Parity {
    /// A standalone routine has nothing to compare.
    NotAPackage,
    NoBody,
    NoSpec,
    Wrapped,
    Checked(Vec<ParityIssue>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedSource {
    outline: Vec<PackageOutlineEntry>,
    parity: Parity,
    wrapped: bool,
    current_schema: String,
    truncated: bool,
}

enum State {
    Idle,
    Loading,
    /// The query ran, but the login sees no source for the object.
    NoSource,
    Failed(String),
    Loaded(LoadedSource),
}

impl EventEmitter<ToolDialogEvent> for PlsqlSourceView {}

pub(super) struct PlsqlSourceView {
    context: ToolDialogContext,
    object: Option<SourceObject>,
    state: State,
    generation: u64,
    scripting: bool,
    grid: Option<Entity<SqllyDataTable>>,
    chrome_revision: u64,
    _grid_watch: Option<Subscription>,
}

fn cell_text(row: &[CellValue], idx: usize) -> &str {
    match row.get(idx) {
        Some(CellValue::String(value)) => value,
        _ => "",
    }
}

/// Joins `ALL_SOURCE` rows back into source and reads the outline from it.
fn load_source(rows: &[Vec<CellValue>], truncated: bool) -> Option<LoadedSource> {
    let mut main = String::new();
    let mut body = String::new();
    for row in rows {
        let into = if cell_text(row, 0) == "PACKAGE BODY" {
            &mut body
        } else {
            &mut main
        };
        into.push_str(cell_text(row, 1));
    }
    let first = |source: &str| parse_plsql_outline(source).into_iter().next();
    let (main, body) = (first(&main), first(&body));
    let any = main.as_ref().or(body.as_ref())?;
    let is_package = matches!(
        any.kind,
        PlsqlUnitKind::PackageSpec | PlsqlUnitKind::PackageBody
    );
    let wrapped = |unit: &Option<PlsqlUnit>| unit.as_ref().is_some_and(|u| u.wrapped);
    let parity = match (&main, &body) {
        _ if !is_package => Parity::NotAPackage,
        (Some(spec), Some(body)) if !spec.wrapped && !body.wrapped => {
            // A cut-off body would report members it does have as missing.
            if truncated {
                Parity::NotAPackage
            } else {
                Parity::Checked(check_package_spec_body_parity(spec, body))
            }
        }
        (Some(_), Some(_)) => Parity::Wrapped,
        (Some(_), None) => Parity::NoBody,
        (None, _) => Parity::NoSpec,
    };
    let outline = match &main {
        Some(unit) if !is_package && !unit.wrapped => vec![PackageOutlineEntry {
            member: PlsqlMember {
                kind: if unit.kind == PlsqlUnitKind::Function {
                    PlsqlMemberKind::Function
                } else {
                    PlsqlMemberKind::Procedure
                },
                name: unit.name.clone(),
                params: unit.params.clone(),
                return_type: unit.return_type.clone(),
                definition: None,
                has_body: true,
                pipelined: unit.pipelined,
                start: unit.start,
                end: unit.end,
                line: unit.line,
            },
            public: true,
            spec_line: Some(unit.line),
            body_line: None,
        }],
        _ if !is_package => Vec::new(),
        _ => package_outline(main.as_ref(), body.as_ref()),
    };
    Some(LoadedSource {
        outline,
        parity,
        wrapped: wrapped(&main) || (main.is_none() && wrapped(&body)),
        current_schema: rows
            .first()
            .map(|row| cell_text(row, 2).to_string())
            .unwrap_or_default(),
        truncated,
    })
}

fn kind_keyword(kind: PlsqlMemberKind) -> &'static str {
    match kind {
        PlsqlMemberKind::Procedure => "PROCEDURE",
        PlsqlMemberKind::Function => "FUNCTION",
        PlsqlMemberKind::Cursor => "CURSOR",
        PlsqlMemberKind::Type => "TYPE",
        PlsqlMemberKind::Exception => "EXCEPTION",
        PlsqlMemberKind::Constant => "CONSTANT",
        PlsqlMemberKind::Variable => "VARIABLE",
    }
}

fn params_text(member: &PlsqlMember) -> String {
    member
        .params
        .iter()
        .map(|p| {
            let mode = match p.mode {
                PlsqlParamMode::In => String::new(),
                other => format!("{} ", other.as_sql()),
            };
            let default = p
                .default_expr
                .as_ref()
                .map(|d| format!(" := {d}"))
                .unwrap_or_default();
            format!("{} {mode}{}{default}", p.name, p.data_type)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn outline_set(outline: &[PackageOutlineEntry]) -> ToolQuerySet {
    let column = |name: String, data_type: &str| ResultColumn {
        name,
        data_type: data_type.into(),
        nullable: true,
    };
    let line = |value: Option<usize>| value.map_or(CellValue::Null, |n| CellValue::I64(n as i64));
    ToolQuerySet {
        columns: vec![
            column(text("oracle_studio.outline.columns.kind"), "varchar"),
            column(text("oracle_studio.outline.columns.name"), "varchar"),
            column(text("oracle_studio.outline.columns.parameters"), "varchar"),
            column(text("oracle_studio.outline.columns.data_type"), "varchar"),
            column(text("oracle_studio.outline.columns.visibility"), "varchar"),
            column(text("oracle_studio.outline.columns.line"), "int"),
            column(text("oracle_studio.outline.columns.body_line"), "int"),
        ],
        rows: outline
            .iter()
            .map(|entry| {
                let member = &entry.member;
                vec![
                    CellValue::String(kind_keyword(member.kind).into()),
                    CellValue::String(member.name.clone()),
                    CellValue::String(params_text(member)),
                    member
                        .return_type
                        .clone()
                        .or_else(|| member.definition.clone())
                        .map_or(CellValue::Null, CellValue::String),
                    CellValue::String(if entry.public {
                        text("oracle_studio.outline.visibility.public")
                    } else {
                        text("oracle_studio.outline.visibility.private")
                    }),
                    line(entry.spec_line),
                    line(entry.body_line),
                ]
            })
            .collect(),
    }
}

fn issue_text(issue: &ParityIssue) -> String {
    let kind = kind_keyword(issue.kind);
    let line = issue.spec_line.to_string();
    let body_line = issue.body_line.unwrap_or_default().to_string();
    let name = issue.name.as_str();
    let ParityProblem::Mismatch(difference) = &issue.problem else {
        return format(
            "oracle_studio.outline.parity.missing",
            &[("kind", kind), ("name", name), ("line", &line)],
        );
    };
    let difference = match difference {
        ParityDifference::ParamCount { spec, body } => format(
            "oracle_studio.outline.parity.param_count",
            &[("spec", &spec.to_string()), ("body", &body.to_string())],
        ),
        ParityDifference::ParamName {
            position,
            spec,
            body,
        } => format(
            "oracle_studio.outline.parity.param_name",
            &[
                ("position", &position.to_string()),
                ("spec", spec),
                ("body", body),
            ],
        ),
        ParityDifference::ParamMode { param, spec, body } => format(
            "oracle_studio.outline.parity.param_mode",
            &[
                ("param", param.as_str()),
                ("spec", spec.as_sql()),
                ("body", body.as_sql()),
            ],
        ),
        ParityDifference::ParamType { param, spec, body } => format(
            "oracle_studio.outline.parity.param_type",
            &[("param", param), ("spec", spec), ("body", body)],
        ),
        ParityDifference::ReturnType { spec, body } => format(
            "oracle_studio.outline.parity.return_type",
            &[("spec", spec), ("body", body)],
        ),
        ParityDifference::Kind => text("oracle_studio.outline.parity.kind"),
    };
    format(
        "oracle_studio.outline.parity.mismatch",
        &[
            ("kind", kind),
            ("name", name),
            ("line", &line),
            ("body_line", &body_line),
            ("difference", &difference),
        ],
    )
}

/// The position of `entry` among the public routines of its name, counted
/// from 1 as `ALL_ARGUMENTS.OVERLOAD` does; `None` when it has no overloads.
fn overload_of(outline: &[PackageOutlineEntry], index: usize) -> Option<usize> {
    let key = plsql_name_key(&outline[index].member.name);
    let same: Vec<usize> = outline
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.public && e.member.kind.is_subprogram() && plsql_name_key(&e.member.name) == key
        })
        .map(|(at, _)| at)
        .collect();
    (same.len() > 1)
        .then(|| same.iter().position(|at| *at == index).map(|at| at + 1))
        .flatten()
}

/// Splits the argument rows into parameter types and the return type.
/// Anything that does not line up with the source is ignored.
fn argument_types(rows: &[Vec<CellValue>], params: usize) -> (Vec<String>, Option<String>) {
    let mut types = Vec::new();
    let mut returned = None;
    for row in rows {
        let position = match row.first() {
            Some(CellValue::I64(n)) => n.to_string(),
            Some(CellValue::F64(n)) => n.to_string(),
            Some(CellValue::String(n)) => n.trim().to_string(),
            _ => continue,
        };
        let data_type = cell_text(row, 1).to_string();
        if position == "0" {
            returned = Some(data_type);
        } else {
            types.push(data_type);
        }
    }
    if types.len() != params {
        types.clear();
    }
    (types, returned)
}

fn test_script(
    object: &SourceObject,
    loaded: &LoadedSource,
    index: usize,
    param_types: &[String],
    return_data_type: Option<&str>,
) -> String {
    let member = &loaded.outline[index].member;
    let quoted = |name: &str| {
        DatabaseType::Oracle
            .quote_identifier_if_needed(name)
            .into_owned()
    };
    let owner = quoted(&object.owner);
    let name = quoted(&object.name);
    let in_package = object.object_type == "PACKAGE";
    let members: Vec<PlsqlMember> = loaded
        .outline
        .iter()
        .filter(|e| in_package && e.public)
        .map(|e| e.member.clone())
        .collect();
    generate_plsql_test_harness_for(&PlsqlHarnessTarget {
        owner: Some(&owner),
        package: in_package.then_some(name.as_str()),
        name: if in_package { &member.name } else { &name },
        params: &member.params,
        return_type: member.return_type.as_deref(),
        pipelined: member.pipelined,
        package_members: &members,
        qualify_with_owner: loaded.current_schema != object.owner,
        param_types,
        return_data_type,
    })
}

impl PlsqlSourceView {
    pub(super) fn new(context: ToolDialogContext) -> Self {
        Self {
            context,
            object: None,
            state: State::Idle,
            generation: 0,
            scripting: false,
            grid: None,
            chrome_revision: 0,
            _grid_watch: None,
        }
    }

    /// Show `object`, reading its source unless it is already on screen.
    pub(super) fn show(&mut self, object: Option<SourceObject>, cx: &mut Context<Self>) {
        if self.object == object {
            return;
        }
        self.object = object;
        self.reload(cx);
    }

    #[cfg(test)]
    pub(super) fn shown_object(&self) -> Option<&SourceObject> {
        self.object.as_ref()
    }

    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.scripting = false;
        self.grid = None;
        self._grid_watch = None;
        cx.notify();
        let Some(object) = &self.object else {
            self.state = State::Idle;
            return;
        };
        self.state = State::Loading;
        let generation = self.generation;
        let sql = plsql_source_sql(&object.owner, &object.object_type, &object.name);
        crate::tool_dialog::run_query_with_cap(
            &self.context,
            sql,
            MAX_SOURCE_LINES,
            cx,
            move |this, outcome, cx| {
                if this.generation != generation {
                    return;
                }
                if let Some(error) = outcome.error {
                    this.state = State::Failed(error);
                    cx.notify();
                    return;
                }
                let rows = outcome.sets.into_iter().next().unwrap_or_default().rows;
                let truncated = rows.len() >= MAX_SOURCE_LINES;
                let parsed = cx.background_spawn(async move { load_source(&rows, truncated) });
                cx.spawn(async move |this, cx| {
                    let loaded = parsed.await;
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.install(loaded, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            },
        );
    }

    fn install(&mut self, loaded: Option<LoadedSource>, cx: &mut Context<Self>) {
        self.state = loaded.map_or(State::NoSource, State::Loaded);
        self.rebuild_grid(cx);
        cx.notify();
    }

    fn rebuild_grid(&mut self, cx: &mut Context<Self>) {
        self.chrome_revision = crate::localization::chrome_revision();
        self.grid = match &self.state {
            State::Loaded(loaded) if !loaded.outline.is_empty() => {
                crate::tool_dialog::build_result_grid(&outline_set(&loaded.outline), cx)
            }
            _ => None,
        };
        self._grid_watch = self.grid.as_ref().map(|grid| {
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify())
        });
    }

    /// The selected outline row, when a block outside the package can call it.
    fn callable_row(&self, cx: &gpui::App) -> Option<usize> {
        let State::Loaded(loaded) = &self.state else {
            return None;
        };
        let row = crate::tool_dialog::selected_source_row(self.grid.as_ref()?, cx)?;
        let entry = loaded.outline.get(row)?;
        (entry.public && entry.member.kind.is_subprogram()).then_some(row)
    }

    /// Asks the dictionary what the arguments resolve to, then opens the
    /// script. Without an answer the source alone decides.
    fn open_test_script(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.callable_row(cx).filter(|_| !self.scripting) else {
            return;
        };
        let (Some(object), State::Loaded(loaded)) = (&self.object, &self.state) else {
            return;
        };
        let member = &loaded.outline[row].member;
        let in_package = object.object_type == "PACKAGE";
        let sql = plsql_arguments_sql(
            &object.owner,
            in_package.then_some(object.name.as_str()),
            &plsql_name_key(&member.name),
            overload_of(&loaded.outline, row),
        );
        self.scripting = true;
        let generation = self.generation;
        crate::tool_dialog::run_query(&self.context, sql, cx, move |this, outcome, cx| {
            if this.generation != generation {
                return;
            }
            this.scripting = false;
            let rows = outcome.sets.into_iter().next().unwrap_or_default().rows;
            this.emit_test_script(row, &rows, cx);
            cx.notify();
        });
        cx.notify();
    }

    fn emit_test_script(&mut self, row: usize, rows: &[Vec<CellValue>], cx: &mut Context<Self>) {
        let (Some(object), State::Loaded(loaded)) = (&self.object, &self.state) else {
            return;
        };
        let (types, returned) = argument_types(rows, loaded.outline[row].member.params.len());
        let sql = test_script(object, loaded, row, &types, returned.as_deref());
        cx.emit(ToolDialogEvent::ScriptToEditor { sql });
    }

    /// What the view says above the outline, problems flagged `true`.
    fn notes(&self) -> Vec<(bool, String)> {
        let State::Loaded(loaded) = &self.state else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        if loaded.wrapped {
            notes.push((true, text("oracle_studio.outline.wrapped")));
        }
        if loaded.truncated {
            notes.push((
                true,
                format(
                    "oracle_studio.outline.truncated",
                    &[("count", &MAX_SOURCE_LINES.to_string())],
                ),
            ));
        }
        match &loaded.parity {
            Parity::NotAPackage => {}
            Parity::NoBody => notes.push((false, text("oracle_studio.outline.parity.no_body"))),
            Parity::NoSpec => notes.push((false, text("oracle_studio.outline.parity.no_spec"))),
            Parity::Wrapped if loaded.wrapped => {}
            Parity::Wrapped => {
                notes.push((false, text("oracle_studio.outline.parity.body_wrapped")));
            }
            Parity::Checked(issues) if issues.is_empty() => {
                notes.push((false, text("oracle_studio.outline.parity.matches")));
            }
            Parity::Checked(issues) => {
                notes.extend(issues.iter().map(|issue| (true, issue_text(issue))));
            }
        }
        notes
    }
}

impl Render for PlsqlSourceView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.grid.is_some() && self.chrome_revision != crate::localization::chrome_revision() {
            self.rebuild_grid(cx);
        }
        let s = Theme::scaled;
        let callable = self.callable_row(cx).is_some();
        let message = match &self.state {
            State::Idle => Some((false, text("oracle_studio.outline.pick_object"))),
            State::Loading => Some((false, text("oracle_studio.outline.loading"))),
            State::NoSource => Some((false, text("oracle_studio.outline.no_source"))),
            State::Failed(error) => Some((true, error.clone())),
            State::Loaded(loaded) if loaded.outline.is_empty() && !loaded.wrapped => {
                Some((false, text("oracle_studio.outline.no_members")))
            }
            State::Loaded(_) => None,
        };
        let title = self
            .object
            .as_ref()
            .map(|o| format!("{} {}.{}", o.object_type, o.owner, o.name));

        div()
            .size_full()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .text_size(px(Theme::font_size_ratio(0.9)))
            .text_color(Theme::text())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(8.0)))
                    .children(title)
                    .child(
                        Button::new("ora-outline-test-script")
                            .label(text("oracle_studio.outline.test_script"))
                            .disabled(!callable || self.scripting)
                            .on_click(cx.listener(|this, _, _, cx| this.open_test_script(cx))),
                    )
                    .when(!callable && self.grid.is_some(), |row| {
                        row.child(
                            div()
                                .text_color(Theme::text_dim())
                                .child(text("oracle_studio.outline.test_script_hint")),
                        )
                    }),
            )
            .child(
                div()
                    .id("ora-outline-notes")
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(px(s(2.0)))
                    .max_h(px(s(140.0)))
                    .overflow_y_scroll()
                    .children(self.notes().into_iter().map(|(problem, note)| {
                        div()
                            .text_color(if problem {
                                Theme::error()
                            } else {
                                Theme::text_dim()
                            })
                            .child(note)
                    })),
            )
            .children(message.map(|(failed, message)| {
                div()
                    .text_color(if failed {
                        Theme::error()
                    } else {
                        Theme::text_dim()
                    })
                    .child(message)
            }))
            .children(
                self.grid
                    .clone()
                    .map(|grid| div().flex_1().min_h(px(0.0)).overflow_hidden().child(grid)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "PACKAGE pay AS
  c_pct CONSTANT NUMBER := 5;
  PROCEDURE raise(p_id NUMBER, p_pct NUMBER DEFAULT c_pct, p_new OUT emp.sal%TYPE);
  FUNCTION over(a NUMBER) RETURN NUMBER;
  FUNCTION over(a VARCHAR2) RETURN NUMBER;
END;
";
    const BODY: &str = "PACKAGE BODY pay AS
  PROCEDURE hidden IS BEGIN NULL; END;
  PROCEDURE raise(p_id NUMBER, p_pct NUMBER DEFAULT c_pct, p_new OUT emp.sal%TYPE) IS
  BEGIN NULL; END;
  FUNCTION over(a NUMBER) RETURN NUMBER IS BEGIN RETURN 1; END;
END;
";

    fn rows(sources: &[(&str, &str)]) -> Vec<Vec<CellValue>> {
        sources
            .iter()
            .flat_map(|(kind, source)| {
                source.split_inclusive('\n').map(|line| {
                    vec![
                        CellValue::String((*kind).into()),
                        CellValue::String(line.into()),
                        CellValue::String("ME".into()),
                    ]
                })
            })
            .collect()
    }

    fn package() -> SourceObject {
        SourceObject {
            owner: "HR".into(),
            name: "PAY".into(),
            object_type: "PACKAGE".into(),
        }
    }

    #[test]
    fn a_package_shows_both_sides_and_what_is_missing() {
        let loaded = load_source(&rows(&[("PACKAGE", SPEC), ("PACKAGE BODY", BODY)]), false)
            .expect("source");
        let members: Vec<_> = loaded
            .outline
            .iter()
            .map(|e| (e.member.name.as_str(), e.public, e.spec_line, e.body_line))
            .collect();
        assert_eq!(
            members,
            [
                ("c_pct", true, Some(2), None),
                ("raise", true, Some(3), Some(3)),
                ("over", true, Some(4), Some(5)),
                ("over", true, Some(5), None),
                ("hidden", false, None, Some(2)),
            ]
        );
        let Parity::Checked(issues) = &loaded.parity else {
            panic!("compared: {:?}", loaded.parity);
        };
        assert_eq!(issues.len(), 1);
        let note = issue_text(&issues[0]);
        assert!(note.contains("over") && note.contains('5'), "{note}");
        assert_eq!(overload_of(&loaded.outline, 1), None);
        assert_eq!(overload_of(&loaded.outline, 3), Some(2));
    }

    #[test]
    fn unreadable_sides_are_named_not_guessed() {
        let load = |sources: &[(&str, &str)]| load_source(&rows(sources), false);
        assert_eq!(load(&[]), None);
        assert_eq!(load(&[("PACKAGE", SPEC)]).unwrap().parity, Parity::NoBody);
        assert_eq!(
            load(&[("PACKAGE BODY", BODY)]).unwrap().parity,
            Parity::NoSpec
        );
        let wrapped_body = load(&[
            ("PACKAGE", SPEC),
            ("PACKAGE BODY", "PACKAGE BODY pay wrapped\na000000\n"),
        ])
        .unwrap();
        assert_eq!(wrapped_body.parity, Parity::Wrapped);
        assert!(!wrapped_body.wrapped);
        assert_eq!(wrapped_body.outline.len(), 4);
        let wrapped = load(&[("FUNCTION", "FUNCTION f wrapped\na000000\n")]).unwrap();
        assert!(wrapped.wrapped && wrapped.outline.is_empty());
        let routine = load(&[(
            "FUNCTION",
            "FUNCTION f(a NUMBER) RETURN DATE IS\nBEGIN NULL; END;",
        )])
        .unwrap();
        assert_eq!(routine.parity, Parity::NotAPackage);
        assert_eq!(routine.outline.len(), 1);
    }

    #[test]
    fn a_cut_off_body_is_not_compared() {
        let loaded = load_source(&rows(&[("PACKAGE", SPEC), ("PACKAGE BODY", BODY)]), true);
        assert_eq!(loaded.unwrap().parity, Parity::NotAPackage);
    }

    #[test]
    fn dictionary_types_count_only_when_they_line_up() {
        let row = |position: i64, data_type: &str| {
            vec![
                CellValue::I64(position),
                CellValue::String(data_type.into()),
            ]
        };
        let rows = [row(0, "NUMBER"), row(1, "DATE"), row(2, "CLOB")];
        assert_eq!(
            argument_types(&rows, 2),
            (
                vec!["DATE".to_string(), "CLOB".to_string()],
                Some("NUMBER".to_string())
            )
        );
        assert_eq!(argument_types(&rows, 3).0, Vec::<String>::new());
    }

    #[gpui::test]
    fn a_public_routine_opens_its_test_script(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::Oracle);
        let (view, cx) = cx.add_window_view(|_, _| PlsqlSourceView::new(context));
        cx.simulate_resize(gpui::size(px(900.0), px(600.0)));
        let scripts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = scripts.clone();
        let _events = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ToolDialogEvent, _| {
                if let ToolDialogEvent::ScriptToEditor { sql } = event {
                    seen.borrow_mut().push(sql.clone());
                }
            })
        });
        view.update(cx, |view, cx| {
            view.object = Some(package());
            let source = rows(&[("PACKAGE", SPEC), ("PACKAGE BODY", BODY)]);
            view.install(load_source(&source, false), cx);
        });
        cx.run_until_parked();
        let select = |row: usize, view: &Entity<PlsqlSourceView>, cx: &mut gpui::App| {
            let grid = view.read(cx).grid.clone().expect("outline grid");
            crate::tool_dialog::assert_grid_shows_rows(&grid, 3, "PL/SQL outline", cx);
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| {
                state.selection = sqlly_datatable::Selection::Row(row);
            });
        };
        cx.update(|_, cx| {
            assert_eq!(view.read(cx).callable_row(cx), None);
            select(4, &view, cx);
            assert_eq!(view.read(cx).callable_row(cx), None, "private");
            select(0, &view, cx);
            assert_eq!(view.read(cx).callable_row(cx), None, "a constant");
            select(1, &view, cx);
            assert_eq!(view.read(cx).callable_row(cx), Some(1));
        });
        view.update(cx, |view, cx| view.emit_test_script(1, &[], cx));
        let scripts = scripts.borrow();
        assert_eq!(scripts.len(), 1);
        for expected in [
            "HR.PAY.raise(",
            "v_p_pct NUMBER := HR.PAY.c_pct;",
            "v_p_new HR.emp.sal%TYPE;",
        ] {
            assert!(scripts[0].contains(expected), "{expected}\n{}", scripts[0]);
        }
    }
}
