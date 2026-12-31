//! Which parts of a file are comments. A name in one is worth listing, after
//! the code. When in doubt a part counts as code.

use std::ops::Range;

/// Comments of a file, in order. Empty for formats that have none or whose
/// code sits inside strings.
pub fn remarks_in(path: &str, text: &str) -> Vec<Range<u32>> {
    // Only the SQL of a view or procedure read from a catalog has no path.
    let end = match path {
        "" => "sql".into(),
        _ => path.rsplit('.').next().unwrap_or("").to_lowercase(),
    };
    let mut out = match end.as_str() {
        "sql" => code(text, &SQL),
        "py" => python(text),
        "pq" | "m" => code(text, &M),
        "tmdl" => whole_lines(text, &["///", "//", "--"]),
        "yml" | "yaml" | "toml" => whole_lines(text, &["#"]),
        _ => return Vec::new(),
    };
    // Notebook files keep cells in other languages, and settings, in lines
    // that look like comments.
    let kept: Vec<Range<u32>> = lines(text)
        .filter(|(_, l)| {
            ["#", "--", "//"].iter().any(|mark| {
                l.trim_start().strip_prefix(mark).is_some_and(|l| {
                    let l = l.trim_start();
                    l.starts_with("MAGIC") || l.starts_with("META")
                })
            })
        })
        .map(|(at, l)| at as u32..(at + l.len()) as u32)
        .collect();
    if !kept.is_empty() {
        out.retain(|r| {
            let n = kept.partition_point(|k| k.end <= r.start);
            kept.get(n).is_none_or(|k| k.start >= r.end)
        });
    }
    out
}

fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n').map(move |l| {
        let from = at;
        at += l.len();
        (from, l)
    })
}

fn whole_lines(text: &str, marks: &[&str]) -> Vec<Range<u32>> {
    lines(text)
        .filter(|(_, l)| marks.iter().any(|m| l.trim_start().starts_with(m)))
        .map(|(at, l)| at as u32..(at + l.len()) as u32)
        .collect()
}

struct Marks {
    line: &'static str,
    /// Opening and closing quotes; a doubled closer stands for itself.
    quotes: &'static [(u8, u8)],
    /// Block comments nest.
    nests: bool,
}

const SQL: Marks = Marks {
    line: "--",
    quotes: &[(b'\'', b'\''), (b'"', b'"'), (b'[', b']'), (b'`', b'`')],
    nests: true,
};
const M: Marks = Marks {
    line: "//",
    quotes: &[(b'"', b'"')],
    nests: false,
};

fn code(text: &str, marks: &Marks) -> Vec<Range<u32>> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let from = i;
        if let Some((_, close)) = marks.quotes.iter().find(|(open, _)| *open == b[i]) {
            i += 1;
            while i < b.len() {
                if b[i] == *close {
                    if b.get(i + 1) != Some(close) {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            if i >= b.len() {
                // A quote that never ends: what is code is not clear.
                return Vec::new();
            }
            i += 1;
        } else if b[i..].starts_with(marks.line.as_bytes()) {
            while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                i += 1;
            }
            out.push(from as u32..i as u32);
        } else if b[i..].starts_with(b"/*") {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else if marks.nests && b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Vec::new();
            }
            out.push(from as u32..i as u32);
        } else {
            i += 1;
        }
    }
    out
}

/// Python is read cell by cell: a quote left open in one says nothing about
/// the next.
fn python(text: &str) -> Vec<Range<u32>> {
    let mut out = Vec::new();
    let mut from = 0;
    let cuts: Vec<usize> = lines(text)
        .filter(|(_, l)| l.starts_with("# CELL ***") || l.starts_with("# METADATA ***"))
        .map(|(at, _)| at)
        .chain([text.len()])
        .collect();
    for to in cuts {
        if let Some(found) = python_cell(&text.as_bytes()[from..to]) {
            out.extend(
                found
                    .into_iter()
                    .map(|r| (r.start + from) as u32..(r.end + from) as u32),
            );
        }
        from = to;
    }
    out
}

fn python_cell(b: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => {
                let from = i;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                out.push(from..i);
            }
            q @ (b'"' | b'\'') => {
                let triple = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
                i += if triple { 3 } else { 1 };
                loop {
                    match b.get(i) {
                        None => return None,
                        Some(b'\\') => i += 2,
                        Some(b'\n') if !triple => return None,
                        Some(c) if *c == q => {
                            if !triple {
                                i += 1;
                                break;
                            }
                            if b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q) {
                                i += 3;
                                break;
                            }
                            i += 1;
                        }
                        Some(_) => i += 1,
                    }
                }
            }
            _ => i += 1,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, text: &str) -> Vec<String> {
        remarks_in(path, text)
            .into_iter()
            .map(|r| text[r.start as usize..r.end as usize].trim().to_string())
            .collect()
    }

    #[test]
    fn comments_are_told_from_code_and_strings() {
        assert_eq!(
            found("a.sql", "SELECT '-- a' /* b /* c */ */ FROM [--d] -- e\nx"),
            ["/* b /* c */ */", "-- e"]
        );
        assert_eq!(
            found("a.py", "x = '# a'  # b\ny = '''\n# c\n'''\n# d"),
            ["# b", "# d"]
        );
        assert_eq!(
            found("a.pq", "a = \"http://x\" // b\n/* c */"),
            ["// b", "/* c */"]
        );
        assert_eq!(found("a.tmdl", "/// a\ncolumn b // c"), ["/// a"]);
        assert!(found("a.json", "{\"a\": \"-- b\"}").is_empty());
        assert_eq!(found("", "SELECT 1 -- a"), ["-- a"]);
        assert!(found("LICENSE", "-- a").is_empty());
    }

    #[test]
    fn cells_and_settings_kept_in_comments_are_code() {
        assert_eq!(
            found(
                "a.py",
                "# META {\"a\": 1}\n# CELL ****\n# MAGIC %%sql\n# MAGIC -- b\n# c"
            ),
            ["# CELL ****", "# c"]
        );
        assert!(found("a.sql", "-- MAGIC print('a')").is_empty());
    }

    #[test]
    fn a_quote_that_never_ends_leaves_no_comments() {
        assert!(found("a.sql", "-- a\nSELECT 'b\n-- c").is_empty());
        assert_eq!(
            found("a.py", "x = '''\n# a\n# CELL ****\n# b"),
            ["# CELL ****", "# b"]
        );
    }
}
