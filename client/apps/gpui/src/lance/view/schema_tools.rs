//! Schema tab tools (spec OBJ): copy the schema as Arrow, JSON, Python or
//! Rust (the Python and Rust forms include the LanceDB `create_table`
//! call), and compare this schema with another version of the table or a
//! table on another saved Lance connection.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::ClipboardItem;
use sqlly_lance::{SchemaExportFormat, export_schema_code};

use super::schema_diff::{FieldChange, FieldChangeKind, SchemaDiff, SchemaSide, diff_schemas};
use super::*;

/// The copy actions, in toolbar order, with their button labels.
pub(super) const EXPORTS: [(SchemaExportFormat, &str); 4] = [
    (
        SchemaExportFormat::ArrowText,
        "lance.schema.copy_arrow_button",
    ),
    (
        SchemaExportFormat::JsonSchema,
        "lance.schema.copy_json_button",
    ),
    (
        SchemaExportFormat::PythonLanceDb,
        "lance.schema.copy_python_button",
    ),
    (
        SchemaExportFormat::RustLanceDb,
        "lance.schema.copy_rust_button",
    ),
];

/// What the comparison form asks for, once validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompareTarget {
    pub profile_index: usize,
    pub table: String,
    pub version: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompareInputError {
    NoConnection,
    NoTable,
    BadVersion,
}

impl CompareInputError {
    pub fn key(&self) -> &'static str {
        match self {
            Self::NoConnection => "lance.schema.compare_no_connection",
            Self::NoTable => "lance.schema.compare_no_table",
            Self::BadVersion => "lance.schema.compare_bad_version",
        }
    }
}

/// Validates the form: a connection, a table name and an optional version
/// number (blank means the latest version).
pub(super) fn compare_target(
    profile_index: Option<usize>,
    profiles: usize,
    table: &str,
    version: &str,
) -> Result<CompareTarget, CompareInputError> {
    let profile_index = profile_index
        .filter(|index| *index < profiles)
        .ok_or(CompareInputError::NoConnection)?;
    let table = table.trim();
    if table.is_empty() {
        return Err(CompareInputError::NoTable);
    }
    let version = version.trim();
    let version = if version.is_empty() {
        None
    } else {
        Some(
            version
                .trim_start_matches(['v', 'V'])
                .parse::<u64>()
                .map_err(|_| CompareInputError::BadVersion)?,
        )
    };
    Ok(CompareTarget {
        profile_index,
        table: table.to_string(),
        version,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SchemaNotice {
    CodeCopied,
}

impl SchemaNotice {
    fn key(self) -> &'static str {
        match self {
            Self::CodeCopied => "lance.schema.code_copied",
        }
    }
}

pub(super) struct SchemaTools {
    pub code: Option<String>,
    pub notice: Option<SchemaNotice>,
    /// This tab's connection first, then the other saved Lance connections.
    pub profiles: Vec<ConnectionProfile>,
    /// Set on first visit and whenever re-entering the Schema tab so newly
    /// saved Lance connections show up in the compare picker.
    pub profiles_dirty: bool,
    pub connection_select: Entity<SelectState<Vec<String>>>,
    pub table_input: Entity<InputState>,
    pub version_input: Entity<InputState>,
    pub compare_operation: OperationState,
    pub input_error: Option<CompareInputError>,
    pub compare_error: Option<BackendError>,
    pub diff: Option<SchemaDiff>,
    pub diff_grid: Option<Entity<SqllyDataTable>>,
}

impl SchemaTools {
    pub fn new(table: &str, window: &mut Window, cx: &mut Context<LanceTableView>) -> Self {
        let table = table.to_string();
        Self {
            code: None,
            notice: None,
            profiles: Vec::new(),
            profiles_dirty: true,
            connection_select: cx
                .new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx)),
            table_input: cx.new(|cx| InputState::new(window, cx).default_value(table)),
            version_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.schema.compare_version_placeholder",
                ))
            }),
            compare_operation: OperationState::default(),
            input_error: None,
            compare_error: None,
            diff: None,
            diff_grid: None,
        }
    }
}

impl LanceTableView {
    /// Fills/refreshes the connection picker when entering the Schema tab.
    pub(super) fn sync_schema_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.schema_tools.profiles_dirty || self.section != LanceSection::Schema {
            return;
        }
        self.schema_tools.profiles_dirty = false;
        let previous_id = self
            .schema_tools
            .connection_select
            .read(cx)
            .selected_index(cx)
            .and_then(|idx| self.schema_tools.profiles.get(idx.row))
            .map(|profile| profile.id);
        let mut profiles = vec![self.profile.clone()];
        profiles.extend(
            crate::connection::ConnectionStore::global()
                .list()
                .into_iter()
                .filter(|profile| {
                    profile.database_type.is_lance() && profile.id != self.profile.id
                }),
        );
        let selected_row = previous_id
            .and_then(|id| profiles.iter().position(|profile| profile.id == id))
            .unwrap_or(0);
        let labels: Vec<String> = profiles
            .iter()
            .enumerate()
            .map(|(index, profile)| {
                if index == 0 {
                    crate::localization::format(
                        "lance.schema.compare_this_connection",
                        &[("connection_name", &profile.name)],
                    )
                } else {
                    profile.name.clone()
                }
            })
            .collect();
        self.schema_tools.profiles = profiles;
        self.schema_tools
            .connection_select
            .update(cx, |select, cx| {
                select.set_items(labels, window, cx);
                select.set_selected_index(Some(IndexPath::new(selected_row)), window, cx);
            });
    }

    pub(super) fn copy_schema_code(&mut self, format: SchemaExportFormat, cx: &mut Context<Self>) {
        let Some(metadata) = &self.schema_metadata else {
            return;
        };
        let code = export_schema_code(metadata, format);
        cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
        self.schema_tools.code = Some(code);
        self.schema_tools.notice = Some(SchemaNotice::CodeCopied);
        cx.notify();
    }

    pub(super) fn compare_schema(&mut self, cx: &mut Context<Self>) {
        let tools = &self.schema_tools;
        let selected = tools
            .connection_select
            .read(cx)
            .selected_index(cx)
            .map(|index| index.row);
        let table = tools.table_input.read(cx).value().to_string();
        let version = tools.version_input.read(cx).value().to_string();
        let target = match compare_target(selected, tools.profiles.len(), &table, &version) {
            Ok(target) => target,
            Err(error) => {
                self.schema_tools.input_error = Some(error);
                cx.notify();
                return;
            }
        };
        self.schema_tools.input_error = None;
        self.schema_tools.compare_error = None;
        let profile = self.schema_tools.profiles[target.profile_index].clone();
        // This tab's own backend reads its checkout; another connection (or
        // the main branch from a branch tab) gets its own read-only reader.
        let backend: Arc<dyn LanceBackend> =
            if target.profile_index == 0 && !self.is_branch_checkout() {
                self.backend.clone()
            } else {
                Arc::new(super::super::backend::NativeLanceBackend::new(
                    profile.clone(),
                ))
            };
        let side_name = profile.name.clone();
        let table = target.table.clone();
        op_host::spawn_operation(
            self,
            cx,
            |view| &mut view.schema_tools.compare_operation,
            move |cancellation| async move {
                backend
                    .schema(&target.table, target.version, cancellation)
                    .await
            },
            move |view, generation, result, cx| {
                view.apply_schema_compare(generation, side_name, table, result, cx)
            },
        );
    }

    fn apply_schema_compare(
        &mut self,
        generation: u64,
        connection: String,
        table: String,
        result: BackendResult<SchemaMetadata>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(other) => {
                if !self.schema_tools.compare_operation.succeed(generation) {
                    return;
                }
                let Some(current) = &self.schema_metadata else {
                    return;
                };
                let diff = diff_schemas(
                    SchemaSide {
                        connection: self.profile.name.clone(),
                        table: self.table.clone(),
                        version: current.resolved_version,
                    },
                    &current.arrow_schema,
                    SchemaSide {
                        connection,
                        table,
                        version: other.resolved_version,
                    },
                    &other.arrow_schema,
                );
                self.schema_tools.diff_grid = (!diff.is_identical())
                    .then(|| schema_diff_grid(&diff, cx))
                    .flatten();
                self.schema_tools.diff = Some(diff);
            }
            Err(error) => {
                let kind = error.kind;
                op_host::record_failure(
                    &mut self.schema_tools.compare_error,
                    &mut self.schema_tools.compare_operation,
                    generation,
                    kind,
                    error,
                );
            }
        }
        cx.notify();
    }

    pub(super) fn render_schema_tools(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let has_schema = self.schema_metadata.is_some();
        let mut copy_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(super::super::view_support::section_label(
                "lance.schema.copy_label",
            ));
        for (index, (format, key)) in EXPORTS.iter().enumerate() {
            let format = *format;
            copy_row = copy_row.child(
                Button::new(("lance-schema-copy", index))
                    .disabled_why(reason(!has_schema, "lance.disabled_reason.needs_schema"))
                    .label(crate::localization::text(key))
                    .on_click(cx.listener(move |this, _, _, cx| this.copy_schema_code(format, cx))),
            );
        }
        let busy = self.schema_tools.compare_operation.is_active();
        let compare_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .w(px(Theme::scaled(220.0)))
                    .child(super::super::view_support::field(
                        "lance.schema.compare_connection_label",
                        Select::new(&self.schema_tools.connection_select).into_any_element(),
                    )),
            )
            .child(
                div()
                    .w(px(Theme::scaled(180.0)))
                    .child(super::super::view_support::field(
                        "lance.schema.compare_table_label",
                        Input::new(&self.schema_tools.table_input).into_any_element(),
                    )),
            )
            .child(
                div()
                    .w(px(Theme::scaled(120.0)))
                    .child(super::super::view_support::field(
                        "lance.schema.compare_version_label",
                        Input::new(&self.schema_tools.version_input).into_any_element(),
                    )),
            )
            .child(super::super::view_support::beside_inputs(if busy {
                Button::new("lance-schema-compare-cancel")
                    .label(crate::localization::text(
                        "lance.schema.compare_cancel_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.schema_tools.compare_operation.cancel() {
                            cx.notify();
                        }
                    }))
            } else {
                Button::new("lance-schema-compare")
                    .disabled_why(reason(!has_schema, "lance.disabled_reason.needs_schema"))
                    .label(crate::localization::text("lance.schema.compare_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.compare_schema(cx)))
            }));
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(copy_row);
        if let Some(notice) = self.schema_tools.notice {
            panel = panel.child(super::super::view_support::note_text(notice.key()));
        }
        if let Some(code) = &self.schema_tools.code {
            panel = panel.child(
                div()
                    .id("lance-schema-code")
                    .max_h(px(Theme::scaled(160.0)))
                    .overflow_y_scroll()
                    .p(px(Theme::scaled(6.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .whitespace_normal()
                    .children(code.lines().map(|line| div().child(line.to_string()))),
            );
        }
        panel = panel.child(compare_row);
        if busy {
            panel = panel.child(super::super::view_support::note_text(
                "lance.schema.compare_running",
            ));
        } else if let Some(error) = &self.schema_tools.input_error {
            panel = panel.child(super::super::view_support::error_text(
                crate::localization::text(error.key()),
            ));
        } else if let Some(error) = &self.schema_tools.compare_error {
            panel = panel.child(super::super::view_support::error_text(
                crate::localization::format(
                    "lance.schema.compare_failed",
                    &[("error", &error.display_text())],
                ),
            ));
        } else if let Some(diff) = &self.schema_tools.diff {
            panel = panel.child(super::super::view_support::note(diff_header(diff)));
            panel = panel.child(if diff.fingerprints_equal() {
                super::super::view_support::note(crate::localization::format(
                    "lance.schema.fingerprints_equal",
                    &[("fingerprint", &diff.left_fingerprint)],
                ))
            } else {
                super::super::view_support::warning_text(crate::localization::format(
                    "lance.schema.fingerprints_differ",
                    &[
                        ("left", &diff.left_fingerprint),
                        ("right", &diff.right_fingerprint),
                    ],
                ))
            });
            panel = panel.child(match &self.schema_tools.diff_grid {
                Some(grid) => div()
                    .h(px(Theme::scaled(180.0)))
                    .child(grid.clone())
                    .into_any_element(),
                None => super::super::view_support::note_text("lance.schema.compare_identical"),
            });
        }
        panel.into_any_element()
    }
}

fn diff_header(diff: &SchemaDiff) -> String {
    let side = |side: &SchemaSide| {
        crate::localization::format(
            "lance.schema.compare_side",
            &[
                ("connection_name", &side.connection),
                ("table_name", &side.table),
                ("version", &side.version.to_string()),
            ],
        )
    };
    crate::localization::format(
        "lance.schema.compare_header",
        &[
            ("left", &side(&diff.left)),
            ("right", &side(&diff.right)),
            ("count", &crate::localization::count(diff.changes.len())),
        ],
    )
}

/// What changed on one row, spelled out (never colour alone).
pub(super) fn change_text(change: &FieldChange) -> String {
    match change.kind {
        FieldChangeKind::Added => crate::localization::text("lance.schema.change_added"),
        FieldChangeKind::Removed => crate::localization::text("lance.schema.change_removed"),
        FieldChangeKind::Changed => {
            let mut parts = Vec::new();
            if change.type_changed {
                parts.push(crate::localization::text("lance.schema.change_type"));
            }
            if change.nullability_changed {
                parts.push(crate::localization::text("lance.schema.change_nullability"));
            }
            if !change.metadata_keys.is_empty() {
                parts.push(crate::localization::format(
                    "lance.schema.change_metadata",
                    &[("keys", &change.metadata_keys.join(", "))],
                ));
            }
            parts.join("; ")
        }
    }
}

pub(super) fn schema_diff_grid(
    diff: &SchemaDiff,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    use super::super::view_support::column;
    let columns = vec![
        column("lance.schema.diff_field_column", "Utf8"),
        column("lance.schema.diff_change_column", "Utf8"),
        column("lance.schema.diff_left_type_column", "Utf8"),
        column("lance.schema.diff_right_type_column", "Utf8"),
        column("lance.schema.diff_left_nullable_column", "Boolean"),
        column("lance.schema.diff_right_nullable_column", "Boolean"),
    ];
    let rows = diff
        .changes
        .iter()
        .map(|change| {
            vec![
                CellValue::String(change.path.clone()),
                CellValue::String(change_text(change)),
                optional(change.left_type.clone()),
                optional(change.right_type.clone()),
                change
                    .left_nullable
                    .map(CellValue::Bool)
                    .unwrap_or(CellValue::Null),
                change
                    .right_nullable
                    .map(CellValue::Bool)
                    .unwrap_or(CellValue::Null),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compare_form_needs_a_connection_a_table_and_a_valid_version() {
        assert_eq!(
            compare_target(Some(1), 2, "  chunks ", ""),
            Ok(CompareTarget {
                profile_index: 1,
                table: "chunks".into(),
                version: None,
            })
        );
        assert_eq!(
            compare_target(Some(0), 1, "chunks", " v12 ")
                .unwrap()
                .version,
            Some(12)
        );
        assert_eq!(
            compare_target(None, 1, "chunks", ""),
            Err(CompareInputError::NoConnection)
        );
        assert_eq!(
            compare_target(Some(3), 1, "chunks", ""),
            Err(CompareInputError::NoConnection)
        );
        assert_eq!(
            compare_target(Some(0), 1, " ", ""),
            Err(CompareInputError::NoTable)
        );
        assert_eq!(
            compare_target(Some(0), 1, "t", "latest"),
            Err(CompareInputError::BadVersion)
        );
    }

    #[test]
    fn every_export_format_has_a_copy_action() {
        let formats: Vec<_> = EXPORTS.iter().map(|(format, _)| *format).collect();
        assert_eq!(
            formats,
            [
                SchemaExportFormat::ArrowText,
                SchemaExportFormat::JsonSchema,
                SchemaExportFormat::PythonLanceDb,
                SchemaExportFormat::RustLanceDb,
            ]
        );
        // The Python and Rust forms are table-creation code, not just a
        // schema literal.
        let metadata = crate::lance::backend::fake::schema_metadata();
        assert!(
            export_schema_code(&metadata, SchemaExportFormat::PythonLanceDb).contains("db.create_")
        );
        assert!(
            export_schema_code(&metadata, SchemaExportFormat::RustLanceDb).contains("db.create_")
        );
    }

    #[test]
    fn change_text_names_each_kind_of_difference() {
        let change = FieldChange {
            path: "id".into(),
            kind: FieldChangeKind::Changed,
            left_type: Some("Int32".into()),
            right_type: Some("Int64".into()),
            left_nullable: Some(false),
            right_nullable: Some(true),
            type_changed: true,
            nullability_changed: true,
            metadata_keys: vec!["k".into()],
        };
        let text = change_text(&change);
        assert!(text.contains(&crate::localization::text("lance.schema.change_type")));
        assert!(text.contains(&crate::localization::text(
            "lance.schema.change_nullability"
        )));
        assert!(text.contains('k'));
        let added = FieldChange {
            kind: FieldChangeKind::Added,
            ..change
        };
        assert_eq!(
            change_text(&added),
            crate::localization::text("lance.schema.change_added")
        );
    }
}
