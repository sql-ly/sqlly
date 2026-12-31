//! Quoting for generated KQL. Every generated command goes through these: a
//! table called `it's` or a value ending in a backslash must never change
//! what the command does.

use std::collections::HashSet;

/// `value` as a KQL string literal.
pub fn string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // U+2028 and U+2029 end a line for some readers of the script.
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// `name` as an entity or column name, always bracket-quoted.
pub fn entity(name: &str) -> String {
    format!("[{}]", string_literal(name))
}

/// Column names a `datatable` accepts: none blank, none twice. The first
/// column of a name keeps it and a repeat gets `_2`, `_3`; a blank name
/// becomes `Column` with its position. A made-up name is never one that
/// another column has.
pub fn unique_names<'a>(names: impl Iterator<Item = &'a str> + Clone) -> Vec<String> {
    let mut taken: HashSet<String> = names.clone().map(str::to_string).collect();
    let mut seen = HashSet::new();
    names
        .enumerate()
        .map(|(at, name)| {
            let blank = name.trim().is_empty();
            if !blank && seen.insert(name) {
                return name.to_string();
            }
            let base = if blank {
                format!("Column{}", at + 1)
            } else {
                name.to_string()
            };
            let mut unique = base.clone();
            let mut n = 2;
            while !taken.insert(unique.clone()) {
                unique = format!("{base}_{n}");
                n += 1;
            }
            unique
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_made_up_name_is_never_a_real_one() {
        let unique = |names: &[&str]| unique_names(names.iter().copied());
        assert_eq!(unique(&["a", "a", "a"]), ["a", "a_2", "a_3"]);
        assert_eq!(unique(&["a", "a", "a_2"]), ["a", "a_3", "a_2"]);
        assert_eq!(unique(&["a_2", "a", "a"]), ["a_2", "a", "a_3"]);
        assert_eq!(
            unique(&["", "Column1", " "]),
            ["Column1_2", "Column1", "Column3"]
        );
        assert_eq!(unique(&["a", "A"]), ["a", "A"]);
    }

    #[test]
    fn a_name_cannot_end_its_own_quotes() {
        assert_eq!(entity("StormEvents"), "['StormEvents']");
        assert_eq!(entity("it's"), r"['it\'s']");
        assert_eq!(string_literal("a\\"), r"'a\\'");
        assert_eq!(string_literal("a\n.drop table T"), r"'a\n.drop table T'");
        assert_eq!(string_literal("a\u{2028}b\u{85}"), r"'a\u2028b\u0085'");
    }
}
