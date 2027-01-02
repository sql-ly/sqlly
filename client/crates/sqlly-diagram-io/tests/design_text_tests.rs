//! Tests for the `.sqllydesign` form: nothing is lost, one change touches one
//! line, and a merge that went wrong is reported on its line.

mod support;

use sqlly_diagram_io::IoError;
use sqlly_diagram_io::design_text::{from_design_text, to_design_text};
use sqlly_diagram_model::{
    DefaultExpr, Diagram, Dialect, LogicalPx, Point, SortDirection, SourceCapabilities,
    SourceDescriptor, SourceId, SourceIdentity,
};
use support::{add_check, add_fk, add_index, add_pk, add_table, column_ids, set_column};

fn shop() -> Diagram {
    let mut d = support::diagram(Dialect::Postgres, "public");
    let users = add_table(
        &mut d,
        "users",
        &[("id", "integer", false), ("email", "varchar(50)", true)],
    );
    let orders = add_table(
        &mut d,
        "orders",
        &[("id", "integer", false), ("user_id", "integer", false)],
    );
    let user = column_ids(&d, users);
    let order = column_ids(&d, orders);
    add_pk(&mut d, users, &user[..1]);
    add_check(&mut d, users, &user[1..], "email <> ''");
    add_fk(&mut d, orders, &order[1..], users, &user[..1], None, None);
    add_index(
        &mut d,
        orders,
        "ix \"odd\"\nname",
        &order[1..],
        &[Some(SortDirection::Desc)],
        None,
        false,
    );
    set_column(&mut d, users, user[1], |c| {
        c.default = Some(DefaultExpr::Literal("'<<<<<<<\r\n=======\u{2028}'".into()));
        c.comment = Some("# not a comment".into());
    });
    let source = SourceId::from(uuid::Uuid::from_u128(77));
    d.sources.insert(
        source,
        SourceDescriptor {
            engine: "postgres".into(),
            catalog: "shop".into(),
            connection_ref: None,
            snapshot_fingerprint: [0xAB; 32],
            capabilities: SourceCapabilities::default(),
        },
    );
    d.entities.get_mut(&users).expect("users").source_identity = Some(SourceIdentity {
        source,
        qualified_name: "public.users".into(),
        object_ref: None,
        fingerprint: [7; 32],
    });
    for (n, table) in [users, orders].into_iter().enumerate() {
        d.layout.positions.insert(
            table,
            Point {
                x: LogicalPx(100 * n as i64 + 8),
                y: LogicalPx(-16),
            },
        );
        d.layout.z_order.push(table);
    }
    d.extensions
        .insert("com.example", "kept", serde_json::json!({"a": null}))
        .expect("valid extension");
    d
}

/// The lines only one side has.
fn changed(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    let only = |a: &str, b: &str| -> Vec<String> {
        a.lines()
            .filter(|line| !b.lines().any(|other| other == *line))
            .map(str::to_owned)
            .collect()
    };
    (only(before, after), only(after, before))
}

#[test]
fn nothing_is_lost() {
    let diagram = shop();
    let text = to_design_text(&diagram);
    assert_eq!(from_design_text(&text).expect("reads"), diagram, "{text}");
    assert!(text.starts_with("sqlly-design 1\ndiagram \"Test Diagram\" "));
    assert!(!text.contains('\r'), "LF only");
    assert!(text.contains("\n  column \"email\" \"varchar(50)\" {"));
    assert!(text.contains(&"ab".repeat(32)), "fingerprints are hex");
}

#[test]
fn crlf_blank_lines_and_comments_are_fine() {
    let diagram = shop();
    let text = to_design_text(&diagram).replace('\n', "\r\n# note\r\n\r\n");
    assert_eq!(from_design_text(&text).expect("reads"), diagram);
}

#[test]
fn a_type_change_is_one_line() {
    let before = shop();
    let mut after = before.clone();
    let users = *after.entities.keys().next().expect("a table");
    let email = column_ids(&after, users)[1];
    set_column(&mut after, users, email, |c| c.raw_type = "text".into());
    let (removed, added) = changed(&to_design_text(&before), &to_design_text(&after));
    assert_eq!(
        (removed.len(), added.len()),
        (1, 1),
        "{removed:?} {added:?}"
    );
    assert!(added[0].starts_with("  column \"email\" \"text\""));
}

#[test]
fn a_moved_card_leaves_every_table_line_alone() {
    let before = shop();
    let mut after = before.clone();
    for point in after.layout.positions.values_mut() {
        point.x = LogicalPx(point.x.0 + 160);
    }
    let (removed, added) = changed(&to_design_text(&before), &to_design_text(&after));
    assert!(!added.is_empty());
    assert!(
        removed
            .iter()
            .chain(&added)
            .all(|line| line.starts_with("  place ")),
        "{removed:?} {added:?}"
    );
}

#[test]
fn a_new_column_does_not_renumber_the_others() {
    let before = shop();
    let mut after = before.clone();
    let users = *after.entities.keys().next().expect("a table");
    let table = after.entities.get_mut(&users).expect("table");
    let first = table.columns[0];
    let mut column = table.column_data[&first].clone();
    column.id = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xFEED));
    column.name = "middle".into();
    let base = column.ordinal;
    table.columns.insert(1, column.id);
    table.column_data.insert(column.id, column);
    for (n, id) in table.columns.clone().into_iter().enumerate() {
        table.column_data.get_mut(&id).expect("column").ordinal = base + n as u32;
    }
    let text = to_design_text(&after);
    let (removed, added) = changed(&to_design_text(&before), &text);
    assert_eq!(
        (removed.len(), added.len()),
        (0, 1),
        "{removed:?} {added:?}"
    );
    assert_eq!(from_design_text(&text).expect("reads"), after);
}

fn line_of(error: &IoError) -> usize {
    match error {
        IoError::DesignText { line, .. } => *line,
        other => panic!("expected a line, got {other}"),
    }
}

#[test]
fn a_conflict_marker_stops_the_import_on_its_line() {
    let text = to_design_text(&shop());
    let at = text
        .lines()
        .position(|line| line.starts_with("  column"))
        .expect("a column");
    let mut lines: Vec<&str> = text.lines().collect();
    lines.insert(at, "<<<<<<< HEAD");
    let error = from_design_text(&lines.join("\n")).expect_err("conflict");
    assert_eq!(line_of(&error), at + 1);
    assert!(error.to_string().contains("Git conflict"), "{error}");
}

#[test]
fn a_line_kept_twice_by_a_merge_is_named() {
    let text = to_design_text(&shop());
    for keyword in ["  column", "table", "relationship", "  place", "  stack"] {
        let mut lines: Vec<&str> = text.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.starts_with(keyword))
            .expect("a line");
        let copy = lines[at];
        lines.insert(at + 1, copy);
        let error = from_design_text(&lines.join("\n")).expect_err("twice");
        assert!(error.to_string().contains("twice"), "{keyword}: {error}");
    }
}

#[test]
fn a_table_deleted_on_one_side_does_not_load_half_a_design() {
    let text = to_design_text(&shop());
    let mut skipping = false;
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            if !line.starts_with("  ") {
                skipping = line.starts_with("table \"users\"");
            }
            !skipping
        })
        .collect();
    assert!(from_design_text(&kept.join("\n")).is_err());
}

#[test]
fn broken_files_are_refused_not_guessed_at() {
    let text = to_design_text(&shop());
    assert_eq!(line_of(&from_design_text("").expect_err("empty")), 1);
    assert_eq!(line_of(&from_design_text("{}").expect_err("json")), 1);
    let newer = text.replacen("sqlly-design 1", "sqlly-design 2", 1);
    assert!(
        from_design_text(&newer)
            .expect_err("newer")
            .to_string()
            .contains("not supported")
    );
    let unknown = format!("{text}trigger \"t\" {{}}\n");
    assert!(from_design_text(&unknown).is_err());
    let cut = &text[..text.find("  column").expect("a column") + 20];
    assert!(from_design_text(cut).is_err());
}

#[test]
fn a_connection_reference_never_reaches_the_file() {
    let mut diagram = shop();
    for source in diagram.sources.values_mut() {
        source.connection_ref = Some("my-private-profile".into());
    }
    assert!(!to_design_text(&diagram).contains("my-private-profile"));
}
