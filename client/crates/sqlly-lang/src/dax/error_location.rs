//! Where the server says a query is wrong. Analysis Services writes
//! `Query (line, column) …`; an XMLA message location is appended by the
//! driver as `… (line L, column C)`. Both count from 1 within the request.

/// A location named in an error message.
struct Location {
    /// The bytes of the message that hold it.
    range: (usize, usize),
    /// Line and column, both from 1.
    place: (usize, usize),
    /// Written `line, column` rather than `line L, column C`.
    short: bool,
}

fn find(message: &str) -> Option<Location> {
    let pair = |from: usize, middle: &str| {
        let rest = &message[from..];
        let end = rest.find(')')?;
        let (line, column) = rest[..end].split_once(middle)?;
        Some((
            (from, from + end),
            (line.trim().parse().ok()?, column.trim().parse().ok()?),
        ))
    };
    if let Some(at) = message.find("Query (")
        && let Some((range, place)) = pair(at + "Query (".len(), ",")
    {
        return Some(Location {
            range,
            place,
            short: true,
        });
    }
    let at = message.rfind("(line ")?;
    let (range, place) = pair(at + "(line ".len(), ", column ")?;
    Some(Location {
        range,
        place,
        short: false,
    })
}

/// The `(line, column)`, both from 1, an error message names.
pub fn error_location(message: &str) -> Option<(usize, usize)> {
    find(message).map(|location| location.place)
}

/// `message` with every location in it counted from the start of the script,
/// for a query that began at `start` in `script`.
pub fn error_in_script(message: &str, script: &str, start: usize) -> String {
    if start == 0 {
        return message.to_string();
    }
    let before = &script[..start];
    let lines = before.matches('\n').count();
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let indent = before[line_start..].chars().count();
    // One error per line, each with a location of its own.
    message
        .split('\n')
        .map(|error| {
            let Some(Location {
                range,
                place: (line, column),
                short,
            }) = find(error)
            else {
                return error.to_string();
            };
            let column = if line == 1 {
                column.saturating_add(indent)
            } else {
                column
            };
            let line = line.saturating_add(lines);
            let place = if short {
                format!("{line}, {column}")
            } else {
                format!("{line}, column {column}")
            };
            format!("{}{place}{}", &error[..range.0], &error[range.1..])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The word of `script` an error message points at.
pub fn error_span(message: &str, script: &str) -> Option<(usize, usize)> {
    let (line, column) = error_location(message)?;
    let line_start = script
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum::<usize>();
    let text = script.get(line_start..)?.split('\n').next()?;
    let at = line_start
        + text
            .char_indices()
            .nth(column.saturating_sub(1))
            .map_or(text.trim_end().len(), |(i, _)| i);
    let token = super::lexer::lex(script)
        .into_iter()
        .find(|t| t.start <= at && at < t.end && !t.kind.is_trivia());
    Some(token.map_or((at, at), |t| (t.start, t.end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_are_moved_to_the_script_and_found_in_it() {
        let script = "EVALUATE {1}\n;  EVALUATE\n  {Nope}";
        let start = script.rfind("EVALUATE").unwrap();
        let moved = error_in_script("Query (2, 4) Cannot find 'Nope'.", script, start);
        assert_eq!(moved, "Query (3, 4) Cannot find 'Nope'.");
        let (a, b) = error_span(&moved, script).unwrap();
        assert_eq!(&script[a..b], "Nope");
        let moved = error_in_script("Bad. (line 1, column 2)", script, start);
        assert_eq!(moved, "Bad. (line 2, column 5)");
        assert_eq!(error_in_script("Bad.", script, start), "Bad.");
        assert_eq!(
            error_in_script("Query (1, 1) A\nQuery (2, 1) B", script, start),
            "Query (2, 4) A\nQuery (3, 1) B"
        );
        assert_eq!(error_location("Query (x, 1)"), None);
    }

    #[test]
    fn a_location_outside_the_script_is_harmless() {
        for message in ["Query (0, 0) x", "Query (99, 99) x", "x (line 1, column 0)"] {
            let _ = error_span(message, "EVALUATE 'é'");
            let _ = error_span(message, "");
        }
    }

    /// The numbers come from the server.
    #[test]
    fn a_huge_location_does_not_overflow() {
        let max = usize::MAX;
        for message in [
            format!("Query (1, {max}) x"),
            format!("Query ({max}, {max}) x"),
            format!("x (line {max}, column {max})"),
        ] {
            let moved = error_in_script(&message, "EVALUATE A;\n  EVALUATE B", 14);
            assert!(moved.contains(&max.to_string()), "{moved}");
            let _ = error_span(&moved, "EVALUATE A;\n  EVALUATE B");
        }
    }
}
