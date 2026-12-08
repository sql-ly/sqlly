//! The grid cell menu's "Set Value" list for enum-like columns: PostgreSQL
//! enums, MySQL `ENUM`, and single-column `CHECK (col IN (...))` lists.
//!
//! `menu_items` has no `&App`, so the allowed values are loaded in the
//! background (the same metadata-only session FK labels use) into a shared
//! per-slot cell the menu provider reads. Until it lands the menu shows an
//! inert "Loading values…" entry instead of waiting.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use sqlly_core::{DatabaseType, ResultColumn};
use sqlly_datatable::ContextMenuItem;
use sqlly_services::row_editing::RowEditSession;

/// Values listed in the menu before the rest are left to the row editor.
pub(crate) const MENU_ENUM_LIMIT: usize = 30;

/// Action id prefix for picking a value; the value follows verbatim.
pub(crate) const SET_ENUM_PREFIX: &str = "cell_set_enum:";
/// The inert placeholder shown while the values load.
pub(crate) const ENUM_LOADING: &str = "cell_enum_loading";
/// Opens the row editor: a long value list, or a MySQL `SET` column.
pub(crate) const ENUM_ROW_EDITOR: &str = "cell_enum_row_editor";

/// The allowed values of one editable result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnumColumnChoices {
    pub values: Vec<String>,
    pub nullable: bool,
    /// A MySQL `SET`: a cell holds any combination of the values, which a
    /// one-click menu pick would overwrite, so it goes to the row editor.
    pub multi: bool,
}

/// What the menu knows about one result slot's enum columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum EnumMenuState {
    /// Not loaded and not coming: the result cannot be edited, or the
    /// metadata could not be read. The menu lists nothing.
    #[default]
    Unavailable,
    Loading,
    /// Keyed by result column index.
    Loaded(HashMap<usize, EnumColumnChoices>),
}

/// Shared between the results view (which fills it) and the slot's menu
/// provider (which reads it each time the menu opens).
pub(crate) type SharedEnumMenu = Rc<RefCell<EnumMenuState>>;

pub(crate) fn shared(state: EnumMenuState) -> SharedEnumMenu {
    Rc::new(RefCell::new(state))
}

/// Enum columns of `session` that the grid shows and the user may write,
/// keyed by result column.
pub(crate) fn choices_from_session(
    db: DatabaseType,
    session: &RowEditSession,
) -> HashMap<usize, EnumColumnChoices> {
    session
        .columns
        .iter()
        .filter(|column| !column.enum_values.is_empty() && column.is_editable())
        .filter_map(|column| {
            Some((
                column.result_ordinal?,
                EnumColumnChoices {
                    values: column.enum_values.clone(),
                    nullable: column.nullable,
                    multi: db == DatabaseType::MySql
                        && column.data_type.eq_ignore_ascii_case("set"),
                },
            ))
        })
        .collect()
}

/// Whether any column of a result could carry Set Value choices, judged from
/// the type names the result already reports, so a result of only numbers,
/// dates, binary and the like skips the metadata read. A PostgreSQL enum
/// reports its own type name and a MySQL `ENUM`/`SET` comes back as `enum`,
/// `set` or `char`; a `CHECK (col IN ('a', …))` list can sit on any text
/// column, so text, user-defined, and unknown (empty) types all count. Only
/// string lists are read, so numeric columns never qualify. Oracle has no
/// enum source at all.
pub(crate) fn result_may_have_enum_columns(db: DatabaseType, columns: &[ResultColumn]) -> bool {
    if db.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::OracleNet {
        return false;
    }
    columns
        .iter()
        .any(|column| !type_never_lists_values(&column.data_type))
}

/// A type whose values are never one of a string list: numbers, booleans,
/// dates and times, binary, and structured types. Array types (`_int4`,
/// `int[]`) follow their element type.
fn type_never_lists_values(data_type: &str) -> bool {
    let lower = data_type.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or_default().trim();
    let base = base.strip_suffix("[]").unwrap_or(base).trim();
    let base = base.strip_prefix('_').unwrap_or(base);
    let base = base.strip_suffix(" unsigned").unwrap_or(base).trim();
    matches!(
        base,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "integer"
            | "bigint"
            | "int2"
            | "int4"
            | "int8"
            | "serial"
            | "smallserial"
            | "bigserial"
            | "hugeint"
            | "uhugeint"
            | "ubigint"
            | "uinteger"
            | "usmallint"
            | "utinyint"
            | "real"
            | "float"
            | "float4"
            | "float8"
            | "double"
            | "double precision"
            | "decimal"
            | "numeric"
            | "money"
            | "smallmoney"
            | "bit"
            | "bool"
            | "boolean"
            | "date"
            | "time"
            | "timetz"
            | "time with time zone"
            | "time without time zone"
            | "timestamp"
            | "timestamptz"
            | "timestamp with time zone"
            | "timestamp without time zone"
            | "datetime"
            | "datetime2"
            | "datetimeoffset"
            | "smalldatetime"
            | "interval"
            | "year"
            | "binary"
            | "varbinary"
            | "blob"
            | "tinyblob"
            | "mediumblob"
            | "longblob"
            | "bytea"
            | "image"
            | "rowversion"
            | "uuid"
            | "uniqueidentifier"
            | "json"
            | "jsonb"
            | "xml"
            | "geometry"
            | "geography"
            | "hierarchyid"
            | "point"
            | "line"
            | "lseg"
            | "box"
            | "path"
            | "polygon"
            | "circle"
            | "inet"
            | "cidr"
            | "macaddr"
            | "macaddr8"
            | "tsvector"
            | "tsquery"
            | "oid"
            | "vector"
            | "null"
    )
}

/// The action id that stages `value`.
pub(crate) fn set_enum_action_id(value: &str) -> String {
    format!("{SET_ENUM_PREFIX}{value}")
}

/// The value a [`set_enum_action_id`] id stages.
pub(crate) fn parse_set_enum_action_id(id: &str) -> Option<&str> {
    id.strip_prefix(SET_ENUM_PREFIX)
}

/// Edit Cell submenu entries for the clicked cell. `result_column` is the
/// result column behind the click (`None` for the staged-edit marker
/// column); `current` is the cell's text, `None` when it is NULL.
/// `value_label` shortens a value for the menu.
pub(crate) fn menu_items(
    state: &EnumMenuState,
    result_column: Option<usize>,
    current: Option<&str>,
    value_label: &dyn Fn(&str) -> String,
) -> Vec<ContextMenuItem> {
    let Some(result_column) = result_column else {
        return Vec::new();
    };
    let choices = match state {
        EnumMenuState::Unavailable => return Vec::new(),
        EnumMenuState::Loading => {
            return vec![ContextMenuItem::action(
                ENUM_LOADING,
                crate::localization::text("results.grid_menu.edit_cell.enum_loading"),
            )];
        }
        EnumMenuState::Loaded(columns) => match columns.get(&result_column) {
            Some(choices) => choices,
            None => return Vec::new(),
        },
    };
    if choices.multi {
        return vec![ContextMenuItem::action(
            ENUM_ROW_EDITOR,
            crate::localization::text("results.grid_menu.edit_cell.enum_set_in_row_editor"),
        )];
    }
    let label = |shown: String, is_current: bool| {
        if is_current {
            crate::localization::format(
                "results.grid_menu.edit_cell.enum_current",
                &[("value", &shown)],
            )
        } else {
            shown
        }
    };
    let mut values: Vec<ContextMenuItem> = choices
        .values
        .iter()
        .take(MENU_ENUM_LIMIT)
        .map(|value| {
            ContextMenuItem::action(
                set_enum_action_id(value),
                label(value_label(value), current == Some(value.as_str())),
            )
        })
        .collect();
    if choices.values.len() > MENU_ENUM_LIMIT {
        values.push(ContextMenuItem::separator());
        values.push(ContextMenuItem::action(
            ENUM_ROW_EDITOR,
            crate::localization::format(
                "results.grid_menu.edit_cell.enum_more",
                &[(
                    "count",
                    &(choices.values.len() - MENU_ENUM_LIMIT).to_string(),
                )],
            ),
        ));
    }
    if choices.nullable {
        values.push(ContextMenuItem::separator());
        values.push(ContextMenuItem::action(
            crate::result_grid_menu::action_id::CELL_SET_NULL,
            label("NULL".to_string(), current.is_none()),
        ));
    }
    vec![ContextMenuItem::submenu(
        crate::localization::text("results.grid_menu.edit_cell.set_value_submenu"),
        values,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::row_editing::{RowEditColumn, TableTarget};

    fn column(name: &str, data_type: &str, ordinal: Option<usize>) -> RowEditColumn {
        RowEditColumn {
            name: name.into(),
            data_type: data_type.into(),
            char_max_length: None,
            precision: None,
            scale: None,
            nullable: false,
            is_primary_key: false,
            is_identity: false,
            is_computed: false,
            is_rowversion: false,
            default_definition: None,
            result_ordinal: ordinal,
            enum_values: Vec::new(),
        }
    }

    fn result_columns(types: &[&str]) -> Vec<ResultColumn> {
        types
            .iter()
            .enumerate()
            .map(|(i, data_type)| ResultColumn {
                name: format!("c{i}"),
                data_type: (*data_type).into(),
                nullable: true,
            })
            .collect()
    }

    #[test]
    fn results_of_only_non_text_types_skip_the_enum_read() {
        for (db, types) in [
            (
                DatabaseType::Postgres,
                &[
                    "int4",
                    "numeric",
                    "timestamptz",
                    "bytea",
                    "uuid",
                    "_int4",
                    "jsonb",
                    "bool",
                ][..],
            ),
            (
                DatabaseType::MySql,
                &[
                    "int unsigned",
                    "decimal",
                    "datetime",
                    "blob",
                    "json",
                    "year",
                ][..],
            ),
            (
                DatabaseType::SqlServer,
                &[
                    "int",
                    "money",
                    "datetime2",
                    "varbinary",
                    "uniqueidentifier",
                    "bit",
                ][..],
            ),
            (
                DatabaseType::Sqlite,
                &["integer", "real", "blob", "decimal(10,2)"][..],
            ),
        ] {
            assert!(
                !result_may_have_enum_columns(db, &result_columns(types)),
                "{db:?} {types:?}"
            );
        }
        assert!(!result_may_have_enum_columns(DatabaseType::Postgres, &[]));
    }

    #[test]
    fn any_column_that_could_hold_a_value_list_keeps_the_read() {
        for (db, data_type) in [
            // PostgreSQL enums report their own type name; CHECK lists sit on text.
            (DatabaseType::Postgres, "order_status"),
            (DatabaseType::Postgres, "_order_status"),
            (DatabaseType::Postgres, "text"),
            (DatabaseType::Postgres, "varchar"),
            // MySQL ENUM/SET arrive as enum/set or plain char.
            (DatabaseType::MySql, "enum"),
            (DatabaseType::MySql, "set"),
            (DatabaseType::MySql, "char"),
            (DatabaseType::SqlServer, "nvarchar"),
            (DatabaseType::SqlServer, "varchar"),
            (DatabaseType::Sqlite, "text"),
            (DatabaseType::Sqlite, "varchar(20)"),
            // An expression or untyped SQLite column: unknown, so keep it.
            (DatabaseType::Sqlite, ""),
        ] {
            assert!(
                result_may_have_enum_columns(db, &result_columns(&["int", data_type])),
                "{db:?} {data_type:?}"
            );
        }
    }

    #[test]
    fn oracle_never_reads_enum_values() {
        assert!(!result_may_have_enum_columns(
            DatabaseType::Oracle,
            &result_columns(&["varchar2", "nvarchar2", "char"])
        ));
    }

    fn session(columns: Vec<RowEditColumn>) -> RowEditSession {
        RowEditSession {
            target: TableTarget {
                schema: "public".into(),
                table: "orders".into(),
            },
            key_columns: vec!["id".into()],
            rowversion_column: None,
            original_row: vec![sqlly_core::CellValue::Null; columns.len()],
            columns,
            foreign_keys: Vec::new(),
            fk_display: Vec::new(),
            check_constraints: Vec::new(),
            incoming_foreign_keys: Vec::new(),
        }
    }

    fn loaded(result_column: usize, choices: EnumColumnChoices) -> EnumMenuState {
        EnumMenuState::Loaded(HashMap::from([(result_column, choices)]))
    }

    fn status(values: &[&str], nullable: bool) -> EnumColumnChoices {
        EnumColumnChoices {
            values: values.iter().map(|v| (*v).to_string()).collect(),
            nullable,
            multi: false,
        }
    }

    fn plain(value: &str) -> String {
        value.to_string()
    }

    /// (id, label) of every action, flattening submenus.
    fn actions(items: &[ContextMenuItem]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for item in items {
            match item {
                ContextMenuItem::Action { id, label } => out.push((id.clone(), label.clone())),
                ContextMenuItem::Submenu { items, .. } => out.extend(actions(items)),
                _ => {}
            }
        }
        out
    }

    fn current_label(value: &str) -> String {
        crate::localization::format(
            "results.grid_menu.edit_cell.enum_current",
            &[("value", value)],
        )
    }

    #[test]
    fn enum_column_lists_its_values_in_a_set_value_submenu_with_the_current_one_marked() {
        let state = loaded(1, status(&["open", "shipped", "closed"], false));
        let items = menu_items(&state, Some(1), Some("shipped"), &plain);
        let [ContextMenuItem::Submenu { label, .. }] = items.as_slice() else {
            panic!("expected one Set Value submenu, got {items:?}");
        };
        assert_eq!(
            label,
            &crate::localization::text("results.grid_menu.edit_cell.set_value_submenu")
        );
        assert_eq!(
            actions(&items),
            vec![
                ("cell_set_enum:open".to_string(), "open".to_string()),
                (
                    "cell_set_enum:shipped".to_string(),
                    current_label("shipped")
                ),
                ("cell_set_enum:closed".to_string(), "closed".to_string()),
            ]
        );
    }

    #[test]
    fn nullable_enum_column_ends_with_a_null_choice() {
        let state = loaded(0, status(&["a", "b"], true));
        let listed = actions(&menu_items(&state, Some(0), Some("a"), &plain));
        assert_eq!(
            listed.last(),
            Some(&(
                crate::result_grid_menu::action_id::CELL_SET_NULL.to_string(),
                "NULL".to_string()
            ))
        );
        // A NULL cell marks the NULL choice as current.
        let listed = actions(&menu_items(&state, Some(0), None, &plain));
        assert_eq!(
            listed.last().map(|(_, l)| l.clone()),
            Some(current_label("NULL"))
        );
        assert!(listed.iter().all(|(_, l)| l != &current_label("a")));
    }

    #[test]
    fn non_nullable_enum_column_has_no_null_choice() {
        let state = loaded(0, status(&["a", "b"], false));
        let listed = actions(&menu_items(&state, Some(0), None, &plain));
        assert!(
            listed
                .iter()
                .all(|(id, _)| id != crate::result_grid_menu::action_id::CELL_SET_NULL)
        );
    }

    #[test]
    fn non_enum_column_lists_nothing() {
        let state = loaded(1, status(&["a", "b"], true));
        assert!(menu_items(&state, Some(0), Some("x"), &plain).is_empty());
        assert!(menu_items(&EnumMenuState::Unavailable, Some(0), None, &plain).is_empty());
        // The staged-edit marker column has no result column.
        assert!(menu_items(&state, None, None, &plain).is_empty());
    }

    #[test]
    fn values_still_loading_show_an_inert_placeholder() {
        let items = menu_items(&EnumMenuState::Loading, Some(0), None, &plain);
        assert_eq!(
            actions(&items),
            vec![(
                ENUM_LOADING.to_string(),
                crate::localization::text("results.grid_menu.edit_cell.enum_loading")
            )]
        );
    }

    #[test]
    fn long_value_lists_are_capped_with_a_row_editor_entry() {
        let values: Vec<String> = (0..45).map(|i| format!("v{i}")).collect();
        let refs: Vec<&str> = values.iter().map(String::as_str).collect();
        let state = loaded(0, status(&refs, false));
        let listed = actions(&menu_items(&state, Some(0), None, &plain));
        let picks = listed
            .iter()
            .filter(|(id, _)| id.starts_with(SET_ENUM_PREFIX))
            .count();
        assert_eq!(picks, MENU_ENUM_LIMIT);
        assert_eq!(
            listed.last(),
            Some(&(
                ENUM_ROW_EDITOR.to_string(),
                crate::localization::format(
                    "results.grid_menu.edit_cell.enum_more",
                    &[("count", "15")]
                )
            ))
        );
    }

    #[test]
    fn exactly_the_cap_lists_every_value_without_more() {
        let values: Vec<String> = (0..MENU_ENUM_LIMIT).map(|i| format!("v{i}")).collect();
        let refs: Vec<&str> = values.iter().map(String::as_str).collect();
        let listed = actions(&menu_items(
            &loaded(0, status(&refs, false)),
            Some(0),
            None,
            &plain,
        ));
        assert_eq!(listed.len(), MENU_ENUM_LIMIT);
        assert!(listed.iter().all(|(id, _)| id != ENUM_ROW_EDITOR));
    }

    #[test]
    fn mysql_set_column_goes_to_the_row_editor() {
        let mut choices = status(&["red", "green"], true);
        choices.multi = true;
        let listed = actions(&menu_items(
            &loaded(0, choices),
            Some(0),
            Some("red"),
            &plain,
        ));
        assert_eq!(
            listed,
            vec![(
                ENUM_ROW_EDITOR.to_string(),
                crate::localization::text("results.grid_menu.edit_cell.enum_set_in_row_editor")
            )]
        );
    }

    #[test]
    fn value_labels_are_shortened_but_ids_keep_the_full_value() {
        let long = "x".repeat(200);
        let state = loaded(0, status(&[long.as_str()], false));
        let listed = actions(&menu_items(&state, Some(0), None, &|v: &str| {
            v.chars().take(5).collect()
        }));
        assert_eq!(
            listed,
            vec![(set_enum_action_id(&long), "xxxxx".to_string())]
        );
        assert_eq!(parse_set_enum_action_id(&listed[0].0), Some(long.as_str()));
    }

    #[test]
    fn set_enum_ids_round_trip_any_text() {
        for value in ["", "a:b", "with space", "ünï"] {
            assert_eq!(
                parse_set_enum_action_id(&set_enum_action_id(value)),
                Some(value)
            );
        }
        assert_eq!(parse_set_enum_action_id("cell_set_null"), None);
    }

    #[test]
    fn choices_come_from_projected_editable_enum_columns_only() {
        let mut status = column("status", "status_enum", Some(1));
        status.enum_values = vec!["open".into(), "closed".into()];
        status.nullable = true;
        let mut hidden = column("kind", "text", None);
        hidden.enum_values = vec!["a".into()];
        let mut key = column("id", "text", Some(0));
        key.is_primary_key = true;
        key.enum_values = vec!["k".into()];
        let plain = column("note", "text", Some(2));
        let choices = choices_from_session(
            DatabaseType::Postgres,
            &session(vec![key, status, hidden, plain]),
        );
        assert_eq!(
            choices,
            HashMap::from([(
                1,
                EnumColumnChoices {
                    values: vec!["open".into(), "closed".into()],
                    nullable: true,
                    multi: false,
                }
            )])
        );
    }

    #[test]
    fn mysql_set_columns_are_marked_multi() {
        let mut tags = column("tags", "set", Some(0));
        tags.enum_values = vec!["a".into(), "b".into()];
        let mut size = column("size", "enum", Some(1));
        size.enum_values = vec!["s".into(), "m".into()];
        let choices = choices_from_session(DatabaseType::MySql, &session(vec![tags, size]));
        assert!(choices[&0].multi);
        assert!(!choices[&1].multi);
    }
}
