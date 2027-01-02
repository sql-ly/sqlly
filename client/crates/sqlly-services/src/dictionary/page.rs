//! One table as a Markdown page, and people's edits read back from it.
//!
//! Three parts belong to people: the description block, the Description
//! column of the column table, and the notes block. All else is rebuilt.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::catalog::{Catalog, ObjectId, Relation, Routine, Table};
use super::diagram;
use super::merge::tidy;

const OBJECT: &str = "<!-- sqlly:object ";
const GONE: &str = "<!-- sqlly:gone ";
const END: &str = " -->";
const NO_COLUMNS: &str = "The database lists no columns.";
/// First line of the pages that describe no single table.
pub const GENERATED: &str = "<!-- sqlly:dictionary -->";

/// Tables a page's own diagram shows besides the table itself.
const NEIGHBOURS: usize = 12;

/// What people wrote on one page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageTexts {
    pub description: String,
    pub columns: BTreeMap<String, String>,
    pub notes: String,
}

/// A description both sides changed, with the database's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Differs {
    pub column: Option<String>,
    pub database: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Description,
    Column,
    Notes,
    Routine,
}

/// Where a kept text of something that is gone belongs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GoneKey {
    #[serde(flatten)]
    pub object: ObjectId,
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
}

/// JSON that cannot end the comment it stands in.
fn marker_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .replace("--", "\\u002d\\u002d")
        .replace('>', "\\u003e")
}

/// The text of a comment marker must not appear inside a block.
fn guard(text: &str) -> String {
    text.replace("lt;!--", "amp;lt;!--")
        .replace("<!--", "&lt;!--")
}

fn unguard(text: &str) -> String {
    text.replace("&lt;!--", "<!--")
        .replace("amp;lt;!--", "lt;!--")
}

fn block(out: &mut String, name: &str, text: &str) {
    let text = guard(text);
    let gap = if text.is_empty() { "" } else { "\n" };
    let _ = write!(
        out,
        "<!-- sqlly:{name} -->\n{text}{gap}<!-- /sqlly:{name} -->\n"
    );
}

fn read_block(page: &str, name: &str) -> Result<String, String> {
    // At the start of a line: a column may be named like a marker.
    let open = format!("\n<!-- sqlly:{name} -->");
    let close = format!("<!-- /sqlly:{name} -->");
    let (_, rest) = page
        .split_once(&open)
        .ok_or_else(|| format!("the line {} is missing", open.trim()))?;
    let (text, _) = rest
        .split_once(&close)
        .ok_or_else(|| format!("the line {close} is missing"))?;
    Ok(tidy(&unguard(text)))
}

/// Text in a table cell: one line, no cell separator. [`uncell`] gives the
/// same text back, or a description would change by being written.
fn cell(text: &str) -> String {
    guard(text)
        .replace("lt;br", "amp;lt;br")
        .replace("<br", "&lt;br")
        .replace('|', "\\|")
        .replace('\n', "<br>")
}

fn uncell(cell: &str) -> String {
    let text = cell
        .replace("<br/>", "<br>")
        .replace("<br />", "<br>")
        .replace("<br>", "\n")
        .replace("\\|", "|")
        .replace("&lt;br", "<br")
        .replace("amp;lt;br", "lt;br");
    tidy(&unguard(&text))
}

/// A name as inline code, for use inside a table cell or a sentence.
pub fn code(name: &str) -> String {
    let name = name.replace(['\n', '\r'], " ").replace('|', "\\|");
    let longest = name
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    if longest == 0 {
        return format!("`{name}`");
    }
    let fence = "`".repeat(longest + 1);
    format!("{fence} {name} {fence}")
}

fn uncode(cell: &str) -> String {
    let cell = cell.trim();
    let fence = cell.len() - cell.trim_start_matches('`').len();
    let inner = cell
        .get(fence..cell.len().saturating_sub(fence))
        .unwrap_or(cell);
    let inner = if fence > 1 {
        inner.strip_prefix(' ').unwrap_or(inner)
    } else {
        inner
    };
    let inner = if fence > 1 {
        inner.strip_suffix(' ').unwrap_or(inner)
    } else {
        inner
    };
    inner.replace("\\|", "|")
}

/// The cells of a table row, split at separators that are not escaped.
fn cells(line: &str) -> Option<Vec<&str>> {
    let line = line.trim().strip_prefix('|')?;
    let mut cells = Vec::new();
    let mut start = 0;
    let mut before = '\0';
    for (at, ch) in line.char_indices() {
        if ch == '|' && before != '\\' {
            cells.push(line[start..at].trim());
            start = at + 1;
        }
        before = ch;
    }
    let rest = line[start..].trim();
    if !rest.is_empty() {
        cells.push(rest);
    }
    Some(cells)
}

/// The rows of the table whose first column is `header`, wherever a formatter
/// put its spaces. `None` without such a table.
fn table_rows<'a>(text: &'a str, header: &str) -> Option<impl Iterator<Item = &'a str>> {
    let mut lines = text.lines();
    lines.find(|line| cells(line).is_some_and(|c| c.first() == Some(&header)))?;
    Some(
        lines
            .skip(1)
            .take_while(|line| line.trim_start().starts_with('|')),
    )
}

/// A line without the padding a formatter gives tables.
pub(super) fn settled_line(line: &str) -> String {
    let Some(cells) = cells(line) else {
        return line.trim_end().to_string();
    };
    let cells: Vec<&str> = cells
        .into_iter()
        .map(|c| {
            if c.len() > 3 && c.chars().all(|ch| ch == '-') {
                "---"
            } else {
                c
            }
        })
        .collect();
    format!("| {} |", cells.join(" | "))
}

/// Markdown text on one line, with nothing that starts markup by accident.
fn inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' | '\r' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

pub fn has_merge_markers(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> "))
}

/// The table a page describes, from its first line.
pub fn page_object(text: &str) -> Option<ObjectId> {
    let line = text.trim_start_matches('\u{feff}').lines().next()?;
    let json = line.trim().strip_prefix(OBJECT)?.strip_suffix(END.trim())?;
    serde_json::from_str(json.trim()).ok()
}

/// File names that are safe on every platform and differ without case.
#[derive(Debug, Default)]
pub struct Paths(BTreeMap<ObjectId, String>);

impl Paths {
    pub fn new(ids: impl IntoIterator<Item = ObjectId>) -> Self {
        let ids: BTreeSet<ObjectId> = ids.into_iter().collect();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for id in &ids {
            *seen.entry(id.label().to_lowercase()).or_default() += 1;
        }
        Self(
            ids.into_iter()
                .map(|id| {
                    let clash = seen[&id.label().to_lowercase()] > 1;
                    let name = file_name(&id, clash);
                    (id, name)
                })
                .collect(),
        )
    }

    pub fn get(&self, id: &ObjectId) -> Option<&str> {
        self.0.get(id).map(String::as_str)
    }

    fn link(&self, id: &ObjectId, from_page: bool) -> String {
        let label = inline(&id.label());
        match self.get(id) {
            Some(file) if from_page => format!("[{label}]({file})"),
            Some(file) => format!("[{label}](tables/{file})"),
            None => label,
        }
    }
}

fn file_name(id: &ObjectId, clash: bool) -> String {
    let safe = |part: &str| -> String {
        part.chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
                _ => '_',
            })
            .collect()
    };
    let (schema, name) = (safe(&id.schema), safe(&id.name));
    let changed = schema != id.schema || name != id.name;
    let mut stem = if schema.is_empty() {
        name
    } else {
        format!("{schema}.{name}")
    };
    // Windows reserves these before the first dot, with any extension.
    let first = stem.split('.').next().unwrap_or_default().to_uppercase();
    let reserved = matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (first.len() == 4
            && (first.starts_with("COM") || first.starts_with("LPT"))
            && first.ends_with(|c: char| c.is_ascii_digit()));
    if reserved {
        stem.insert(0, '_');
    }
    let long = stem.len() > 100;
    stem.truncate(100);
    if changed || clash || long || reserved {
        let mut hash = Sha256::new();
        hash.update(id.schema.as_bytes());
        hash.update([0u8]);
        hash.update(id.name.as_bytes());
        stem.push('-');
        for byte in hash.finalize().iter().take(4) {
            let _ = write!(stem, "{byte:02x}");
        }
    }
    stem.push_str(".md");
    stem
}

fn columns_list(names: &[String]) -> String {
    names.iter().map(|n| code(n)).collect::<Vec<_>>().join(", ")
}

pub fn cardinality(catalog: &Catalog, relation: &Relation) -> &'static str {
    match (catalog.one_to_one(relation), catalog.optional(relation)) {
        (true, false) => "one to one",
        (true, true) => "one to one, optional",
        (false, false) => "many to one",
        (false, true) => "many to one, optional",
    }
}

/// One table's page. `texts` are the merged ones.
pub fn render(
    catalog: &Catalog,
    table: &Table,
    texts: &PageTexts,
    differs: &[Differs],
    paths: &Paths,
) -> String {
    let mut out = format!("{OBJECT}{}{END}\n", marker_json(&table.id));
    let _ = writeln!(out, "# {}\n", inline(&table.id.label()));
    let _ = writeln!(out, "{}\n", table.kind.english());
    block(&mut out, "description", &texts.description);

    out.push_str("\n## Columns\n\n");
    if table.columns.is_empty() {
        let _ = writeln!(out, "{NO_COLUMNS}");
    } else {
        out.push_str("| Column | Type | Nullable | Key | Default | Description |\n");
        out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    }
    let outgoing = catalog.outgoing(&table.id);
    for column in &table.columns {
        let mut key = Vec::new();
        if column.key.is_some() {
            key.push("PK");
        }
        if outgoing
            .iter()
            .any(|r| r.from_columns.contains(&column.name))
        {
            key.push("FK");
        }
        let mut default = Vec::new();
        if column.identity {
            default.push("identity".to_string());
        }
        if let Some(value) = &column.default {
            let value = code(&value.replace('\n', " "));
            default.push(if column.generated {
                format!("computed as {value}")
            } else {
                value
            });
        } else if column.generated {
            default.push("computed".to_string());
        }
        let nullable = match column.nullable {
            Some(true) => "yes",
            Some(false) => "no",
            None => "",
        };
        let type_name = if column.type_name.is_empty() {
            String::new()
        } else {
            code(&column.type_name)
        };
        let description = texts
            .columns
            .get(&column.name)
            .map(|text| cell(text))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "| {} | {type_name} | {nullable} | {} | {} | {description} |",
            code(&column.name),
            key.join(", "),
            default.join(", "),
        );
    }
    if !table.columns.is_empty() && !catalog.reads_defaults() {
        out.push_str("\nDefaults are not read from this database.\n");
    }

    if !differs.is_empty() {
        out.push_str("\n## Descriptions that differ\n\nBoth the file and the database changed. The text above is the file's. This is the database's:\n\n");
        for item in differs {
            let name = match &item.column {
                Some(column) => code(column),
                None => "This object".to_string(),
            };
            let _ = writeln!(out, "- {name}: {}", cell(&item.database));
        }
    }

    let mut incoming: Vec<&Relation> = catalog
        .relations
        .iter()
        .filter(|r| r.to == table.id && r.from != table.id)
        .collect();
    incoming.sort();
    if !outgoing.is_empty() || !incoming.is_empty() {
        out.push_str("\n## Relationships\n\n");
        for r in outgoing {
            let _ = writeln!(
                out,
                "- {} refers to {} {} ({})",
                columns_list(&r.from_columns),
                paths.link(&r.to, true),
                columns_list(&r.to_columns),
                cardinality(catalog, r)
            );
        }
        for r in &incoming {
            let _ = writeln!(
                out,
                "- {} {} refers to {} ({})",
                paths.link(&r.from, true),
                columns_list(&r.from_columns),
                columns_list(&r.to_columns),
                cardinality(catalog, r)
            );
        }
        let mut shown = BTreeSet::from([table.id.clone()]);
        let mut left_out = BTreeSet::new();
        for id in outgoing
            .iter()
            .map(|r| &r.to)
            .chain(incoming.iter().map(|r| &r.from))
        {
            if shown.contains(id) || catalog.table(id).is_none() {
                continue;
            }
            if shown.len() <= NEIGHBOURS {
                shown.insert(id.clone());
            } else {
                left_out.insert(id.clone());
            }
        }
        out.push('\n');
        out.push_str(&diagram::mermaid(catalog, &shown));
        if !left_out.is_empty() {
            let _ = writeln!(
                out,
                "\n{} more related tables are in the list above, not in the diagram.",
                left_out.len()
            );
        }
    }

    out.push_str("\n## Notes\n\n");
    block(&mut out, "notes", &texts.notes);
    out
}

/// People's texts from a page [`render`] wrote and somebody may have edited.
pub fn parse(page: &str) -> Result<PageTexts, String> {
    let page = page.replace("\r\n", "\n");
    let mut texts = PageTexts {
        description: read_block(&page, "description")?,
        notes: read_block(&page, "notes")?,
        columns: BTreeMap::new(),
    };
    // The table starts after the description, which may hold one of its own.
    let after = page
        .split_once("<!-- /sqlly:description -->")
        .map_or("", |(_, rest)| rest);
    let Some(rows) = table_rows(after, "Column") else {
        // Without it every column text would look removed.
        return if after.contains(NO_COLUMNS) {
            Ok(texts)
        } else {
            Err("the table of columns is missing".to_string())
        };
    };
    for line in rows {
        let Some(row) = cells(line) else { continue };
        // Five cells before it; an empty last cell may have lost its bar.
        if row.len() < 5 {
            return Err(format!("this table row is damaged: {line}"));
        }
        // An unescaped bar in a hand-written text made more cells.
        let text = uncell(&row[5.min(row.len())..].join(" | "));
        if !text.is_empty() {
            texts.columns.insert(uncode(row[0]), text);
        }
    }
    Ok(texts)
}

/// The list of procedures, functions and triggers. The engines' own
/// descriptions of these are not read, so the file is where they live.
pub fn render_routines(routines: &[Routine], texts: &BTreeMap<ObjectId, String>) -> String {
    let mut out = format!(
        "{GENERATED}\n# Procedures, functions and triggers\n\n| Name | Kind | Description |\n| --- | --- | --- |\n"
    );
    // MySQL allows a procedure and a function of one name. They share a row,
    // because a text is found again by its label.
    for same in routines.chunk_by(|a, b| a.id == b.id) {
        let id = &same[0].id;
        let text = texts.get(id).map(|t| cell(t)).unwrap_or_default();
        let kinds: Vec<&str> = same.iter().map(|r| r.kind).collect();
        let _ = writeln!(
            out,
            "| {} | {} | {text} |",
            code(&id.label()),
            kinds.join(", ")
        );
    }
    out
}

/// Descriptions by label; a label is what the file shows.
pub fn parse_routines(page: &str) -> Result<BTreeMap<String, String>, String> {
    let mut texts = BTreeMap::new();
    let page = page.replace("\r\n", "\n");
    let rows = table_rows(&page, "Name").ok_or("the table of routines is missing")?;
    for line in rows {
        let Some(row) = cells(line) else { continue };
        if row.len() < 2 {
            return Err(format!("this table row is damaged: {line}"));
        }
        let text = uncell(&row[2.min(row.len())..].join(" | "));
        if !text.is_empty() {
            texts.insert(uncode(row[0]), text);
        }
    }
    Ok(texts)
}

/// Texts whose table, column or routine is gone, ready to come back with it.
pub fn render_gone(gone: &BTreeMap<GoneKey, String>) -> String {
    let mut out = format!(
        "{GENERATED}\n# Kept descriptions\n\nThese tables, columns and routines are no longer in the dictionary. Their texts return with them. Delete a block to drop its text for good.\n"
    );
    for (key, text) in gone {
        let label = inline(&key.object.label());
        let title = match (key.part, &key.column) {
            (Part::Column, Some(column)) => format!("{label}, column {}", code(column)),
            (Part::Notes, _) => format!("{label}, notes"),
            _ => label,
        };
        let _ = write!(
            out,
            "\n## {title}\n\n{GONE}{}{END}\n{}\n<!-- /sqlly:gone -->\n",
            marker_json(key),
            guard(text)
        );
    }
    out
}

pub fn parse_gone(page: &str) -> Result<BTreeMap<GoneKey, String>, String> {
    let page = page.replace("\r\n", "\n");
    let mut found = BTreeMap::new();
    let mut rest = page.as_str();
    let open = format!("\n{GONE}");
    while let Some((_, after)) = rest.split_once(&open) {
        let (json, after) = after
            .split_once(END)
            .ok_or("a sqlly:gone line is damaged")?;
        let key: GoneKey =
            serde_json::from_str(json).map_err(|e| format!("a sqlly:gone line is damaged: {e}"))?;
        let (text, after) = after
            .split_once("<!-- /sqlly:gone -->")
            .ok_or("the line <!-- /sqlly:gone --> is missing")?;
        let text = tidy(&unguard(text));
        if !text.is_empty() {
            found.insert(key, text);
        }
        rest = after;
    }
    Ok(found)
}

/// The start page: every table with the first line of its description.
pub fn render_index(
    title: &str,
    catalog: &Catalog,
    descriptions: &BTreeMap<ObjectId, String>,
    paths: &Paths,
    extra: &[(&str, &str)],
) -> String {
    let mut out = format!(
        "{GENERATED}\n# {}\n\nGenerated by SQLly from the database. Edit descriptions and notes on a table's page; the rest is rewritten.\n",
        inline(title)
    );
    if !extra.is_empty() {
        out.push('\n');
        for (label, file) in extra {
            let _ = writeln!(out, "- [{label}]({file})");
        }
    }
    let mut schema: Option<&str> = None;
    for table in &catalog.tables {
        if schema != Some(table.id.schema.as_str()) {
            schema = Some(&table.id.schema);
            if table.id.schema.is_empty() {
                out.push_str("\n## Tables and views\n");
            } else {
                let _ = writeln!(out, "\n## {}", inline(&table.id.schema));
            }
            out.push_str("\n| Name | Kind | Description |\n| --- | --- | --- |\n");
        }
        let first = descriptions
            .get(&table.id)
            .and_then(|t| t.lines().next())
            .map(cell)
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "| {} | {} | {first} |",
            paths.link(&table.id, false),
            table.kind.english()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::{column, shop};
    use super::*;

    fn page(catalog: &Catalog, at: usize, texts: &PageTexts) -> String {
        let paths = Paths::new(catalog.tables.iter().map(|t| t.id.clone()));
        render(catalog, &catalog.tables[at], texts, &[], &paths)
    }

    #[test]
    fn hostile_names_and_texts_survive_the_round_trip() {
        let mut catalog = shop();
        let names = [
            "a|b", "a`b", "``", "line\\", "x\\|y", "-->", "<br>", "Größe", "a b", "`lead",
        ];
        catalog.tables[0].columns = names.iter().map(|n| column(n, "text")).collect();
        catalog.tables[0].id.name = "we--ird > | `t`".to_string();
        let mut texts = PageTexts {
            description:
                "One\n\n| Column | not | ours |\n| --- | --- | --- |\n<!-- /sqlly:description -->"
                    .to_string(),
            notes: "## Columns\n<!-- /sqlly:notes --> end".to_string(),
            ..PageTexts::default()
        };
        for name in names {
            texts.columns.insert(
                name.to_string(),
                format!("about {name}\nsecond | line <br> <!-- x -->"),
            );
        }
        let page = page(&catalog, 0, &texts);
        assert_eq!(parse(&page).unwrap(), texts);
        assert_eq!(parse(&page.replace('\n', "\r\n")).unwrap(), texts);
        assert_eq!(page_object(&page), Some(catalog.tables[0].id.clone()));
    }

    #[test]
    fn a_text_that_looks_like_our_own_escapes_comes_back_the_same() {
        let catalog = shop();
        for text in [
            "a<br/>b",
            "a<br />b",
            "&lt;br&gt;",
            "&amp;lt;br",
            "lt;br amp;lt;br",
            "&lt;!-- x",
            "&amp;lt;!--",
            "<BR> <brown> \\|",
        ] {
            let mut texts = PageTexts {
                description: text.to_string(),
                notes: text.to_string(),
                ..PageTexts::default()
            };
            texts.columns.insert("name".to_string(), text.to_string());
            assert_eq!(parse(&page(&catalog, 0, &texts)).unwrap(), texts, "{text}");
        }
    }

    #[test]
    fn a_column_named_like_a_marker_hides_no_text() {
        let mut catalog = shop();
        let names = ["<!-- sqlly:notes -->", "<!-- /sqlly:notes -->"];
        catalog.tables[0].columns = names.iter().map(|n| column(n, "text")).collect();
        let texts = PageTexts {
            notes: "Ask sales".to_string(),
            ..PageTexts::default()
        };
        assert_eq!(parse(&page(&catalog, 0, &texts)).unwrap(), texts);

        let key = GoneKey {
            object: ObjectId::new("s", "t"),
            part: Part::Column,
            column: Some("<!-- sqlly:gone {} -->".to_string()),
        };
        let gone = BTreeMap::from([(key, "text".to_string())]);
        assert_eq!(parse_gone(&render_gone(&gone)).unwrap(), gone);
    }

    #[test]
    fn a_formatter_may_pad_the_table_but_not_lose_it() {
        let page = page(&shop(), 0, &PageTexts::default());
        let padded = page.replace("| Column | Type |", "| Column      | Type   |");
        let row = "| `name` | `text` | no |  |  |  |";
        assert!(padded.contains(row), "{padded}");
        let padded = padded.replace(row, "| `name`      | `text` | no |  |  | Full name   |");
        assert_eq!(parse(&padded).unwrap().columns["name"], "Full name");
        let lost = page.replace("| Column | Type |", "| Field | Type |");
        assert!(parse(&lost).is_err());
        assert_eq!(
            settled_line("|  a  | ------ |"),
            settled_line("| a | --- |")
        );
    }

    #[test]
    fn a_procedure_and_a_function_of_one_name_share_a_row() {
        let id = ObjectId::new("", "tax");
        let routines = ["Function", "Procedure"].map(|kind| Routine {
            id: id.clone(),
            kind,
        });
        let texts = BTreeMap::from([(id, "Adds tax".to_string())]);
        let page = render_routines(&routines, &texts);
        assert!(
            page.contains("| `tax` | Function, Procedure | Adds tax |"),
            "{page}"
        );
    }

    #[test]
    fn a_page_says_when_defaults_were_not_read() {
        let mut catalog = shop();
        let note = "Defaults are not read";
        assert!(!page(&catalog, 0, &PageTexts::default()).contains(note));
        catalog.engine = sqlly_core::DatabaseType::Oracle;
        assert!(page(&catalog, 0, &PageTexts::default()).contains(note));
    }

    #[test]
    fn a_hand_edited_row_is_read_leniently_but_never_dropped() {
        let texts = PageTexts::default();
        let page = page(&shop(), 1, &texts);
        let row = page.lines().find(|l| l.contains("`total`")).unwrap();
        let edited = page.replace(row, "|`total`|`numeric(10,2)`|no|||Net | without tax");
        let parsed = parse(&edited).unwrap();
        assert_eq!(parsed.columns["total"], "Net | without tax");
        let damaged = page.replace(row, "| total | gone");
        assert!(parse(&damaged).is_err());
        let no_end = page.replace("<!-- /sqlly:notes -->", "");
        assert!(parse(&no_end).is_err());
    }

    #[test]
    fn the_page_states_keys_and_cardinality() {
        let page = page(&shop(), 1, &PageTexts::default());
        assert!(
            page.contains("| `id` | `bigint` | no | PK | identity |  |"),
            "{page}"
        );
        assert!(page.contains("(public.customers.md)"), "{page}");
        assert!(page.contains("many to one, optional"), "{page}");
        assert!(page.contains("```mermaid"), "{page}");
    }

    #[test]
    fn file_names_are_portable_and_distinct() {
        let ids = [
            ObjectId::new("public", "orders"),
            ObjectId::new("public", "Orders"),
            ObjectId::new("a.b", "c"),
            ObjectId::new("a", "b.c"),
            ObjectId::new("con", "t"),
            ObjectId::new("", "lpt1"),
            ObjectId::new("", "../../etc/passwd"),
            ObjectId::new("", "x".repeat(300)),
            ObjectId::new("", "表"),
            ObjectId::new("", "格"),
        ];
        let paths = Paths::new(ids.clone());
        let mut seen = BTreeSet::new();
        for id in &ids {
            let name = paths.get(id).unwrap();
            assert!(name.len() < 120 && !name.contains(['/', '\\']), "{name}");
            assert!(!name.to_lowercase().starts_with("con."), "{name}");
            assert!(seen.insert(name.to_lowercase()), "{name}");
        }
        let plain = Paths::new([ObjectId::new("public", "orders")]);
        assert_eq!(
            plain.get(&ObjectId::new("public", "orders")),
            Some("public.orders.md")
        );
    }

    #[test]
    fn gone_texts_and_routines_round_trip() {
        let key = |part, column: Option<&str>| GoneKey {
            object: ObjectId::new("a--b", "c>d"),
            part,
            column: column.map(str::to_string),
        };
        let gone = BTreeMap::from([
            (key(Part::Description, None), "text\n<!-- x -->".to_string()),
            (key(Part::Column, Some("x-->")), "col".to_string()),
            (key(Part::Notes, None), "## heading".to_string()),
        ]);
        assert_eq!(parse_gone(&render_gone(&gone)).unwrap(), gone);

        let catalog = shop();
        let id = catalog.routines[0].id.clone();
        let texts = BTreeMap::from([(id.clone(), "Ends | the day".to_string())]);
        let parsed = parse_routines(&render_routines(&catalog.routines, &texts)).unwrap();
        assert_eq!(parsed[&id.label()], "Ends | the day");
    }

    #[test]
    fn merge_markers_are_seen() {
        assert!(has_merge_markers("a\n<<<<<<< HEAD\nb"));
        assert!(!has_merge_markers("a << b"));
    }
}
