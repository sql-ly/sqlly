//! Whether two columns, tables or types are the same.

use std::collections::BTreeMap;

use sqlly_diagram_model::{Column, Diagram, Dialect, Entity};

use super::{fold, label};

pub(super) fn same_column(a: &Column, b: &Column) -> bool {
    a.name == b.name
        && a.nullable == b.nullable
        && a.default == b.default
        && same_type(&a.raw_type, &b.raw_type)
}

pub(super) fn same_live_column(before: &Column, live: &Column) -> bool {
    before.nullable == live.nullable && same_live_type(&before.raw_type, &live.raw_type)
}

/// Whether the design left a table as the last import had it.
pub(super) fn same_table(
    design: &Diagram,
    table: &Entity,
    base: &Diagram,
    before: &Entity,
) -> bool {
    label(design, table) == label(base, before)
        && table.column_data.len() == before.column_data.len()
        && table.column_data.iter().all(|(id, c)| {
            before
                .column_data
                .get(id)
                .is_some_and(|b| same_column(c, b))
        })
        && table.constraints == before.constraints
        && table.indexes == before.indexes
}

/// Whether the database left a table as the last import had it.
pub(super) fn same_live_table(
    base: &Diagram,
    before: &Entity,
    live: &Diagram,
    now: &Entity,
) -> bool {
    let columns: BTreeMap<String, &Column> = now
        .column_data
        .values()
        .map(|c| (fold(live, &c.name), c))
        .collect();
    before.column_data.len() == columns.len()
        && before.column_data.values().all(|c| {
            columns
                .get(&fold(base, &c.name))
                .is_some_and(|l| same_live_column(c, l))
        })
}

/// A type as `(name, arguments)`, with the spellings engines treat as one
/// folded together. The text after the arguments stays part of the name
/// (`timestamp(3) with time zone`).
pub(super) fn split_type(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    let (name, args) = match (text.find('('), text.rfind(')')) {
        (Some(open), Some(close)) if open < close => {
            let args: String = text[open + 1..close]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            (
                format!("{} {}", &text[..open], &text[close + 1..]),
                Some(args),
            )
        }
        _ => (text.to_owned(), None),
    };
    let name = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let name = match name.as_str() {
        "int" | "int4" => "integer",
        "int8" => "bigint",
        "int2" => "smallint",
        "varchar" => "character varying",
        "char" | "bpchar" => "character",
        "bool" => "boolean",
        "varbit" => "bit varying",
        "float8" | "double" => "double precision",
        "float4" => "real",
        "decimal" | "dec" => "numeric",
        "timestamptz" => "timestamp with time zone",
        "timestamp" => "timestamp without time zone",
        "timetz" => "time with time zone",
        "time" => "time without time zone",
        other => other,
    }
    .to_owned();
    (name, args)
}

/// The type `text` names, without its arguments, when it is one that every
/// catalog read of an engine spells alike. `None` for any other, such as an
/// array, a domain or a type of the user's own.
#[must_use]
pub fn plain_type(text: &str) -> Option<String> {
    let (name, _) = split_type(text);
    matches!(
        name.as_str(),
        "smallint"
            | "integer"
            | "bigint"
            | "numeric"
            | "real"
            | "double precision"
            | "boolean"
            | "character"
            | "character varying"
            | "text"
            | "date"
            | "time without time zone"
            | "time with time zone"
            | "timestamp without time zone"
            | "timestamp with time zone"
    )
    .then_some(name)
}

/// Whether two spellings are the same type.
#[must_use]
pub fn same_type(a: &str, b: &str) -> bool {
    split_type(a) == split_type(b)
}

/// Whether `known` is the type the bulk read reports as `live`. PostgreSQL,
/// MySQL and SQL Server report `varchar(50)` there as plain `varchar`, so a
/// live type without arguments says nothing about the length.
pub(super) fn same_live_type(known: &str, live: &str) -> bool {
    let (known_name, known_args) = split_type(known);
    let (live_name, live_args) = split_type(live);
    if known_name == live_name {
        return live_args.is_none() || known_args == live_args;
    }
    match live_name.as_str() {
        // PostgreSQL names neither the element type nor the user's own type.
        "array" => known_name.ends_with("[]") || known_name.ends_with(" array"),
        "user-defined" => {
            !known_name.ends_with("[]") && !Dialect::Postgres.is_known_builtin_type(&known_name)
        }
        _ => live_args.is_none() && bulk_name(&known_name) == live_name,
    }
}

/// The name the bulk read has for a type that is written another way in DDL:
/// MySQL leaves out UNSIGNED, and a serial is an integer with a default.
fn bulk_name(name: &str) -> String {
    let name = name.strip_suffix(" zerofill").unwrap_or(name);
    let name = name.strip_suffix(" unsigned").unwrap_or(name);
    let (name, _) = split_type(name);
    match name.as_str() {
        "serial" | "serial4" => "integer".to_owned(),
        "bigserial" | "serial8" => "bigint".to_owned(),
        "smallserial" | "serial2" => "smallint".to_owned(),
        "boolean" => "tinyint".to_owned(),
        "rowversion" => split_type("timestamp").0,
        _ => name,
    }
}

/// Whether every value of `from` certainly fits `to` unchanged. Anything not
/// proven here is treated as a step that may lose data.
#[must_use]
pub fn is_widening(from: &str, to: &str) -> bool {
    let (from_name, from_args) = split_type(from);
    let (to_name, to_args) = split_type(to);
    let int_rank = |name: &str| match name {
        "smallint" => Some(1),
        "integer" => Some(2),
        "bigint" => Some(3),
        _ => None,
    };
    if let (Some(a), Some(b)) = (int_rank(&from_name), int_rank(&to_name)) {
        return a <= b;
    }
    let numbers = |args: Option<&str>| -> Vec<Option<u32>> {
        args.map(|text| text.split(',').map(|n| n.parse().ok()).collect())
            .unwrap_or_default()
    };
    let (from_n, to_n) = (numbers(from_args.as_deref()), numbers(to_args.as_deref()));
    if from_name != to_name {
        return to_name == "text"
            && matches!(from_name.as_str(), "character varying" | "character");
    }
    if from_args == to_args {
        return true;
    }
    match (from_n.as_slice(), to_n.as_slice()) {
        ([Some(a)], [Some(b)]) => a <= b,
        ([Some(p1), Some(s1)], [Some(p2), Some(s2)]) => {
            s1 <= s2 && p1.saturating_sub(*s1) <= p2.saturating_sub(*s2)
        }
        _ => false,
    }
}
