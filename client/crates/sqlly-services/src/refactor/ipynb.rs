//! Edits inside a Jupyter file. Writing it through SQLLY's own exporter would
//! drop outputs, the kernel, `%%sql` lines and every field SQLLY does not
//! know, so only the text of the changed cells is replaced.

use std::ops::Range;

use super::splice;
use crate::notebook::migrate::strip_sql_magic;

/// The changes to one cell: spans in the SQL SQLLY reads from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellEdits {
    /// Position in the file's `cells`.
    pub cell: usize,
    pub edits: Vec<(Range<usize>, String)>,
}

/// `text` with `cells` changed and every other byte as it was. `None` when an
/// edit cannot be placed, for example because it spans two entries of a cell's list.
pub fn replace_in_cells(text: &str, cells: &[CellEdits]) -> Option<String> {
    let start = skip_space(text.as_bytes(), 0);
    let root = start..value_end(text.as_bytes(), start)?;
    let all = children(text, &member(text, &root, "cells")?)?;
    let mut out: Vec<(Range<usize>, String)> = Vec::new();
    for change in cells {
        let source = member(text, &all.get(change.cell)?.1, "source")?;
        // One string, or a list with a string per line.
        let parts: Vec<Range<usize>> = if text[source.clone()].starts_with('"') {
            vec![source]
        } else {
            let lines = children(text, &source)?;
            lines.into_iter().map(|(_, span)| span).collect()
        };
        let strings = parts
            .iter()
            .map(|span| serde_json::from_str::<String>(&text[span.clone()]).ok())
            .collect::<Option<Vec<String>>>()?;
        let written = strings.concat();
        let read = strip_sql_magic(&written);
        let mut per_part: Vec<Vec<(Range<usize>, &str)>> = vec![Vec::new(); parts.len()];
        for (span, new) in &change.edits {
            let at = written_at(&written, &read, span.start)?;
            if written.get(at..at + span.len())? != read.get(span.clone())? {
                return None;
            }
            let mut from = 0;
            let index = strings.iter().position(|part| {
                let here = at >= from && at + span.len() <= from + part.len();
                if !here {
                    from += part.len();
                }
                here
            })?;
            per_part[index].push((at - from..at - from + span.len(), new.as_str()));
        }
        for ((part, string), edits) in parts.into_iter().zip(&strings).zip(&per_part) {
            if !edits.is_empty() {
                let new = splice(string, edits.iter().map(|(span, new)| (span, *new)));
                out.push((part, serde_json::to_string(&new).ok()?));
            }
        }
    }
    Some(splice(
        text,
        out.iter().map(|(span, new)| (span, new.as_str())),
    ))
}

/// Where byte `at` of `read`, a cell without its SQL magics, is in the cell
/// as `written`.
fn written_at(written: &str, read: &str, at: usize) -> Option<usize> {
    if written.trim_start().starts_with("%%sql") {
        return Some(written.len() - read.len() + at);
    }
    let (mut from, mut to) = (0, 0);
    for line in written.split_inclusive('\n') {
        let kept = line.strip_prefix("%sql ").unwrap_or(line).len();
        if at < to + kept {
            return Some(from + line.len() - kept + at - to);
        }
        from += line.len();
        to += kept;
    }
    None
}

/// The value of `name` in the JSON object at `object`; the last one wins, as
/// it does for the parser.
fn member(text: &str, object: &Range<usize>, name: &str) -> Option<Range<usize>> {
    children(text, object)?
        .into_iter()
        .rev()
        .find(|(key, _)| key.as_deref() == Some(name))
        .map(|(_, span)| span)
}

/// The values of the JSON object or list at `parent`, with their keys.
fn children(text: &str, parent: &Range<usize>) -> Option<Vec<(Option<String>, Range<usize>)>> {
    let bytes = text.as_bytes();
    let named = match bytes.get(parent.start)? {
        b'{' => true,
        b'[' => false,
        _ => return None,
    };
    let mut out = Vec::new();
    let mut at = skip_space(bytes, parent.start + 1);
    while at + 1 < parent.end {
        let key = if named {
            let end = string_end(bytes, at)?;
            let key = serde_json::from_str::<String>(text.get(at..end)?).ok()?;
            let colon = skip_space(bytes, end);
            at = skip_space(bytes, colon + 1);
            Some(key)
        } else {
            None
        };
        let end = value_end(bytes, at)?;
        if end == at {
            return None;
        }
        out.push((key, at..end));
        at = skip_space(bytes, end);
        if bytes.get(at) == Some(&b',') {
            at = skip_space(bytes, at + 1);
        }
    }
    Some(out)
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// Where the string that opens at `at` ends, its closing quote included.
fn string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut at = at + 1;
    loop {
        match bytes.get(at)? {
            b'\\' => at += 2,
            b'"' => return Some(at + 1),
            _ => at += 1,
        }
    }
}

/// Where the JSON value that starts at `at` ends.
fn value_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    let mut depth = 0_usize;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'"' => {
                at = string_end(bytes, at)?;
                if depth == 0 {
                    return Some(at);
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' if depth == 0 => return Some(at),
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            b',' if depth == 0 => return Some(at),
            other if depth == 0 && other.is_ascii_whitespace() => return Some(at),
            _ => {}
        }
        at += 1;
    }
    (depth == 0).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"{
 "cells": [
  {"cell_type": "markdown", "source": "email, not SQL", "attachments": {"a.png": {}}},
  {
   "cell_type": "code",
   "execution_count": 7,
   "x-tool": {"cells": ["\"}]", 1.50]},
   "outputs": [{"output_type": "stream", "text": ["email\n"]}],
   "source": [
    "%%sql\n",
    "select 'é', email\n",
    "from customers"
   ]
  },
  {"cell_type": "code", "source": "%sql select 1\n%sql select email from customers"}
 ],
 "metadata": {"kernelspec": {"name": "python3"}, "x-own": [1, 2]},
 "nbformat": 4, "nbformat_minor": 2, "x-last": null
}
"#;

    fn edit(cell: usize, read: &str) -> CellEdits {
        let at = read.find("email").expect("email");
        CellEdits {
            cell,
            edits: vec![(at..at + 5, "\"new\"".to_string())],
        }
    }

    #[test]
    fn only_the_renamed_word_changes_in_a_foreign_file() {
        let new = replace_in_cells(
            FILE,
            &[
                edit(1, "select 'é', email\nfrom customers"),
                edit(2, "select 1\nselect email from customers"),
            ],
        )
        .expect("edited");
        let expected = FILE
            .replace("select 'é', email", r#"select 'é', \"new\""#)
            .replace("select email from", r#"select \"new\" from"#);
        assert_eq!(new, expected);
        assert!(serde_json::from_str::<serde_json::Value>(&new).is_ok());
    }

    #[test]
    fn nothing_to_change_gives_the_same_bytes() {
        assert_eq!(replace_in_cells(FILE, &[]).as_deref(), Some(FILE));
    }

    #[test]
    fn an_edit_that_does_not_fit_is_refused() {
        let across = CellEdits {
            cell: 1,
            edits: vec![(12..25, "x".to_string())],
        };
        assert_eq!(replace_in_cells(FILE, &[across]), None);
        assert_eq!(replace_in_cells(FILE, &[edit(9, "email")]), None);
        assert_eq!(replace_in_cells("[]", &[edit(0, "email")]), None);
        assert_eq!(replace_in_cells("{\"cells\": [", &[edit(0, "email")]), None);
    }
}
