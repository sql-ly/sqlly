//! The `.sqllydesign` text form: one line per object, for review and merge
//! in Git.
//!
//! ```text
//! sqlly-design 1
//! diagram "Shop" {"dialect":"postgres","format_version":1,"id":"…"}
//! schema "public" {"comparison":"…","id":"…"}
//!
//! table "users" "public" {"id":"…","kind":"table","schema":"…"}
//!   column "id" "integer" {"id":"…","nullable":false,…}
//!   constraint "primary key users_pkey (id)" {…}
//!
//! relationship "orders (user_id) -> users (id)" {…}
//!
//! layout
//!   place "users" {"id":"…","position":{…}}
//! ```
//!
//! A line is a keyword, some quoted strings and a JSON object. Ids in the
//! object tie lines together, so a renamed table changes its own line and the
//! labels that mention it. Tables are sorted by schema and name, columns keep
//! their order, and positions sit in a block of their own so that moving a
//! card never touches the line of a table. Absent values are left out.
//!
//! Reading accepts any line order inside a table, blank lines, `#` comments
//! and CRLF. A Git conflict marker is an error that names its line.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sqlly_diagram_model::{
    Column, ColumnId, Constraint, ConstraintKind, Diagram, Entity, EntityId, FORMAT_VERSION,
    Relationship,
};

use crate::IoError;
use crate::json::MAX_JSON_BYTES;

/// The file extension, without the dot.
pub const EXTENSION: &str = "sqllydesign";

/// The first line of every file.
const HEADER: &str = "sqlly-design";
const VERSION: &str = "1";

/// Fields whose 32 bytes are written as one hex string.
const FINGERPRINTS: [&str; 2] = ["fingerprint", "snapshot_fingerprint"];

// -- writing ---------------------------------------------------------------

/// Renders `diagram` as `.sqllydesign` text: UTF-8 with LF line endings.
/// Local connection references are never written.
#[must_use]
pub fn to_design_text(diagram: &Diagram) -> String {
    let portable = crate::portable_diagram_cow(diagram);
    let diagram = portable.as_ref();
    let mut out = format!("{HEADER} {VERSION}\n");

    let mut head = Map::new();
    head.insert("id".to_owned(), object(&diagram.id));
    head.insert("dialect".to_owned(), object(&diagram.dialect));
    head.insert(
        "format_version".to_owned(),
        Value::from(diagram.format_version),
    );
    line(
        &mut out,
        0,
        "diagram",
        &[&diagram.name],
        &Value::Object(head),
    );

    for (id, source) in &diagram.sources {
        let mut value = object(source);
        set(&mut value, "id", object(id));
        named(&mut out, 0, "source", &["catalog"], &[], value);
    }
    for schema in by_name(diagram.schemas.values(), |s| s.name.as_str()) {
        named(&mut out, 0, "schema", &["name"], &[], object(schema));
    }
    for custom in by_name(diagram.custom_types.values(), |t| t.name.as_str()) {
        named(&mut out, 0, "type", &["name"], &[], object(custom));
    }

    let schema_name = |table: &Entity| {
        diagram
            .schemas
            .get(&table.schema)
            .map_or("", |s| s.name.as_str())
    };
    let mut tables: Vec<&Entity> = diagram.entities.values().collect();
    tables.sort_by(|a, b| {
        (schema_name(a), a.name.as_str(), a.id).cmp(&(schema_name(b), b.name.as_str(), b.id))
    });
    for table in &tables {
        out.push('\n');
        write_table(&mut out, diagram, table, schema_name(table));
    }

    if !diagram.relationships.is_empty() {
        out.push('\n');
    }
    let mut relationships: Vec<(String, &Relationship)> = diagram
        .relationships
        .values()
        .map(|r| (relationship_label(diagram, r), r))
        .collect();
    relationships.sort_by(|a, b| (&a.0, a.1.id).cmp(&(&b.0, b.1.id)));
    for (label, relationship) in relationships {
        line(
            &mut out,
            0,
            "relationship",
            &[&label],
            &object(relationship),
        );
    }

    if !diagram.areas.is_empty() || !diagram.notes.is_empty() {
        out.push('\n');
    }
    for area in by_name(diagram.areas.values(), |a| a.name.as_str()) {
        named(&mut out, 0, "area", &["name"], &[], object(area));
    }
    for note in diagram.notes.values() {
        line(&mut out, 0, "note", &[], &object(note));
    }
    if let Value::Object(namespaces) = object(&diagram.extensions) {
        for (namespace, entries) in sorted(&namespaces) {
            let Value::Object(entries) = entries else {
                continue;
            };
            for (key, value) in sorted(entries) {
                let _ = write!(out, "extension {} {} ", quoted(namespace), quoted(key));
                out.push_str("{\"value\":");
                compact(&mut out, value, false);
                out.push_str("}\n");
            }
        }
    }
    write_layout(&mut out, diagram, &tables);
    out
}

fn write_table(out: &mut String, diagram: &Diagram, table: &Entity, schema: &str) {
    let mut value = object(table);
    for part in ["columns", "column_data", "constraints", "indexes"] {
        take(&mut value, part);
    }
    let first = table
        .columns
        .first()
        .and_then(|id| table.column_data.get(id))
        .map_or(1, |c| c.ordinal);
    if first != 1 {
        set(&mut value, "first_ordinal", Value::from(first));
    }
    named(out, 0, "table", &["name"], &[schema], value);

    let listed: BTreeSet<ColumnId> = table.columns.iter().copied().collect();
    let columns = table
        .columns
        .iter()
        .filter_map(|id| table.column_data.get(id))
        .chain(
            table
                .column_data
                .values()
                .filter(|c| !listed.contains(&c.id)),
        );
    for column in columns {
        let mut value = object(column);
        take(&mut value, "ordinal");
        named(out, 1, "column", &["name", "raw_type"], &[], value);
    }
    let mut constraints: Vec<(String, &Constraint)> = table
        .constraints
        .values()
        .map(|c| (constraint_label(diagram, table, c), c))
        .collect();
    constraints.sort_by(|a, b| (&a.0, a.1.id).cmp(&(&b.0, b.1.id)));
    for (label, constraint) in constraints {
        line(out, 1, "constraint", &[&label], &object(constraint));
    }
    for index in by_name(table.indexes.values(), |i| i.name.as_str()) {
        named(out, 1, "index", &["name"], &[], object(index));
    }
}

fn write_layout(out: &mut String, diagram: &Diagram, tables: &[&Entity]) {
    let layout = &diagram.layout;
    out.push_str("\nlayout\n");
    let mut known: BTreeSet<EntityId> = BTreeSet::new();
    let names = tables.iter().map(|t| (t.id, t.name.as_str()));
    // An entry without its table is still the file's to keep.
    let strays = layout
        .positions
        .keys()
        .chain(layout.sizes.keys())
        .chain(layout.display_modes.keys())
        .chain(layout.entity_colors.keys())
        .filter(|id| !diagram.entities.contains_key(id))
        .map(|id| (*id, ""));
    for (id, name) in names.chain(strays) {
        if !known.insert(id) {
            continue;
        }
        let mut value = Map::new();
        for (field, found) in [
            ("position", layout.positions.get(&id).map(object)),
            ("size", layout.sizes.get(&id).map(object)),
            ("mode", layout.display_modes.get(&id).map(object)),
            ("color", layout.entity_colors.get(&id).map(object)),
        ] {
            if let Some(found) = found {
                value.insert(field.to_owned(), found);
            }
        }
        if value.is_empty() {
            continue;
        }
        value.insert("id".to_owned(), object(&id));
        line(out, 1, "place", &[name], &Value::Object(value));
    }
    for (id, points) in &layout.edge_waypoints {
        let label = diagram
            .relationships
            .get(id)
            .map(|r| relationship_label(diagram, r))
            .unwrap_or_default();
        let mut value = Map::new();
        value.insert("id".to_owned(), object(id));
        value.insert("points".to_owned(), object(points));
        line(out, 1, "path", &[&label], &Value::Object(value));
    }
    for id in &layout.z_order {
        let name = diagram.entities.get(id).map_or("", |e| e.name.as_str());
        let mut value = Map::new();
        value.insert("id".to_owned(), object(id));
        line(out, 1, "stack", &[name], &Value::Object(value));
    }
}

fn column_names(table: Option<&Entity>, ids: impl Iterator<Item = ColumnId>) -> String {
    ids.map(|id| {
        table
            .and_then(|t| t.column_data.get(&id))
            .map_or("?", |c| c.name.as_str())
    })
    .collect::<Vec<_>>()
    .join(", ")
}

fn relationship_label(diagram: &Diagram, relationship: &Relationship) -> String {
    let source = diagram.entities.get(&relationship.source_entity);
    let target = diagram.entities.get(&relationship.target_entity);
    let pairs = &relationship.column_pairs;
    format!(
        "{} ({}) -> {} ({})",
        source.map_or("?", |e| e.name.as_str()),
        column_names(source, pairs.iter().map(|p| p.0)),
        target.map_or("?", |e| e.name.as_str()),
        column_names(target, pairs.iter().map(|p| p.1)),
    )
}

fn constraint_label(diagram: &Diagram, table: &Entity, constraint: &Constraint) -> String {
    let columns = column_names(Some(table), constraint.columns.iter().copied());
    let (kind, target) = match &constraint.kind {
        ConstraintKind::PrimaryKey => ("primary key", String::new()),
        ConstraintKind::Unique => ("unique", String::new()),
        ConstraintKind::Check => ("check", String::new()),
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            ..
        } => {
            let parent = diagram.entities.get(ref_entity);
            (
                "foreign key",
                format!(
                    " -> {} ({})",
                    parent.map_or("?", |e| e.name.as_str()),
                    column_names(parent, ref_columns.iter().copied())
                ),
            )
        }
    };
    let name = constraint.name.as_deref().unwrap_or_default();
    let space = if name.is_empty() { "" } else { " " };
    format!("{kind}{space}{name} ({columns}){target}")
}

fn by_name<'a, T: 'a>(items: impl Iterator<Item = &'a T>, name: impl Fn(&T) -> &str) -> Vec<&'a T> {
    // Maps iterate by id and the sort is stable, so equal names keep a fixed
    // order.
    let mut items: Vec<&T> = items.collect();
    items.sort_by(|a, b| name(a).cmp(name(b)));
    items
}

fn object<T: Serialize + ?Sized>(value: &T) -> Value {
    // Model values have no floats and only string keys (see `crate::json`).
    serde_json::to_value(value).expect("model values always serialize")
}

fn set(value: &mut Value, field: &str, to: Value) {
    if let Value::Object(map) = value {
        map.insert(field.to_owned(), to);
    }
}

fn take(value: &mut Value, field: &str) -> Option<Value> {
    match value {
        Value::Object(map) => map.remove(field),
        _ => None,
    }
}

/// Writes `value` with the fields in `strings` pulled out in front.
fn named(
    out: &mut String,
    depth: usize,
    keyword: &str,
    strings: &[&str],
    labels: &[&str],
    mut value: Value,
) {
    let mut front: Vec<String> = Vec::new();
    for field in strings {
        match take(&mut value, field) {
            Some(Value::String(text)) => front.push(text),
            _ => front.push(String::new()),
        }
    }
    let mut all: Vec<&str> = front.iter().map(String::as_str).collect();
    all.extend(labels);
    line(out, depth, keyword, &all, &value);
}

fn line(out: &mut String, depth: usize, keyword: &str, strings: &[&str], value: &Value) {
    for _ in 0..depth {
        out.push_str("  ");
    }
    out.push_str(keyword);
    for text in strings {
        out.push(' ');
        out.push_str(&quoted(text));
    }
    out.push(' ');
    compact(out, value, true);
    out.push('\n');
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

fn sorted(map: &Map<String, Value>) -> BTreeMap<&str, &Value> {
    map.iter().map(|(k, v)| (k.as_str(), v)).collect()
}

/// One-line JSON with sorted keys, whatever order `serde_json` was built to
/// keep. `trim` leaves nulls out of objects and shortens fingerprints.
fn compact(out: &mut String, value: &Value, trim: bool) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut first = true;
            for (key, value) in sorted(map) {
                if trim && value.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&quoted(key));
                out.push(':');
                match hex_of(key, value).filter(|_| trim) {
                    Some(hex) => out.push_str(&quoted(&hex)),
                    None => compact(out, value, trim),
                }
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                compact(out, item, trim);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn hex_of(key: &str, value: &Value) -> Option<String> {
    if !FINGERPRINTS.contains(&key) {
        return None;
    }
    let mut hex = String::with_capacity(64);
    for byte in value.as_array()? {
        let byte = u8::try_from(byte.as_u64()?).ok()?;
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

// -- reading ---------------------------------------------------------------

fn bad(line: usize, message: impl Into<String>) -> IoError {
    IoError::DesignText {
        line,
        message: message.into(),
    }
}

/// One table while its lines are being read.
struct OpenTable {
    line: usize,
    value: Value,
    first_ordinal: u32,
    order: Vec<Value>,
    columns: Map<String, Value>,
    constraints: Map<String, Value>,
    indexes: Map<String, Value>,
}

/// Parses `.sqllydesign` text.
///
/// # Errors
///
/// [`IoError::DesignText`] with the line for anything that is not the format,
/// a Git conflict marker or an id used twice; [`IoError::ModelValidation`]
/// when the lines are fine one by one but do not fit together.
pub fn from_design_text(text: &str) -> Result<Diagram, IoError> {
    if text.len() > MAX_JSON_BYTES {
        return Err(IoError::PayloadTooLarge {
            len: text.len() as u64,
            max: MAX_JSON_BYTES,
        });
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut diagram: Option<Diagram> = None;
    let mut started = false;
    let mut open: Option<OpenTable> = None;
    let mut extensions: Map<String, Value> = Map::new();

    for (index, raw) in text.split('\n').enumerate() {
        let number = index + 1;
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if ["<<<<<<<", "=======", ">>>>>>>", "|||||||"]
            .iter()
            .any(|marker| raw.starts_with(marker))
        {
            return Err(bad(
                number,
                "a Git conflict is not resolved here; keep the lines you want and delete the markers",
            ));
        }
        let content = raw.trim();
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        if !started {
            let version = content.strip_prefix(HEADER).map(str::trim);
            match version {
                Some(VERSION) => started = true,
                Some(other) => {
                    return Err(bad(
                        number,
                        format!(
                            "design file version {other} is not supported; this build reads {VERSION}"
                        ),
                    ));
                }
                None => {
                    return Err(bad(
                        number,
                        format!("the file must start with `{HEADER} {VERSION}`"),
                    ));
                }
            }
            continue;
        }
        if content == "layout" {
            continue;
        }
        let (keyword, strings, value) = split_line(number, content)?;

        if keyword == "diagram" {
            if diagram.is_some() {
                return Err(bad(number, "there are two `diagram` lines"));
            }
            diagram = Some(read_head(number, &strings, value)?);
            continue;
        }
        let Some(document) = diagram.as_mut() else {
            return Err(bad(number, "the `diagram` line must come first"));
        };
        match keyword {
            "column" | "constraint" | "index" => {
                let Some(table) = open.as_mut() else {
                    return Err(bad(
                        number,
                        format!("this `{keyword}` is not under a table"),
                    ));
                };
                read_table_part(number, keyword, &strings, value, table)?;
                continue;
            }
            _ => {
                if let Some(table) = open.take() {
                    close_table(table, document)?;
                }
            }
        }
        if keyword == "table" {
            let mut value = value;
            let first = match take(&mut value, "first_ordinal") {
                Some(first) => first
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| bad(number, "`first_ordinal` is not a number"))?,
                None => 1,
            };
            set(&mut value, "name", text_at(number, &strings, 0)?);
            open = Some(OpenTable {
                line: number,
                value,
                first_ordinal: first,
                order: Vec::new(),
                columns: Map::new(),
                constraints: Map::new(),
                indexes: Map::new(),
            });
        } else if keyword == "extension" {
            let mut value = value;
            let (Some(namespace), Some(key)) = (strings.first(), strings.get(1)) else {
                return Err(bad(number, "an extension needs a namespace and a key"));
            };
            let entry = extensions
                .entry(namespace.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            set(entry, key, take(&mut value, "value").unwrap_or(Value::Null));
        } else {
            read_object(number, keyword, &strings, value, document)?;
        }
    }
    if !started {
        return Err(bad(1, "the file is empty"));
    }
    let Some(mut diagram) = diagram else {
        return Err(bad(1, "the `diagram` line is missing"));
    };
    if let Some(table) = open.take() {
        close_table(table, &mut diagram)?;
    }
    if !extensions.is_empty() {
        diagram.extensions = serde_json::from_value(Value::Object(extensions)).map_err(|e| {
            IoError::JsonSemantic {
                path: "extensions".to_owned(),
                message: e.to_string(),
            }
        })?;
    }
    crate::validate_decoded_diagram(&diagram)?;
    Ok(diagram)
}

/// Splits `keyword "text" … {object}`.
fn split_line(number: usize, content: &str) -> Result<(&str, Vec<String>, Value), IoError> {
    let (keyword, rest) = content
        .split_once(|c: char| c.is_whitespace())
        .ok_or_else(|| bad(number, format!("`{content}` is not a design line")))?;
    let mut strings = Vec::new();
    let mut found = None;
    for value in serde_json::Deserializer::from_str(rest).into_iter::<Value>() {
        let value = value.map_err(|e| bad(number, e.to_string()))?;
        if found.is_some() {
            return Err(bad(number, "there is text after the closing brace"));
        }
        match value {
            Value::String(text) => strings.push(text),
            Value::Object(_) => found = Some(value),
            _ => {
                return Err(bad(number, "expected quoted text or an object in braces"));
            }
        }
    }
    let mut value = found.ok_or_else(|| bad(number, "the object in braces is missing"))?;
    if keyword != "extension" {
        restore_fingerprints(number, &mut value)?;
    }
    Ok((keyword, strings, value))
}

fn restore_fingerprints(number: usize, value: &mut Value) -> Result<(), IoError> {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(hex) if FINGERPRINTS.contains(&key.as_str()) => {
                        let bytes = hex_bytes(hex)
                            .ok_or_else(|| bad(number, format!("`{key}` is not 64 hex digits")))?;
                        *value = Value::from(bytes);
                    }
                    other => restore_fingerprints(number, other)?,
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_fingerprints(number, item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..32)
        .map(|n| u8::from_str_radix(&hex[n * 2..n * 2 + 2], 16).ok())
        .collect()
}

fn text_at(number: usize, strings: &[String], at: usize) -> Result<Value, IoError> {
    strings
        .get(at)
        .map(|text| Value::from(text.as_str()))
        .ok_or_else(|| bad(number, "a quoted name is missing"))
}

fn decode<T: DeserializeOwned>(number: usize, value: Value) -> Result<T, IoError> {
    serde_json::from_value(value).map_err(|e| bad(number, e.to_string()))
}

fn id_of(number: usize, value: &Value) -> Result<String, IoError> {
    value
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| bad(number, "`id` is missing"))
}

fn read_head(number: usize, strings: &[String], mut value: Value) -> Result<Diagram, IoError> {
    let version: u32 = decode(
        number,
        take(&mut value, "format_version").unwrap_or(Value::Null),
    )?;
    if version != FORMAT_VERSION {
        return Err(IoError::UnsupportedFormatVersion {
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let name = strings.first().cloned().unwrap_or_default();
    let id = decode(number, take(&mut value, "id").unwrap_or(Value::Null))?;
    let dialect = decode(number, take(&mut value, "dialect").unwrap_or(Value::Null))?;
    Ok(Diagram::new(id, name, dialect))
}

fn read_table_part(
    number: usize,
    keyword: &str,
    strings: &[String],
    mut value: Value,
    table: &mut OpenTable,
) -> Result<(), IoError> {
    let id = id_of(number, &value)?;
    let into = match keyword {
        "column" => {
            set(&mut value, "name", text_at(number, strings, 0)?);
            set(&mut value, "raw_type", text_at(number, strings, 1)?);
            let place = u32::try_from(table.order.len()).unwrap_or(u32::MAX);
            set(
                &mut value,
                "ordinal",
                Value::from(table.first_ordinal.saturating_add(place)),
            );
            table.order.push(Value::from(id.as_str()));
            // Decoded once here so that a mistake is reported on its line.
            decode::<Column>(number, value.clone())?;
            &mut table.columns
        }
        "constraint" => {
            decode::<Constraint>(number, value.clone())?;
            &mut table.constraints
        }
        _ => {
            set(&mut value, "name", text_at(number, strings, 0)?);
            decode::<sqlly_diagram_model::Index>(number, value.clone())?;
            &mut table.indexes
        }
    };
    if into.insert(id, value).is_some() {
        return Err(twice(number));
    }
    Ok(())
}

fn twice(number: usize) -> IoError {
    bad(
        number,
        "this id is in the file twice; a merge kept both versions of one line, delete one of them",
    )
}

fn close_table(table: OpenTable, diagram: &mut Diagram) -> Result<(), IoError> {
    let mut value = table.value;
    set(&mut value, "columns", Value::Array(table.order));
    set(&mut value, "column_data", Value::Object(table.columns));
    set(&mut value, "constraints", Value::Object(table.constraints));
    set(&mut value, "indexes", Value::Object(table.indexes));
    let entity: Entity = decode(table.line, value)?;
    match diagram.entities.insert(entity.id, entity) {
        Some(_) => Err(twice(table.line)),
        None => Ok(()),
    }
}

fn read_object(
    number: usize,
    keyword: &str,
    strings: &[String],
    mut value: Value,
    diagram: &mut Diagram,
) -> Result<(), IoError> {
    let repeated = match keyword {
        "source" => {
            let id = take(&mut value, "id").ok_or_else(|| bad(number, "`id` is missing"))?;
            set(&mut value, "catalog", text_at(number, strings, 0)?);
            diagram
                .sources
                .insert(decode(number, id)?, decode(number, value)?)
                .is_some()
        }
        "schema" => {
            set(&mut value, "name", text_at(number, strings, 0)?);
            let schema: sqlly_diagram_model::Schema = decode(number, value)?;
            diagram.schemas.insert(schema.id, schema).is_some()
        }
        "type" => {
            set(&mut value, "name", text_at(number, strings, 0)?);
            let custom: sqlly_diagram_model::CustomType = decode(number, value)?;
            diagram.custom_types.insert(custom.id, custom).is_some()
        }
        "relationship" => {
            let relationship: Relationship = decode(number, value)?;
            diagram
                .relationships
                .insert(relationship.id, relationship)
                .is_some()
        }
        "area" => {
            set(&mut value, "name", text_at(number, strings, 0)?);
            let area: sqlly_diagram_model::Area = decode(number, value)?;
            diagram.areas.insert(area.id, area).is_some()
        }
        "note" => {
            let note: sqlly_diagram_model::Note = decode(number, value)?;
            diagram.notes.insert(note.id, note).is_some()
        }
        "place" => {
            let layout = &mut diagram.layout;
            let id: EntityId = decode(number, take(&mut value, "id").unwrap_or(Value::Null))?;
            let mut repeated = false;
            if let Some(found) = take(&mut value, "position") {
                repeated |= layout
                    .positions
                    .insert(id, decode(number, found)?)
                    .is_some();
            }
            if let Some(found) = take(&mut value, "size") {
                repeated |= layout.sizes.insert(id, decode(number, found)?).is_some();
            }
            if let Some(found) = take(&mut value, "mode") {
                repeated |= layout
                    .display_modes
                    .insert(id, decode(number, found)?)
                    .is_some();
            }
            if let Some(found) = take(&mut value, "color") {
                repeated |= layout
                    .entity_colors
                    .insert(id, decode(number, found)?)
                    .is_some();
            }
            repeated
        }
        "path" => {
            let id = decode(number, take(&mut value, "id").unwrap_or(Value::Null))?;
            let points = decode(number, take(&mut value, "points").unwrap_or(Value::Null))?;
            diagram.layout.edge_waypoints.insert(id, points).is_some()
        }
        "stack" => {
            let id: EntityId = decode(number, take(&mut value, "id").unwrap_or(Value::Null))?;
            let repeated = diagram.layout.z_order.contains(&id);
            if !repeated {
                diagram.layout.z_order.push(id);
            }
            repeated
        }
        other => {
            return Err(bad(number, format!("`{other}` is not a design keyword")));
        }
    };
    if repeated { Err(twice(number)) } else { Ok(()) }
}
