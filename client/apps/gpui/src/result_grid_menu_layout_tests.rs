//! Guards for the results grid's context-menu layout: reorganising it
//! (grouping into submenus, reordering) must never drop or add an action, the
//! top level stays short, and no submenu is ever empty.

use super::*;
use sqlly_datatable::{CellValue as GridCell, ColumnContext, ColumnKind, ContextMenuSelection};
use sqlly_lang::sqlmodel::DatabaseType;
use std::path::Path;

fn cell_target(column_index: usize) -> ContextMenuTarget {
    ContextMenuTarget::Cell {
        display_row_index: 0,
        source_row_index: 0,
        column_index,
    }
}

fn columns(kinds: &[(&str, ColumnKind)]) -> Vec<ColumnContext> {
    kinds
        .iter()
        .enumerate()
        .map(|(index, (name, kind))| ColumnContext {
            index,
            name: (*name).into(),
            kind: *kind,
        })
        .collect()
}

fn result_columns(types: &[(&str, &str)]) -> Vec<ResultColumn> {
    types
        .iter()
        .map(|(name, data_type)| ResultColumn {
            name: (*name).into(),
            data_type: (*data_type).into(),
            nullable: true,
        })
        .collect()
}

/// A provider for one grid whose columns are `types` (name, engine type),
/// with the column snapshot the host passes, so the WHERE dry run is live.
fn provider(db: DatabaseType, types: &[(&str, &str)]) -> ResultGridMenuProvider {
    ResultGridMenuProvider::new(WeakEntity::new_invalid(), None, 0)
        .with_export_prefs(ExportPreferences::default())
        .with_source_db(Some(db))
        .with_column_types(types.iter().map(|(_, t)| (*t).to_string()).collect())
        .with_columns(result_columns(types), 0)
}

/// One single-row request over `values` with the clicked target.
fn request(
    target: ContextMenuTarget,
    selection: Option<ContextMenuSelection>,
    cols: &[(&str, ColumnKind)],
    values: Vec<GridCell>,
) -> ContextMenuRequest {
    ContextMenuRequest::for_test(target, selection, vec![values], columns(cols))
}

fn row_header_target() -> ContextMenuTarget {
    ContextMenuTarget::RowHeader {
        display_row_index: 0,
        source_row_index: 0,
    }
}

fn keyless_tag() -> crate::row_key_choices::KeylessTable {
    crate::row_key_choices::KeylessTable {
        target: sqlly_services::row_editing::TableTarget {
            schema: "dbo".into(),
            table: "tag".into(),
        },
        columns: Vec::new(),
    }
}

/// The `int_text` grid over `table` (`None`: the table has a primary key, or
/// its metadata has not loaded), where the user picked `picked` for any
/// table.
fn row_key_provider(
    table: Option<crate::row_key_choices::KeylessTable>,
    picked: Option<Vec<String>>,
) -> ResultGridMenuProvider {
    let shared = crate::row_key_choices::SharedKeylessTable::default();
    *shared.borrow_mut() = table;
    provider(
        DatabaseType::SqlServer,
        &[("id", "int"), ("name", "nvarchar")],
    )
    .with_row_key_menu(shared, std::rc::Rc::new(move |_| picked.clone()))
}

/// A crypto wallet address: text that merely starts with `0x`.
const WALLET: &str = "0x52908400098527886E0F7030069857D2E4169EE7";

/// Every context the grid opens a menu in, by name.
pub(super) fn scenarios() -> Vec<(&'static str, Vec<ContextMenuItem>)> {
    let int_text = [("id", "int"), ("name", "nvarchar")];
    let int_text_kinds = [("id", ColumnKind::Integer), ("name", ColumnKind::Text)];
    let row = || vec![GridCell::Integer(7), GridCell::Text("hello".into())];
    let mut out = Vec::new();

    out.push((
        "column header / int",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&request(
            ContextMenuTarget::ColumnHeader { column_index: 0 },
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    out.push((
        "column header / decimal",
        provider(DatabaseType::SqlServer, &[("price", "decimal(10,2)")]).menu_items(&request(
            ContextMenuTarget::ColumnHeader { column_index: 0 },
            None,
            &[("price", ColumnKind::Decimal)],
            vec![GridCell::Decimal(1.5)],
        )),
    ));
    let mut fk = std::collections::HashMap::new();
    fk.insert(
        0,
        FkLabelHeaderMenuInfo {
            local_column: "customer_id".into(),
            display_column: "name".into(),
            column_label_on: true,
            show_fk_labels: true,
        },
    );
    out.push((
        "column header / labelled foreign key",
        provider(DatabaseType::Postgres, &[("customer_id", "int4")])
            .with_fk_label_headers(fk)
            .menu_items(&request(
                ContextMenuTarget::ColumnHeader { column_index: 0 },
                None,
                &[("customer_id", ColumnKind::Integer)],
                vec![GridCell::Integer(3)],
            )),
    ));
    out.push((
        "cell / text",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&request(
            cell_target(1),
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    // Kusto results: the KQL Add to Query submenu replaces the SQL WHERE
    // items (no `where_*` action may appear here).
    out.push((
        "cell / kusto text",
        provider(DatabaseType::Kusto, &[("id", "long"), ("name", "string")]).menu_items(&request(
            cell_target(1),
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    out.push((
        "cell / integer",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&request(
            cell_target(0),
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    out.push((
        "cell / integer via relay",
        provider(DatabaseType::Postgres, &[("id", "int4"), ("name", "text")])
            .with_relay_route(true)
            .menu_items(&request(cell_target(0), None, &int_text_kinds, row())),
    ));
    out.push((
        "cell / NULL",
        provider(DatabaseType::MySql, &int_text).menu_items(&request(
            cell_target(1),
            None,
            &int_text_kinds,
            vec![GridCell::Integer(7), GridCell::None],
        )),
    ));
    out.push((
        "cell / boolean",
        provider(DatabaseType::Postgres, &[("active", "bool")]).menu_items(&request(
            cell_target(0),
            None,
            &[("active", ColumnKind::Boolean)],
            vec![GridCell::Boolean(true)],
        )),
    ));
    let enum_menu = |state| crate::cell_enum_menu::shared(state);
    let order_status = || {
        crate::cell_enum_menu::EnumMenuState::Loaded(std::collections::HashMap::from([(
            1,
            crate::cell_enum_menu::EnumColumnChoices {
                values: vec!["open".into(), "shipped".into(), "closed".into()],
                nullable: true,
                multi: false,
            },
        )]))
    };
    let enum_kinds = [("id", ColumnKind::Integer), ("status", ColumnKind::Text)];
    let enum_types = [("id", "int4"), ("status", "order_status")];
    out.push((
        "cell / enum",
        provider(DatabaseType::Postgres, &enum_types)
            .with_enum_menu(enum_menu(order_status()))
            .menu_items(&request(
                cell_target(1),
                None,
                &enum_kinds,
                vec![GridCell::Integer(7), GridCell::Text("shipped".into())],
            )),
    ));
    out.push((
        "cell / enum loading",
        provider(DatabaseType::Postgres, &enum_types)
            .with_enum_menu(enum_menu(crate::cell_enum_menu::EnumMenuState::Loading))
            .menu_items(&request(
                cell_target(1),
                None,
                &enum_kinds,
                vec![GridCell::Integer(7), GridCell::Text("shipped".into())],
            )),
    ));
    out.push((
        "cell / JSON",
        provider(DatabaseType::Postgres, &[("doc", "jsonb")]).menu_items(&request(
            cell_target(0),
            None,
            &[("doc", ColumnKind::Text)],
            vec![GridCell::Text("{\"a\": 1}".into())],
        )),
    ));
    out.push((
        "cell / cut preview",
        provider(DatabaseType::Sqlite, &[("notes", "TEXT")]).menu_items(&request(
            cell_target(0),
            None,
            &[("notes", ColumnKind::Text)],
            vec![GridCell::Text("It's a long note … [2.4 MiB]".into())],
        )),
    ));
    out.push((
        "cell / binary",
        provider(
            DatabaseType::SqlServer,
            &[("id", "int"), ("hash", "varbinary")],
        )
        .menu_items(&request(
            cell_target(1),
            None,
            &[("id", ColumnKind::Integer), ("hash", ColumnKind::Text)],
            vec![GridCell::Integer(7), GridCell::Text("<16 bytes>".into())],
        )),
    ));
    out.push((
        "cell / hex-looking text",
        provider(DatabaseType::Postgres, &[("wallet", "text")]).menu_items(&request(
            cell_target(0),
            None,
            &[("wallet", ColumnKind::Text)],
            vec![GridCell::Text(WALLET.into())],
        )),
    ));
    out.push((
        "cell / masked",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&request(
            cell_target(1),
            None,
            &int_text_kinds,
            vec![GridCell::Integer(7), GridCell::Text("••••abcd".into())],
        )),
    ));
    out.push((
        "multi-cell / one column",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&ContextMenuRequest::for_test(
            cell_target(0),
            Some(ContextMenuSelection {
                row_start: 0,
                row_end: 1,
                column_start: 0,
                column_end: 0,
            }),
            vec![
                vec![GridCell::Integer(7), GridCell::Text("a".into())],
                vec![GridCell::Integer(8), GridCell::Text("b".into())],
            ],
            columns(&int_text_kinds),
        )),
    ));
    out.push((
        "multi-cell / two json cells in a row",
        provider(
            DatabaseType::Postgres,
            &[("before", "jsonb"), ("after", "jsonb")],
        )
        .menu_items(&ContextMenuRequest::for_test(
            cell_target(1),
            Some(ContextMenuSelection {
                row_start: 0,
                row_end: 0,
                column_start: 0,
                column_end: 1,
            }),
            vec![vec![
                GridCell::Text(r#"{"a":1}"#.into()),
                GridCell::Text(r#"{"a":2}"#.into()),
            ]],
            columns(&[("before", ColumnKind::Text), ("after", ColumnKind::Text)]),
        )),
    ));
    out.push((
        "multi-cell / rectangle",
        provider(DatabaseType::Postgres, &[("id", "int4"), ("name", "text")]).menu_items(
            &ContextMenuRequest::for_test(
                cell_target(0),
                Some(ContextMenuSelection {
                    row_start: 0,
                    row_end: 1,
                    column_start: 0,
                    column_end: 1,
                }),
                vec![
                    vec![GridCell::Integer(7), GridCell::Text("a".into())],
                    vec![GridCell::Integer(8), GridCell::Text("b".into())],
                ],
                columns(&int_text_kinds),
            ),
        ),
    ));
    out.push((
        "row header",
        provider(DatabaseType::SqlServer, &int_text).menu_items(&request(
            ContextMenuTarget::RowHeader {
                display_row_index: 0,
                source_row_index: 0,
            },
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    out.push((
        "row header / table with a picked key",
        row_key_provider(Some(keyless_tag()), Some(vec!["code".into()])).menu_items(&request(
            row_header_target(),
            None,
            &int_text_kinds,
            row(),
        )),
    ));
    out.push((
        "cell / redis key listing",
        provider(
            DatabaseType::Redis,
            &[
                ("key", "string"),
                ("type", "string"),
                ("ttl_seconds", "integer"),
            ],
        )
        .menu_items(&request(
            cell_target(0),
            None,
            &[
                ("key", ColumnKind::Text),
                ("type", ColumnKind::Text),
                ("ttl_seconds", ColumnKind::Integer),
            ],
            vec![
                GridCell::Text("user:1".into()),
                GridCell::Text("hash".into()),
                GridCell::Integer(60),
            ],
        )),
    ));
    out.push((
        "pivot / cell",
        ResultGridMenuProvider::new_pivot(WeakEntity::new_invalid(), None, 0)
            .with_export_prefs(ExportPreferences::default())
            .menu_items(&request(cell_target(0), None, &int_text_kinds, row())),
    ));
    out
}

/// On Kusto results the SQL WHERE builders (and Active Filters to WHERE)
/// are gone; the KQL Add to Query actions take their place.
#[test]
fn kusto_cells_offer_kql_stages_not_sql_where() {
    let (_, items) = scenarios()
        .into_iter()
        .find(|(name, _)| *name == "cell / kusto text")
        .expect("kusto scenario");
    let mut lines = Vec::new();
    flatten(&items, &mut lines);
    assert!(
        !lines.iter().any(|l| l.starts_with("where_")),
        "SQL WHERE items on Kusto results: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("kql_filter_to_value ::"))
    );
    assert!(lines.iter().any(|l| l.starts_with("kql_exclude_value ::")));
    // SQL-shaped copies, foreign-key navigation and cell edits have nothing
    // to act on in Kusto.
    for gone in [
        "copy_sql_in_list",
        "copy_sql_update",
        "fk_open_referenced",
        "cell_set_null",
    ] {
        assert!(
            !lines.iter().any(|l| l.starts_with(gone)),
            "{gone} offered on Kusto results: {lines:?}"
        );
    }
    assert!(lines.iter().any(|l| l.starts_with("cell_details ::")));
}

/// Every choosable action in `items`, depth first, as `id :: label`.
pub(super) fn flatten(items: &[ContextMenuItem], out: &mut Vec<String>) {
    for item in items {
        match item {
            ContextMenuItem::Action { id, label } => out.push(format!("{id} :: {label}")),
            ContextMenuItem::BuiltIn(action) => out.push(format!("builtin :: {action:?}")),
            ContextMenuItem::Separator => {}
            ContextMenuItem::Submenu { items, .. } => flatten(items, out),
        }
    }
}

/// The before-and-after contract of any reorganisation: the set of actions
/// each grid context offers (with their labels) never changes. Sorted, so a
/// reorder alone passes; an added or dropped action fails against the
/// fixture.
#[test]
fn grid_menus_keep_every_action() {
    if sqlly_core::release::everything_on() {
        return;
    }
    let mut text = String::from(
        "# Every action reachable from each results-grid context menu, sorted.\n\
         # Generated by sqlly-gpui result_grid_menu::layout_tests (SQLLY_UPDATE_GOLDEN=1 to refresh).\n",
    );
    for (name, items) in scenarios() {
        let mut lines = Vec::new();
        flatten(&items, &mut lines);
        lines.sort();
        text.push_str(&format!("### {name}\n"));
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/grid-menus/actions.txt");
    assert!(
        sqlly_testkit::golden::GoldenTest::compare(&text, &fixture).expect("fixture"),
        "a results-grid menu gained or lost an action; if that is intended, refresh with SQLLY_UPDATE_GOLDEN=1 cargo test -p sqlly-gpui --lib grid_menus_keep_every_action"
    );
}

/// Top-level entries and separator-delimited groups of one menu level.
fn shape(items: &[ContextMenuItem]) -> (usize, usize) {
    let entries = items
        .iter()
        .filter(|i| !matches!(i, ContextMenuItem::Separator))
        .count();
    let groups = 1 + items
        .iter()
        .filter(|i| matches!(i, ContextMenuItem::Separator))
        .count();
    (entries, groups)
}

/// The everyday actions stay at the top level and the long tail lives in
/// submenus, so no grid menu outgrows a glance.
#[test]
fn grid_menus_stay_short() {
    let mut report = Vec::new();
    let mut too_big = false;
    for (name, items) in scenarios() {
        let (entries, groups) = shape(&items);
        report.push(format!("{name}: {entries} entries / {groups} groups"));
        too_big |= entries > 12 || groups > 4;
    }
    if std::env::var_os("SQLLY_MENU_REPORT").is_some() {
        eprintln!("{}", report.join("\n"));
    }
    assert!(
        !too_big,
        "a grid menu has more than 12 top-level entries or 4 groups:\n{}",
        report.join("\n")
    );
}

fn assert_no_empty_submenus(name: &str, items: &[ContextMenuItem]) {
    for item in items {
        if let ContextMenuItem::Submenu { label, items } = item {
            assert!(
                items
                    .iter()
                    .any(|i| !matches!(i, ContextMenuItem::Separator)),
                "{name}: submenu {label} is empty"
            );
            assert!(
                !matches!(items.first(), Some(ContextMenuItem::Separator))
                    && !matches!(items.last(), Some(ContextMenuItem::Separator))
                    && !items.windows(2).any(|w| {
                        matches!(w[0], ContextMenuItem::Separator)
                            && matches!(w[1], ContextMenuItem::Separator)
                    }),
                "{name}: submenu {label} has stray separators"
            );
            assert_no_empty_submenus(name, items);
        }
    }
}

/// A submenu whose items were all gated away is dropped, never shown empty.
#[test]
fn grid_menus_never_show_an_empty_submenu() {
    for (name, items) in scenarios() {
        assert_no_empty_submenus(name, &items);
    }
}

fn row_header_ids(provider: &ResultGridMenuProvider) -> Vec<String> {
    let kinds = [("id", ColumnKind::Integer), ("name", ColumnKind::Text)];
    ids(&provider.menu_items(&request(
        row_header_target(),
        None,
        &kinds,
        vec![GridCell::Integer(7), GridCell::Text("hello".into())],
    )))
}

/// Change Row Key Columns… closes the Row submenu, after a separator, only
/// when the table has no primary key and the user picked its key columns.
#[test]
fn change_row_key_shows_only_for_a_picked_key() {
    let items =
        row_key_provider(Some(keyless_tag()), Some(vec!["code".into()])).menu_items(&request(
            row_header_target(),
            None,
            &[("id", ColumnKind::Integer), ("name", ColumnKind::Text)],
            vec![GridCell::Integer(7), GridCell::Text("hello".into())],
        ));
    let row = submenu(
        &items,
        &crate::localization::text("results.grid_menu.row.submenu"),
    );
    assert!(matches!(
        &row[row.len() - 2..],
        [ContextMenuItem::Separator, ContextMenuItem::Action { id, label }]
            if id == action_id::CHANGE_ROW_KEY && label == "Change Row Key Columns…"
    ));

    let offered = |provider: &ResultGridMenuProvider| {
        row_header_ids(provider)
            .iter()
            .any(|id| id == action_id::CHANGE_ROW_KEY)
    };
    // No key picked yet: the row actions ask for one when they need it.
    assert!(!offered(&row_key_provider(Some(keyless_tag()), None)));
    assert!(!offered(&row_key_provider(
        Some(keyless_tag()),
        Some(Vec::new())
    )));
    // A table with a real primary key never offers it, whatever is stored.
    assert!(!offered(&row_key_provider(None, Some(vec!["code".into()]))));
    // Grids the host gives no row-key state (pivot, transposed) never do.
    assert!(!offered(&provider(
        DatabaseType::SqlServer,
        &[("id", "int"), ("name", "nvarchar")]
    )));
}

/// The cell menu has no row actions, so no key change either.
#[test]
fn change_row_key_stays_off_the_cell_menu() {
    let items =
        row_key_provider(Some(keyless_tag()), Some(vec!["code".into()])).menu_items(&request(
            cell_target(0),
            None,
            &[("id", ColumnKind::Integer), ("name", ColumnKind::Text)],
            vec![GridCell::Integer(7), GridCell::Text("hello".into())],
        ));
    assert!(!ids(&items).iter().any(|id| id == action_id::CHANGE_ROW_KEY));
}

fn submenu<'a>(items: &'a [ContextMenuItem], label: &str) -> &'a [ContextMenuItem] {
    items
        .iter()
        .find_map(|i| match i {
            ContextMenuItem::Submenu { label: l, items } if l == label => Some(items.as_slice()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {label} submenu in {items:?}"))
}

fn ids(items: &[ContextMenuItem]) -> Vec<String> {
    let mut out = Vec::new();
    flatten(items, &mut out);
    out.into_iter()
        .map(|line| line.split(" :: ").next().unwrap_or_default().to_string())
        .collect()
}

/// The WHERE items moved into Filter keep the dry-run gate: a binary value
/// whose bytes the menu can't compare as text gets no text patterns there,
/// and the most common comparison sits on the top level, once.
#[test]
fn filter_submenu_keeps_the_where_dry_run() {
    let items = scenarios()
        .into_iter()
        .find(|(name, _)| *name == "cell / binary")
        .map(|(_, items)| items)
        .expect("scenario");
    let filter = ids(submenu(&items, "Filter"));
    assert!(
        filter.iter().any(|id| id == action_id::WHERE_IS_NULL),
        "{filter:?}"
    );
    for pattern in [
        action_id::WHERE_LIKE,
        action_id::WHERE_STARTS_WITH,
        action_id::WHERE_ENDS_WITH,
    ] {
        assert!(
            !filter.iter().any(|id| id == pattern),
            "{pattern} offered: {filter:?}"
        );
    }

    let text = scenarios()
        .into_iter()
        .find(|(name, _)| *name == "cell / text")
        .map(|(_, items)| items)
        .expect("scenario");
    let top: Vec<&str> = text
        .iter()
        .filter_map(|i| match i {
            ContextMenuItem::Action { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert!(top.contains(&action_id::WHERE_EQUALS), "{top:?}");
    let all = ids(&text);
    assert_eq!(
        all.iter()
            .filter(|id| *id == action_id::WHERE_EQUALS)
            .count(),
        1,
        "promoted, not duplicated"
    );
    assert!(
        ids(submenu(&text, "Filter"))
            .iter()
            .any(|id| id == action_id::WHERE_LIKE)
    );
}

const BINARY_ONLY: [&str; 3] = [
    action_id::VIEW_AS_HEX,
    action_id::CELL_SAVE_FILE,
    action_id::CELL_LOAD_FILE,
];

fn cell_menu_ids(db: DatabaseType, data_type: &str, kind: ColumnKind, value: &str) -> Vec<String> {
    ids(&provider(db, &[("c", data_type)]).menu_items(&request(
        cell_target(0),
        None,
        &[("c", kind)],
        vec![GridCell::Text(value.into())],
    )))
}

/// Whether a cell is binary comes from its column's type, not from text
/// that happens to start with `0x`: a wallet address in a text column gets
/// the text menu (transforms, the plain value viewer), never View as Hex or
/// the binary file actions.
#[test]
fn hex_looking_text_in_a_text_column_gets_the_text_menu() {
    for (db, data_type) in [
        (DatabaseType::Postgres, "text"),
        (DatabaseType::SqlServer, "nvarchar(42)"),
        (DatabaseType::MySql, "varchar(64)"),
        (DatabaseType::Sqlite, "TEXT"),
    ] {
        for value in [WALLET, "0xdeadbeef", "deadbeefcafe"] {
            let ids = cell_menu_ids(db, data_type, ColumnKind::Text, value);
            for binary in BINARY_ONLY {
                assert!(
                    !ids.iter().any(|id| id == binary),
                    "{db:?} {data_type} {value}: {binary} offered: {ids:?}"
                );
            }
            assert!(
                ids.iter().any(|id| id == "cell_transform_upper"),
                "{db:?} {data_type} {value}: no transforms: {ids:?}"
            );
            assert!(
                ids.iter().any(|id| id == action_id::STRUCTURED_DATA_PRETTY),
                "{db:?} {data_type} {value}: no value viewer: {ids:?}"
            );
            assert!(
                ids.iter().any(|id| id == action_id::QUICK_FILTER_EQ),
                "{db:?} {data_type} {value}: filters as text: {ids:?}"
            );
        }
    }
}

/// A genuine binary column keeps the binary actions, whether the grid
/// shows its bytes as hex (a `binary=hex` directive) or as the `<N bytes>`
/// stand-in, and its bytes are never offered text transforms.
#[test]
fn binary_columns_keep_the_binary_menu() {
    for (db, data_type) in [
        (DatabaseType::SqlServer, "varbinary(32)"),
        (DatabaseType::Postgres, "bytea"),
        (DatabaseType::MySql, "blob"),
        (DatabaseType::Sqlite, "BLOB"),
    ] {
        for value in ["0xDEADBEEF", "<16 bytes>"] {
            let ids = cell_menu_ids(db, data_type, ColumnKind::Text, value);
            for binary in BINARY_ONLY {
                assert!(
                    ids.iter().any(|id| id == binary),
                    "{db:?} {data_type} {value}: no {binary}: {ids:?}"
                );
            }
            assert!(
                !ids.iter().any(|id| id.starts_with("cell_transform_")),
                "{db:?} {data_type} {value}: transforms on bytes: {ids:?}"
            );
        }
    }
    // Bytes under a column the engine does not call binary (SQLite's
    // dynamic typing) show as the stand-in, which still reads as bytes.
    let ids = cell_menu_ids(DatabaseType::Sqlite, "TEXT", ColumnKind::Text, "<16 bytes>");
    for binary in BINARY_ONLY {
        assert!(ids.iter().any(|id| id == binary), "{binary}: {ids:?}");
    }
}

fn enum_provider(marker: usize) -> ResultGridMenuProvider {
    let types = [("id", "int4"), ("status", "order_status")];
    provider(DatabaseType::Postgres, &types)
        .with_columns(result_columns(&types), marker)
        .with_enum_menu(crate::cell_enum_menu::shared(
            crate::cell_enum_menu::EnumMenuState::Loaded(std::collections::HashMap::from([(
                1,
                crate::cell_enum_menu::EnumColumnChoices {
                    values: vec!["open".into(), "closed".into()],
                    nullable: false,
                    multi: false,
                },
            )])),
        ))
}

fn enum_picks(items: &[ContextMenuItem]) -> Vec<String> {
    let mut lines = Vec::new();
    flatten(items, &mut lines);
    lines
        .into_iter()
        .filter(|line| line.starts_with(crate::cell_enum_menu::SET_ENUM_PREFIX))
        .collect()
}

/// Edit Cell ▸ Set Value lists the clicked enum column's values, the
/// current one marked, and nothing on its other columns.
#[test]
fn only_the_enum_column_offers_set_value() {
    let kinds = [("id", ColumnKind::Integer), ("status", ColumnKind::Text)];
    let values = || vec![GridCell::Integer(7), GridCell::Text("open".into())];
    let on_enum = enum_provider(0).menu_items(&request(cell_target(1), None, &kinds, values()));
    let edit_cell = submenu(&on_enum, "Edit Cell");
    assert_eq!(
        enum_picks(submenu(edit_cell, "Set Value")),
        vec![
            format!(
                "cell_set_enum:open :: {}",
                crate::localization::format(
                    "results.grid_menu.edit_cell.enum_current",
                    &[("value", "open")]
                )
            ),
            "cell_set_enum:closed :: closed".to_string(),
        ]
    );
    let on_id = enum_provider(0).menu_items(&request(cell_target(0), None, &kinds, values()));
    assert!(enum_picks(&on_id).is_empty());
}

/// With edits staged the marker column leads the grid, so grid column 2 is
/// result column 1.
#[test]
fn set_value_follows_the_staged_edit_marker_column() {
    let kinds = [
        ("", ColumnKind::Text),
        ("id", ColumnKind::Integer),
        ("status", ColumnKind::Text),
    ];
    let values = vec![
        GridCell::Text(String::new()),
        GridCell::Integer(7),
        GridCell::Text("closed".into()),
    ];
    let items = enum_provider(1).menu_items(&request(cell_target(2), None, &kinds, values));
    assert_eq!(enum_picks(&items).len(), 2);
}

/// Grids that share no enum state (pivot, transposed) list no values.
#[test]
fn grids_without_enum_state_offer_no_set_value() {
    let kinds = [("id", ColumnKind::Integer), ("status", ColumnKind::Text)];
    let types = [("id", "int4"), ("status", "order_status")];
    let items = provider(DatabaseType::Postgres, &types).menu_items(&request(
        cell_target(1),
        None,
        &kinds,
        vec![GridCell::Integer(7), GridCell::Text("open".into())],
    ));
    assert!(enum_picks(&items).is_empty());
}

/// Widen / Narrow Column live in the column header's Column submenu, right
/// after the grid's Move Column Left/Right, and nowhere a menu has no
/// column to resize (the row header) or in Tools ▸ Layout.
#[test]
fn widen_and_narrow_sit_beside_move_column() {
    let all = scenarios();
    let find = |name: &str| {
        all.iter()
            .find(|(n, _)| *n == name)
            .map(|(_, items)| items.as_slice())
            .expect("scenario")
    };
    let header = find("column header / int");
    let column = submenu(header, "Column");
    let at = column
        .iter()
        .position(|i| {
            matches!(
                i,
                ContextMenuItem::BuiltIn(sqlly_datatable::MenuAction::MoveColumnRight)
            )
        })
        .expect("Move Column Right");
    let next: Vec<&str> = column[at + 1..]
        .iter()
        .take(2)
        .filter_map(|i| match i {
            ContextMenuItem::Action { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        next,
        [action_id::WIDEN_COLUMN, action_id::NARROW_COLUMN],
        "{column:?}"
    );
    let tools = submenu(header, "Tools");
    let layout = ids(submenu(tools, "Layout"));
    assert!(
        !layout
            .iter()
            .any(|id| id == action_id::WIDEN_COLUMN || id == action_id::NARROW_COLUMN),
        "{layout:?}"
    );
    for (name, items) in &all {
        if name.starts_with("column header") {
            continue;
        }
        let ids = ids(items);
        assert!(
            !ids.iter()
                .any(|id| id == action_id::WIDEN_COLUMN || id == action_id::NARROW_COLUMN),
            "{name}: {ids:?}"
        );
    }
}

/// Compare Cells is offered exactly when two cells are selected and the
/// right-click landed on one of them: never for one cell or a larger block.
#[test]
fn compare_cells_needs_exactly_two_selected_cells() {
    let all = scenarios();
    let offers = |name: &str| {
        let items = &all.iter().find(|(n, _)| *n == name).expect("scenario").1;
        ids(items).iter().any(|id| id == action_id::COMPARE_CELLS)
    };
    assert!(offers("multi-cell / two json cells in a row"));
    assert!(offers("multi-cell / one column"));
    assert!(!offers("multi-cell / rectangle"));
    assert!(!offers("cell / text"));

    // A right-click outside the two-cell selection is about another cell.
    let outside = provider(
        DatabaseType::SqlServer,
        &[("id", "int"), ("name", "nvarchar")],
    )
    .menu_items(&ContextMenuRequest::for_test(
        ContextMenuTarget::Cell {
            display_row_index: 2,
            source_row_index: 2,
            column_index: 1,
        },
        Some(ContextMenuSelection {
            row_start: 0,
            row_end: 1,
            column_start: 0,
            column_end: 0,
        }),
        vec![
            vec![GridCell::Integer(7), GridCell::Text("a".into())],
            vec![GridCell::Integer(8), GridCell::Text("b".into())],
            vec![GridCell::Integer(9), GridCell::Text("c".into())],
        ],
        columns(&[("id", ColumnKind::Integer), ("name", ColumnKind::Text)]),
    ));
    assert!(
        !ids(&outside)
            .iter()
            .any(|id| id == action_id::COMPARE_CELLS)
    );
}
