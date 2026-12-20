//! What the DACPAC window shows and checks, without any widgets.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::dacpac::{
    ComparisonResult, DeployOptions, Difference, DifferenceAction, PackageInfo, PlanResult,
    PlanRisk, RiskKind, TargetMode,
};

use crate::localization::{format, text};
use crate::tool_dialog::ToolQuerySet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Extract,
    Publish,
    Compare,
    Inspect,
    /// A database's schema and rows to a BACPAC.
    ExportBacpac,
    /// A BACPAC into a new database.
    ImportBacpac,
}

impl Mode {
    pub const ALL: [Mode; 6] = [
        Mode::Extract,
        Mode::Publish,
        Mode::Compare,
        Mode::Inspect,
        Mode::ExportBacpac,
        Mode::ImportBacpac,
    ];

    pub fn label(self) -> String {
        text(match self {
            Mode::Extract => "explorer.dacpac.mode_extract",
            Mode::Publish => "explorer.dacpac.mode_publish",
            Mode::Compare => "explorer.dacpac.mode_compare",
            Mode::Inspect => "explorer.dacpac.mode_inspect",
            Mode::ExportBacpac => "explorer.dacpac.mode_export_bacpac",
            Mode::ImportBacpac => "explorer.dacpac.mode_import_bacpac",
        })
    }

    pub fn description(self) -> String {
        text(match self {
            Mode::Extract => "explorer.dacpac.about_extract",
            Mode::Publish => "explorer.dacpac.about_publish",
            Mode::Compare => "explorer.dacpac.about_compare",
            Mode::Inspect => "explorer.dacpac.about_inspect",
            Mode::ExportBacpac => "explorer.dacpac.about_export_bacpac",
            Mode::ImportBacpac => "explorer.dacpac.about_import_bacpac",
        })
    }

    /// The file a new file of this mode is written as.
    pub fn output_extension(self) -> &'static str {
        if self == Mode::ExportBacpac {
            "bacpac"
        } else {
            "dacpac"
        }
    }
}

/// One deploy or extract switch: its label and the field it flips.
pub struct Switch<T: 'static> {
    pub id: &'static str,
    pub label: &'static str,
    pub get: fn(&T) -> bool,
    pub set: fn(&mut T, bool),
}

macro_rules! switch {
    ($field:ident, $label:literal) => {
        Switch {
            id: concat!("dacpac-", stringify!($field)),
            label: $label,
            get: |options| options.$field,
            set: |options, on| options.$field = on,
        }
    };
}

/// Decides what may happen to the target. Shown only when publishing.
pub const DEPLOY_SWITCHES: &[Switch<DeployOptions>] = &[
    switch!(
        block_on_possible_data_loss,
        "explorer.dacpac.option_block_data_loss"
    ),
    switch!(
        include_transactional_scripts,
        "explorer.dacpac.option_transaction"
    ),
    switch!(
        drop_objects_not_in_source,
        "explorer.dacpac.option_drop_missing"
    ),
    switch!(
        keep_security_objects,
        "explorer.dacpac.option_keep_security"
    ),
    switch!(backup_before_changes, "explorer.dacpac.option_backup"),
    switch!(
        generate_smart_defaults,
        "explorer.dacpac.option_smart_defaults"
    ),
    switch!(
        allow_incompatible_platform,
        "explorer.dacpac.option_incompatible"
    ),
];

/// Decides what counts as a difference. Shown when publishing and comparing.
pub const IGNORE_SWITCHES: &[Switch<DeployOptions>] = &[
    switch!(
        ignore_permissions,
        "explorer.dacpac.option_ignore_permissions"
    ),
    switch!(
        ignore_role_membership,
        "explorer.dacpac.option_ignore_roles"
    ),
    switch!(
        ignore_extended_properties,
        "explorer.dacpac.option_ignore_properties"
    ),
    switch!(
        ignore_whitespace,
        "explorer.dacpac.option_ignore_whitespace"
    ),
    switch!(ignore_comments, "explorer.dacpac.option_ignore_comments"),
    switch!(
        ignore_column_order,
        "explorer.dacpac.option_ignore_column_order"
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtractSwitches {
    pub include_permissions: bool,
    pub include_login_mappings: bool,
    pub include_extended_properties: bool,
    pub include_server_objects: bool,
    pub verify: bool,
}

impl Default for ExtractSwitches {
    fn default() -> Self {
        Self {
            include_permissions: false,
            include_login_mappings: false,
            include_extended_properties: true,
            include_server_objects: false,
            verify: true,
        }
    }
}

pub const EXTRACT_SWITCHES: &[Switch<ExtractSwitches>] = &[
    switch!(verify, "explorer.dacpac.option_verify"),
    switch!(
        include_extended_properties,
        "explorer.dacpac.option_include_properties"
    ),
    switch!(
        include_permissions,
        "explorer.dacpac.option_include_permissions"
    ),
    switch!(
        include_login_mappings,
        "explorer.dacpac.option_include_logins"
    ),
    switch!(
        include_server_objects,
        "explorer.dacpac.option_include_server"
    ),
];

/// What a plan was made for. A publish reads this, never the form, which may
/// have been edited since.
#[derive(Clone)]
pub struct Reviewed {
    pub package: PathBuf,
    pub target: ReviewedTarget,
    pub options: DeployOptions,
    /// The differences left out (keys), when the plan is for chosen changes.
    pub excluded: Option<Vec<String>>,
    pub plan: PlanResult,
}

#[derive(Clone)]
pub enum ReviewedTarget {
    Database {
        profile: Box<sqlly_core::ConnectionProfile>,
        database: String,
        mode: TargetMode,
    },
    /// Package against package: there is a script, and nothing to run it on.
    Package(PathBuf),
}

impl Reviewed {
    /// Publishing is offered only for a real target with something to do.
    pub fn can_publish(&self) -> bool {
        match &self.target {
            ReviewedTarget::Database {
                mode: TargetMode::CreateNew,
                ..
            } => true,
            ReviewedTarget::Database { .. } => !self.plan.is_empty() && !self.plan.is_blocked(),
            ReviewedTarget::Package(_) => false,
        }
    }

    /// The name the user must type, when the plan can destroy something.
    pub fn name_to_type(&self) -> Option<&str> {
        match &self.target {
            ReviewedTarget::Database {
                database,
                mode: TargetMode::UpdateExisting,
                ..
            } if self.plan.is_destructive() => Some(database),
            _ => None,
        }
    }

    pub fn script_file_name(&self) -> String {
        let stem = match &self.target {
            ReviewedTarget::Database { database, .. } => database.clone(),
            ReviewedTarget::Package(path) => file_stem(path),
        };
        std::format!("{}-update.sql", safe_file_name(&stem))
    }
}

/// The text on disk and on the clipboard: Azure's `master` part first.
pub fn full_script(plan: &PlanResult) -> String {
    match &plan.master_script {
        Some(master) => std::format!("-- master\n{master}\nGO\n{}", plan.script),
        None => plan.script.clone(),
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A database name with the characters no file system takes replaced.
pub fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if cleaned.is_empty() {
        "database".into()
    } else {
        cleaned
    }
}

/// The path typed or chosen, with the extension a save dialog may have lost.
pub fn with_extension(path: &str, extension: &str) -> PathBuf {
    let path = PathBuf::from(path.trim());
    if path.extension().is_none() && path.file_name().is_some() {
        path.with_extension(extension)
    } else {
        path
    }
}

/// Which tables' rows go into the file with the schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowChoice {
    None,
    All,
    Chosen,
}

impl RowChoice {
    pub fn label(self) -> String {
        text(match self {
            RowChoice::None => "explorer.dacpac.rows_none",
            RowChoice::All => "explorer.dacpac.rows_all",
            RowChoice::Chosen => "explorer.dacpac.rows_chosen",
        })
    }
}

/// One user table of the chosen database, for the table picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableEntry {
    pub schema: String,
    pub name: String,
    pub rows: Option<u64>,
    pub bytes: Option<u64>,
}

impl TableEntry {
    pub fn label(&self) -> String {
        std::format!("{}.{}", self.schema, self.name)
    }

    /// The name sent to the helper. Brackets keep a dot or a comma inside a
    /// name part of it; this is also the picker's key, unique per database.
    pub fn quoted(&self) -> String {
        std::format!(
            "[{}].[{}]",
            self.schema.replace(']', "]]"),
            self.name.replace(']', "]]")
        )
    }

    /// "1,234 rows · 2.3 MB", from the server's own counts.
    pub fn size_text(&self) -> String {
        let rows = self.rows.map(|rows| {
            format(
                "explorer.dacpac.table_rows_count",
                &[(
                    "rows",
                    crate::results::format_count(usize::try_from(rows).unwrap_or(usize::MAX)),
                )],
            )
        });
        let size = self.bytes.map(byte_size);
        [rows, size]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Every user table, with the row count and space the server keeps for it.
/// Both are the catalog's figures, read without touching the rows.
pub const TABLES_SQL: &str = "SELECT s.name, t.name, \
(SELECT SUM(p.rows) FROM sys.partitions AS p WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)), \
(SELECT SUM(a.used_pages) FROM sys.partitions AS p JOIN sys.allocation_units AS a ON a.container_id = p.partition_id \
WHERE p.object_id = t.object_id) * CAST(8192 AS bigint) \
FROM sys.tables AS t JOIN sys.schemas AS s ON s.schema_id = t.schema_id \
WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name";

pub fn tables_from(set: &ToolQuerySet) -> Vec<TableEntry> {
    let number = |cell: Option<&CellValue>| match cell {
        Some(CellValue::I64(value)) => u64::try_from(*value).ok(),
        Some(CellValue::F64(value)) if *value >= 0.0 => Some(*value as u64),
        Some(CellValue::String(value)) => value.parse().ok(),
        _ => None,
    };
    set.rows
        .iter()
        .filter_map(|row| match (row.first(), row.get(1)) {
            (Some(CellValue::String(schema)), Some(CellValue::String(name))) => Some(TableEntry {
                schema: schema.clone(),
                name: name.clone(),
                rows: number(row.get(2)),
                bytes: number(row.get(3)),
            }),
            _ => None,
        })
        .collect()
}

/// The tables whose name holds every word typed, ignoring case.
pub fn matching_tables(tables: &[TableEntry], filter: &str) -> Vec<usize> {
    let words: Vec<String> = filter.split_whitespace().map(str::to_lowercase).collect();
    tables
        .iter()
        .enumerate()
        .filter(|(_, table)| {
            let label = table.label().to_lowercase();
            words.iter().all(|word| label.contains(word))
        })
        .map(|(index, _)| index)
        .collect()
}

/// "3 of 42 tables chosen · about 1.2 MB".
pub fn chosen_summary(tables: &[TableEntry], chosen: &HashSet<String>) -> String {
    let picked: Vec<&TableEntry> = tables
        .iter()
        .filter(|table| chosen.contains(&table.quoted()))
        .collect();
    let bytes: u64 = picked.iter().filter_map(|table| table.bytes).sum();
    format(
        "explorer.dacpac.tables_chosen_summary",
        &[
            ("chosen", picked.len().to_string()),
            ("total", tables.len().to_string()),
            ("size", byte_size(bytes)),
        ],
    )
}

/// The chosen tables' names for the helper, in the list's order.
pub fn chosen_names(tables: &[TableEntry], chosen: &HashSet<String>) -> Vec<String> {
    tables
        .iter()
        .map(TableEntry::quoted)
        .filter(|quoted| chosen.contains(quoted))
        .collect()
}

/// The variables the package needs that have no value yet.
pub fn missing_variables(info: &PackageInfo, options: &DeployOptions) -> Vec<String> {
    info.variables
        .iter()
        .filter(|name| {
            options
                .variables
                .get(*name)
                .is_none_or(|value| value.is_empty())
        })
        .cloned()
        .collect()
}

pub fn action_label(action: &str) -> String {
    let key = match action {
        "Create" => "explorer.dacpac.action_create",
        "Alter" => "explorer.dacpac.action_alter",
        "Drop" => "explorer.dacpac.action_drop",
        "Rename" => "explorer.dacpac.action_rename",
        "Refresh" => "explorer.dacpac.action_refresh",
        "TableRebuild" => "explorer.dacpac.action_rebuild",
        // DacFx's own verb for rarer steps.
        other => return other.to_string(),
    };
    text(key)
}

pub fn risk_text(risk: &PlanRisk) -> String {
    let subject = match &risk.detail {
        Some(detail) => detail.clone(),
        None => std::format!("{} {}", risk.object_type, risk.name)
            .trim()
            .to_string(),
    };
    let key = match risk.kind {
        RiskKind::DataLoss => "explorer.dacpac.risk_data_loss",
        RiskKind::Drop => "explorer.dacpac.risk_drop",
        RiskKind::Rebuild => "explorer.dacpac.risk_rebuild",
        RiskKind::Warning => "explorer.dacpac.risk_warning",
    };
    format(key, &[("subject", subject)])
}

fn set(columns: &[&str], rows: Vec<Vec<String>>) -> ToolQuerySet {
    ToolQuerySet {
        columns: columns
            .iter()
            .map(|key| ResultColumn {
                name: text(key),
                data_type: "nvarchar".into(),
                nullable: false,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(CellValue::String).collect())
            .collect(),
    }
}

pub fn operations_set(plan: &PlanResult) -> ToolQuerySet {
    set(
        &[
            "explorer.dacpac.column_change",
            "explorer.dacpac.column_type",
            "explorer.dacpac.column_object",
        ],
        plan.operations
            .iter()
            .map(|op| {
                vec![
                    action_label(&op.action),
                    op.object_type.clone(),
                    op.name.clone(),
                ]
            })
            .collect(),
    )
}

pub fn objects_set(info: &PackageInfo) -> ToolQuerySet {
    set(
        &[
            "explorer.dacpac.column_type",
            "explorer.dacpac.column_object",
        ],
        info.objects
            .iter()
            .map(|object| vec![object.object_type.clone(), object.name.clone()])
            .collect(),
    )
}

pub fn difference_label(action: DifferenceAction) -> String {
    text(match action {
        DifferenceAction::Add => "explorer.dacpac.difference_add",
        DifferenceAction::Change => "explorer.dacpac.difference_change",
        DifferenceAction::Delete => "explorer.dacpac.difference_delete",
    })
}

/// Whether a difference ends up in the script: a deletion only drops the
/// object when dropping objects that are not in the DACPAC is on.
pub fn is_applied(difference: &Difference, excluded: &HashSet<String>, drops: bool) -> bool {
    !excluded.contains(&difference.key) && (difference.action != DifferenceAction::Delete || drops)
}

fn apply_label(difference: &Difference, excluded: &HashSet<String>, drops: bool) -> String {
    text(if excluded.contains(&difference.key) {
        "explorer.dacpac.apply_left_out"
    } else if difference.action == DifferenceAction::Delete && !drops {
        "explorer.dacpac.apply_drops_off"
    } else if difference.action == DifferenceAction::Delete {
        "explorer.dacpac.apply_drop"
    } else {
        "explorer.dacpac.apply_yes"
    })
}

pub fn differences_set(
    result: &ComparisonResult,
    excluded: &HashSet<String>,
    drops: bool,
) -> ToolQuerySet {
    set(
        &[
            "explorer.dacpac.column_apply",
            "explorer.dacpac.column_change",
            "explorer.dacpac.column_type",
            "explorer.dacpac.column_object",
            "explorer.dacpac.column_details",
        ],
        result
            .differences
            .iter()
            .map(|difference| {
                let details = difference
                    .details
                    .iter()
                    // A whole new or removed object says enough by itself.
                    .filter(|_| difference.action == DifferenceAction::Change)
                    .map(|detail| {
                        let name = detail
                            .name
                            .strip_prefix(difference.name.as_str())
                            .map_or(detail.name.as_str(), |rest| rest.trim_start_matches('.'));
                        std::format!(
                            "{} {} {name}",
                            difference_label(detail.action),
                            detail.object_type
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                vec![
                    apply_label(difference, excluded, drops),
                    difference_label(difference.action),
                    difference.object_type.clone(),
                    difference.name.clone(),
                    details,
                ]
            })
            .collect(),
    )
}

/// The keys of a plan's conflicts that would have to be kept, and the names
/// of the objects involved, for the plan page.
pub fn conflict_lines(plan: &PlanResult, result: Option<&ComparisonResult>) -> Vec<String> {
    let name = |key: &str| {
        result
            .and_then(|result| result.differences.iter().find(|d| d.key == key))
            .map_or_else(
                || key.to_string(),
                |d| {
                    std::format!(
                        "{} {} {}",
                        difference_label(d.action),
                        d.object_type,
                        d.name
                    )
                },
            )
    };
    plan.conflicts
        .iter()
        .map(|conflict| {
            format(
                "explorer.dacpac.conflict_line",
                &[
                    ("change", name(&conflict.key)),
                    (
                        "needed_by",
                        conflict
                            .needed_by
                            .iter()
                            .map(|key| name(key))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                ],
            )
        })
        .collect()
}

/// The tables a BACPAC holds rows for, with their stored size.
pub fn data_set(info: &PackageInfo) -> ToolQuerySet {
    set(
        &[
            "explorer.dacpac.column_table",
            "explorer.dacpac.column_size",
        ],
        info.data
            .iter()
            .map(|table| vec![table.name.clone(), byte_size(table.bytes)])
            .collect(),
    )
}

pub fn byte_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        std::format!("{bytes} B")
    } else {
        std::format!("{value:.1} {}", UNITS[unit])
    }
}

/// Added, changed and deleted, in that order.
pub fn difference_counts(result: &ComparisonResult) -> [usize; 3] {
    let count = |action| {
        result
            .differences
            .iter()
            .filter(|d| d.action == action)
            .count()
    };
    [
        count(DifferenceAction::Add),
        count(DifferenceAction::Change),
        count(DifferenceAction::Delete),
    ]
}

/// "Table 12 · View 3", most frequent first.
pub fn object_counts(info: &PackageInfo) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for object in &info.objects {
        match counts
            .iter_mut()
            .find(|(kind, _)| *kind == object.object_type)
        {
            Some((_, count)) => *count += 1,
            None => counts.push((&object.object_type, 1)),
        }
    }
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts
        .iter()
        .map(|(kind, count)| std::format!("{kind} {count}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(json: serde_json::Value) -> PlanResult {
        serde_json::from_value(json).expect("plan")
    }

    fn table_drop() -> PlanResult {
        plan(serde_json::json!({
            "script": "DROP TABLE [dbo].[Old]",
            "operations": [{"action": "Drop", "type": "Table", "name": "[dbo].[Old]"}],
            "risks": [{"kind": "data_loss", "type": "Table", "name": "[dbo].[Old]"}],
            "fingerprint": "f", "runsCustomScripts": false,
        }))
    }

    fn empty_plan() -> PlanResult {
        plan(serde_json::json!({
            "script": "", "operations": [], "risks": [],
            "fingerprint": "f", "runsCustomScripts": false,
        }))
    }

    fn reviewed(mode: TargetMode, plan: PlanResult) -> Reviewed {
        let profile = sqlly_core::ConnectionProfile::sql_login(
            "c",
            "h",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        Reviewed {
            package: "a.dacpac".into(),
            target: ReviewedTarget::Database {
                profile: Box::new(profile),
                database: "Shop".into(),
                mode,
            },
            options: DeployOptions::default(),
            excluded: None,
            plan,
        }
    }

    #[test]
    fn a_destructive_update_asks_for_the_database_name() {
        let update = reviewed(TargetMode::UpdateExisting, table_drop());
        assert_eq!(update.name_to_type(), Some("Shop"));
        assert!(update.can_publish());
        assert_eq!(
            reviewed(TargetMode::CreateNew, table_drop()).name_to_type(),
            None
        );
    }

    #[test]
    fn an_update_with_nothing_to_do_cannot_be_published() {
        assert!(!reviewed(TargetMode::UpdateExisting, empty_plan()).can_publish());
        assert!(reviewed(TargetMode::CreateNew, empty_plan()).can_publish());
        let between = Reviewed {
            target: ReviewedTarget::Package("b.dacpac".into()),
            ..reviewed(TargetMode::UpdateExisting, table_drop())
        };
        assert!(!between.can_publish());
        assert_eq!(between.script_file_name(), "b-update.sql");
    }

    #[test]
    fn risks_name_what_is_lost() {
        let plan = table_drop();
        assert!(risk_text(&plan.risks[0]).contains("[dbo].[Old]"));
    }

    #[test]
    fn file_names_are_usable_everywhere() {
        assert_eq!(safe_file_name("a/b:c"), "a_b_c");
        assert_eq!(safe_file_name("  "), "database");
        assert_eq!(
            with_extension("/tmp/shop", "dacpac"),
            PathBuf::from("/tmp/shop.dacpac")
        );
        assert_eq!(
            with_extension(" /tmp/shop.dacpac ", "dacpac"),
            PathBuf::from("/tmp/shop.dacpac")
        );
        assert_eq!(
            with_extension("/tmp/shop", "bacpac"),
            PathBuf::from("/tmp/shop.bacpac")
        );
        // Kept, so the service can refuse it by name.
        assert_eq!(
            with_extension("/tmp/shop.zip", "dacpac"),
            PathBuf::from("/tmp/shop.zip")
        );
    }

    fn two_differences() -> ComparisonResult {
        serde_json::from_value(serde_json::json!({
            "equal": false,
            "differences": [
                {"key": "Change|Table|[dbo].[A]", "action": "change", "type": "Table",
                 "name": "[dbo].[A]", "details": [
                    {"action": "add", "type": "Column", "name": "[dbo].[A].[Email]"}]},
                {"key": "Delete|View|[dbo].[V]", "action": "delete", "type": "View",
                 "name": "[dbo].[V]", "details": [
                    {"action": "delete", "type": "Column", "name": "[dbo].[V].[Id]"}]},
            ],
        }))
        .expect("comparison")
    }

    #[test]
    fn differences_list_what_changed_inside_an_object() {
        let result = two_differences();
        assert_eq!(difference_counts(&result), [0, 1, 1]);
        let set = differences_set(&result, &HashSet::new(), false);
        let CellValue::String(details) = &set.rows[0][4] else {
            panic!("text cell");
        };
        assert!(details.ends_with("Column [Email]"), "{details}");
        assert_eq!(set.rows[1][4], CellValue::String(String::new()));
    }

    #[test]
    fn the_apply_column_says_what_the_script_will_do() {
        let result = two_differences();
        let [change, delete] = [&result.differences[0], &result.differences[1]];
        let none = HashSet::new();
        assert!(is_applied(change, &none, false));
        // Without dropping, a deletion is listed but never scripted.
        assert!(!is_applied(delete, &none, false));
        assert!(is_applied(delete, &none, true));
        let left_out: HashSet<String> = [change.key.clone()].into();
        assert!(!is_applied(change, &left_out, true));
        let labels = |excluded: &HashSet<String>, drops| {
            differences_set(&result, excluded, drops)
                .rows
                .iter()
                .map(|row| row[0].clone())
                .collect::<Vec<_>>()
        };
        assert_ne!(labels(&none, false), labels(&none, true));
        assert_ne!(labels(&none, true), labels(&left_out, true));
    }

    #[test]
    fn conflicts_name_the_objects_involved() {
        let result = two_differences();
        let mut plan = empty_plan();
        plan.conflicts = vec![sqlly_services::dacpac::SelectionConflict {
            key: "Delete|View|[dbo].[V]".into(),
            needed_by: vec!["Change|Table|[dbo].[A]".into(), "Gone|X|y".into()],
        }];
        let lines = conflict_lines(&plan, Some(&result));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("[dbo].[V]") && lines[0].contains("[dbo].[A]"));
        // A key the comparison does not know is shown as it is.
        assert!(lines[0].contains("Gone|X|y"));
    }

    fn table(schema: &str, name: &str, rows: u64, bytes: u64) -> TableEntry {
        TableEntry {
            schema: schema.into(),
            name: name.into(),
            rows: Some(rows),
            bytes: Some(bytes),
        }
    }

    #[test]
    fn tables_are_read_from_the_catalog_query() {
        let set = ToolQuerySet {
            columns: Vec::new(),
            rows: vec![
                vec![
                    CellValue::String("dbo".into()),
                    CellValue::String("Orders".into()),
                    CellValue::I64(1234),
                    CellValue::I64(16384),
                ],
                // A memory-optimized table has no allocation units.
                vec![
                    CellValue::String("sales".into()),
                    CellValue::String("Hot".into()),
                    CellValue::I64(5),
                    CellValue::Null,
                ],
                vec![CellValue::Null, CellValue::String("x".into())],
            ],
        };
        let tables = tables_from(&set);
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0], table("dbo", "Orders", 1234, 16384));
        assert_eq!(tables[1].bytes, None);
        assert!(tables[0].size_text().contains("1,234"));
        assert!(tables[0].size_text().contains("16.0 KB"));
    }

    #[test]
    fn names_with_dots_and_brackets_stay_one_name() {
        let odd = table("my.schema", "Order]Lines", 0, 0);
        assert_eq!(odd.quoted(), "[my.schema].[Order]]Lines]");
        // Same label, different tables: the key tells them apart.
        let a = table("a.b", "c", 0, 0);
        let b = table("a", "b.c", 0, 0);
        assert_eq!(a.label(), b.label());
        assert_ne!(a.quoted(), b.quoted());
    }

    #[test]
    fn the_filter_matches_every_word_in_any_case() {
        let tables = [
            table("dbo", "Orders", 1, 1),
            table("sales", "OrderLines", 1, 1),
            table("dbo", "Customers", 1, 1),
        ];
        assert_eq!(matching_tables(&tables, ""), [0, 1, 2]);
        assert_eq!(matching_tables(&tables, "order"), [0, 1]);
        assert_eq!(matching_tables(&tables, "SALES order"), [1]);
        assert!(matching_tables(&tables, "nothing").is_empty());
    }

    #[test]
    fn the_summary_counts_only_chosen_tables_that_exist() {
        let tables = [table("dbo", "A", 1, 1024), table("dbo", "B", 1, 2048)];
        let chosen: HashSet<String> = ["[dbo].[B]".to_string(), "[dbo].[Gone]".to_string()].into();
        assert_eq!(chosen_names(&tables, &chosen), ["[dbo].[B]"]);
        let summary = chosen_summary(&tables, &chosen);
        assert!(summary.contains('1') && summary.contains('2') && summary.contains("2.0 KB"));
        assert_eq!(byte_size(512), "512 B");
        assert_eq!(byte_size(1536), "1.5 KB");
    }

    #[test]
    fn variables_without_a_value_are_asked_for() {
        let info: PackageInfo = serde_json::from_value(serde_json::json!({
            "name": "n", "version": "1.0.0.0", "targetPlatform": "SQL Server 2022",
            "sizeBytes": 1, "checksumVerified": true, "containsTableData": false,
            "hasPreDeployScript": false, "hasPostDeployScript": false,
            "variables": ["Env", "Region"],
            "objects": [
                {"type": "View", "name": "v"},
                {"type": "Table", "name": "a"},
                {"type": "Table", "name": "b"},
            ],
        }))
        .expect("info");
        let mut options = DeployOptions::default();
        options.variables.insert("Env".into(), "dev".into());
        options.variables.insert("Region".into(), String::new());
        assert_eq!(missing_variables(&info, &options), ["Region"]);
        assert_eq!(object_counts(&info), "Table 2 · View 1");
    }
}
