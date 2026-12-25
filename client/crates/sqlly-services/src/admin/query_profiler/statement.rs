//! Working with captured statement text: taking the values out so repeats can
//! be counted, and turning a parameterized call into a script a person can
//! read and run.

/// Longest key a statement is grouped under.
const MAX_KEY_BYTES: usize = 4 * 1024;

/// The statement with literals replaced by `?`, comments dropped and
/// whitespace collapsed. A parameterized call is reduced to the statement
/// inside it first. Lists of values collapse, so `IN (1, 2)` and
/// `IN (1, 2, 3)` are the same statement.
pub fn normalized_statement(text: &str) -> String {
    let inner = parse_call(text).map(|call| call.statement);
    let text = inner.as_deref().unwrap_or(text);
    let mut out = String::with_capacity(text.len().min(MAX_KEY_BYTES));
    // `sp_execute 12, …` runs prepared statement 12: the handle is all that
    // tells one statement from another, so it is not a value.
    let mut text = text;
    if let Some(args) =
        strip_word(text.trim_start(), "exec").and_then(|rest| strip_word(rest, "sp_execute"))
    {
        let end = args
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(args.len());
        out.push_str("exec sp_execute ");
        out.push_str(&args[..end]);
        text = &args[end..];
    }
    let mut pending_space = false;
    let mut chars = text.char_indices().peekable();
    let push = |out: &mut String, pending: &mut bool, piece: &str| {
        if *pending && !out.is_empty() {
            out.push(' ');
        }
        *pending = false;
        out.push_str(piece);
    };
    while let Some((at, ch)) = chars.next() {
        if out.len() >= MAX_KEY_BYTES {
            break;
        }
        let rest = &text[at..];
        let skip_to = |chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>, end: usize| {
            while chars.peek().is_some_and(|(ix, _)| *ix < end) {
                chars.next();
            }
        };
        if ch.is_whitespace() {
            pending_space = true;
        } else if rest.starts_with("--") {
            skip_to(&mut chars, at + rest.find('\n').unwrap_or(rest.len()));
            pending_space = true;
        } else if rest.starts_with("/*") {
            let end = rest.find("*/").map_or(rest.len(), |end| end + 2);
            skip_to(&mut chars, at + end);
            pending_space = true;
        } else if ch == '\'' || (matches!(ch, 'N' | 'n') && rest[1..].starts_with('\'')) {
            let quote = usize::from(ch != '\'');
            let end = quote + quoted_len(&rest[quote..], '\'').unwrap_or(rest.len() - quote);
            skip_to(&mut chars, at + end);
            push(&mut out, &mut pending_space, "?");
        } else if ch == '[' || ch == '"' {
            let close = if ch == '[' { ']' } else { '"' };
            let end = quoted_len(rest, close).unwrap_or(rest.len());
            skip_to(&mut chars, at + end);
            push(&mut out, &mut pending_space, &rest[..end]);
        } else if ch.is_ascii_digit() {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
                .unwrap_or(rest.len());
            skip_to(&mut chars, at + end);
            push(&mut out, &mut pending_space, "?");
        } else if ch.is_alphabetic() || matches!(ch, '_' | '@' | '#') {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$')))
                .unwrap_or(rest.len());
            skip_to(&mut chars, at + end);
            push(&mut out, &mut pending_space, &rest[..end]);
        } else {
            push(&mut out, &mut pending_space, ch.encode_utf8(&mut [0; 4]));
        }
        // `?, ?` folds into the `?` before it.
        for repeat in ["?, ?", "?,?", "? , ?", "? ,?"] {
            if out.ends_with(repeat) {
                out.truncate(out.len() - repeat.len() + 1);
            }
        }
    }
    let trimmed = out.trim_end_matches([';', ' ']).len();
    out.truncate(trimmed);
    out
}

/// The captured call as a script: one DECLARE per parameter with the value it
/// was sent with, then the statement itself. `None` when the text is not a
/// parameterized call SQLly understands completely; show it as captured then.
pub fn editable_query(text: &str) -> Option<String> {
    let call = parse_call(text)?;
    let mut out = String::new();
    for (name, data_type, value) in &call.parameters {
        out.push_str(&format!("DECLARE {name} {data_type} = {value};\n"));
    }
    if !call.parameters.is_empty() {
        out.push('\n');
    }
    out.push_str(&call.statement);
    Some(out)
}

/// SQL Server hides the text of statements that handle passwords and shows
/// `--*CREATE LOGIN------` instead.
pub fn is_masked_by_server(text: &str) -> bool {
    text.trim_start().starts_with("--*") && text.trim_end().ends_with("---")
}

struct Call {
    statement: String,
    /// Name, type, value as written.
    parameters: Vec<(String, String, String)>,
}

fn parse_call(text: &str) -> Option<Call> {
    let mut text = text.trim().trim_end_matches(';').trim_end();
    // `declare @p1 int set @p1=1 exec sp_prepexec …`: the handle's setup.
    let mut prepared = false;
    if starts_with_word(text, "declare") {
        let at = find_ignore_case(text, "exec sp_prepexec ")?;
        text = &text[at..];
        // …and reading it back afterwards.
        if let Some(tail) = text.rfind(char::is_whitespace)
            && text[tail..].trim().starts_with('@')
            && ends_with_ignore_case(text[..tail].trim_end(), "select")
        {
            let head = text[..tail].trim_end();
            let head = &head[..head.len() - "select".len()];
            if head.ends_with(char::is_whitespace) {
                text = head.trim_end();
            }
        }
        prepared = true;
    }
    let rest = strip_word(text, "exec").or_else(|| strip_word(text, "execute"))?;
    let rest = rest.strip_prefix("sys.").unwrap_or(rest);
    let args = if prepared {
        strip_word(rest, "sp_prepexec")?
    } else {
        strip_word(rest, "sp_executesql")?
    };
    let args = split_arguments(args)?;
    if prepared {
        // handle OUTPUT, definitions, statement, values in order.
        let (definitions, statement, values) = match args.as_slice() {
            [_, definitions, statement, values @ ..] => (*definitions, *statement, values),
            _ => return None,
        };
        let statement = unquote(statement)?;
        let definitions = if definitions.eq_ignore_ascii_case("null") {
            Vec::new()
        } else {
            parse_definitions(&unquote(definitions)?)?
        };
        if definitions.len() != values.len() {
            return None;
        }
        let parameters = definitions
            .into_iter()
            .zip(values)
            .map(|((name, data_type), value)| Some((name, data_type, literal(value)?.to_string())))
            .collect::<Option<Vec<_>>>()?;
        return Some(Call {
            statement,
            parameters,
        });
    }
    let statement = unquote(args.first()?)?;
    let Some(definitions) = args.get(1) else {
        return Some(Call {
            statement,
            parameters: Vec::new(),
        });
    };
    let definitions = parse_definitions(&unquote(definitions)?)?;
    let values = &args[2..];
    if definitions.len() != values.len() {
        return None;
    }
    let mut parameters = Vec::with_capacity(definitions.len());
    for (ix, (name, data_type)) in definitions.into_iter().enumerate() {
        // `@name=value`, in any order; a bare value is taken by position.
        let named = values.iter().find_map(|value| {
            let (left, right) = value.split_once('=')?;
            left.trim().eq_ignore_ascii_case(&name).then_some(right)
        });
        let value = match named {
            Some(value) => value,
            None if !values[ix].starts_with('@') => values[ix],
            None => return None,
        };
        parameters.push((name, data_type, literal(value)?.to_string()));
    }
    Some(Call {
        statement,
        parameters,
    })
}

/// `@a int,@b decimal(10,2) output` as names and types. `None` for a
/// table-valued parameter, which has no literal.
fn parse_definitions(text: &str) -> Option<Vec<(String, String)>> {
    if text.trim().is_empty() {
        return Some(Vec::new());
    }
    split_arguments(text)?
        .into_iter()
        .map(|definition| {
            let (name, data_type) = definition.split_once(char::is_whitespace)?;
            let mut data_type = data_type.trim();
            for suffix in [" output", " out"] {
                if ends_with_ignore_case(data_type, suffix) {
                    data_type = data_type[..data_type.len() - suffix.len()].trim_end();
                }
            }
            let known = data_type.chars().all(|c| {
                c.is_alphanumeric() || matches!(c, '_' | '.' | '(' | ')' | ',' | ' ' | '[' | ']')
            });
            (name.starts_with('@')
                && is_parameter_name(name)
                && known
                && !data_type.is_empty()
                && !ends_with_ignore_case(data_type, " readonly"))
            .then(|| (name.to_string(), data_type.to_string()))
        })
        .collect()
}

fn is_parameter_name(name: &str) -> bool {
    name.len() > 1
        && name[1..]
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$'))
}

/// The value when it is one literal and nothing else.
fn literal(value: &str) -> Option<&str> {
    let value = value.trim();
    let value = match value.len().checked_sub(" output".len()) {
        Some(at) if ends_with_ignore_case(value, " output") => value[..at].trim_end(),
        _ => value,
    };
    let quoted = value.strip_prefix(['N', 'n']).unwrap_or(value);
    let ok = if quoted.starts_with('\'') {
        quoted_len(quoted, '\'') == Some(quoted.len())
    } else {
        value.eq_ignore_ascii_case("null")
            || (!value.is_empty()
                && value.starts_with(|c: char| {
                    c.is_ascii_digit() || matches!(c, '-' | '+' | '$' | '.')
                })
                && value.chars().enumerate().all(|(ix, c)| {
                    c.is_ascii_alphanumeric()
                        || c == '.'
                        || (ix == 0 && c == '$')
                        || (matches!(c, '-' | '+')
                            && (ix == 0 || value[..ix].ends_with(['e', 'E'])))
                }))
    };
    ok.then_some(value)
}

/// Split on commas outside quotes and parentheses.
fn split_arguments(text: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let ch = rest.chars().next()?;
        match ch {
            '\'' => {
                at += quoted_len(rest, '\'')?;
                continue;
            }
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                parts.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
        at += ch.len_utf8();
    }
    parts.push(text[start..].trim());
    (depth == 0).then_some(parts)
}

/// Bytes of the quoted run at the start of `text`, both quotes included; a
/// doubled closing quote is part of it.
fn quoted_len(text: &str, close: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, ch)) = chars.next() {
        if ch == close {
            if chars.peek().is_some_and(|(_, next)| *next == close) {
                chars.next();
            } else {
                return Some(at + ch.len_utf8());
            }
        }
    }
    None
}

fn unquote(text: &str) -> Option<String> {
    let text = text.trim();
    let text = text.strip_prefix(['N', 'n']).unwrap_or(text);
    (text.starts_with('\'') && quoted_len(text, '\'') == Some(text.len()))
        .then(|| text[1..text.len() - 1].replace("''", "'"))
}

fn starts_with_word(text: &str, word: &str) -> bool {
    strip_word(text, word).is_some()
}

fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let head = text.get(..word.len())?;
    let rest = &text[word.len()..];
    (head.eq_ignore_ascii_case(word) && rest.starts_with(char::is_whitespace))
        .then(|| rest.trim_start())
}

fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    text.len()
        .checked_sub(suffix.len())
        .and_then(|at| text.get(at..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

fn find_ignore_case(text: &str, needle: &str) -> Option<usize> {
    text.to_ascii_lowercase().find(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_layout_do_not_split_a_group() {
        let same = [
            "SELECT * FROM t WHERE id = 5 AND name = N'O''Brien'",
            "SELECT *\n  FROM t -- note\n WHERE id = 77 AND name = 'x';",
            "/* a */ SELECT * FROM t WHERE id = 0x1F AND name = ''",
        ];
        let keys: Vec<String> = same.iter().map(|s| normalized_statement(s)).collect();
        assert_eq!(keys[0], "SELECT * FROM t WHERE id = ? AND name = ?");
        assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
    }

    #[test]
    fn names_with_digits_and_quoted_names_are_kept() {
        assert_eq!(
            normalized_statement("SELECT a1, [b 2] FROM dbo.T3 WHERE @p1 = 1"),
            "SELECT a1, [b 2] FROM dbo.T3 WHERE @p1 = ?"
        );
    }

    #[test]
    fn value_lists_collapse() {
        assert_eq!(
            normalized_statement("SELECT 1 FROM t WHERE id IN (1, 2,3 , 4)"),
            "SELECT ? FROM t WHERE id IN (?)"
        );
    }

    #[test]
    fn prepared_handles_stay_apart() {
        assert_eq!(
            normalized_statement("exec sp_execute 12,5,N'a'"),
            "exec sp_execute 12,?"
        );
    }

    #[test]
    fn hidden_statements_are_recognized() {
        assert!(is_masked_by_server("--*ALTER LOGIN-----------------"));
        assert!(!is_masked_by_server("-- a note\nSELECT 1"));
    }

    #[test]
    fn broken_text_never_panics() {
        for text in [
            "'",
            "N'",
            "[é",
            "/* é",
            "-- é",
            "é'é",
            "1é",
            "exec sp_executesql N'",
            "",
        ] {
            normalized_statement(text);
            editable_query(text);
        }
    }

    #[test]
    fn a_parameterized_call_becomes_a_script() {
        assert_eq!(
            editable_query(
                "exec sp_executesql N'SELECT * FROM [Orders] AS [o] WHERE [o].[Ref] = @r AND [o].[Total] > @t AND [o].[At] < @d',N'@r nvarchar(4000),@t decimal(10,2),@d datetime2(7)',@r=N'it''s, ok',@t=-12.50,@d='2026-12-24 00:00:00'"
            )
            .unwrap(),
            "DECLARE @r nvarchar(4000) = N'it''s, ok';\n\
             DECLARE @t decimal(10,2) = -12.50;\n\
             DECLARE @d datetime2(7) = '2026-12-24 00:00:00';\n\n\
             SELECT * FROM [Orders] AS [o] WHERE [o].[Ref] = @r AND [o].[Total] > @t AND [o].[At] < @d"
        );
    }

    #[test]
    fn a_prepared_call_takes_values_in_order() {
        assert_eq!(
            editable_query(
                "declare @p1 int set @p1=3 exec sp_prepexec @p1 output,N'@P1 int,@P2 varchar(10)',N'UPDATE t SET a=@P2 WHERE id=@P1',7,'x'\nselect @p1"
            )
            .unwrap(),
            "DECLARE @P1 int = 7;\nDECLARE @P2 varchar(10) = 'x';\n\nUPDATE t SET a=@P2 WHERE id=@P1"
        );
    }

    #[test]
    fn output_parameters_and_calls_without_parameters() {
        assert_eq!(
            editable_query("EXEC sp_executesql N'SELECT 1'").as_deref(),
            Some("SELECT 1")
        );
        assert_eq!(
            editable_query("exec sp_executesql N'SET @o=1',N'@o int output',@o=NULL output")
                .as_deref(),
            Some("DECLARE @o int = NULL;\n\nSET @o=1")
        );
    }

    #[test]
    fn anything_not_fully_understood_is_left_alone() {
        for text in [
            "SELECT 1",
            "exec dbo.MyProc @a=1",
            "exec sp_executesql @sql",
            "exec sp_executesql N'SELECT 1',N'@t dbo.Ids readonly',@t=@p3",
            "exec sp_executesql N'SELECT @a',N'@a int',@a=1; DROP TABLE t",
            "exec sp_executesql N'SELECT @a',N'@a int',@a=1+(SELECT 2)",
            "exec sp_executesql N'SELECT @a',N'@a int',@b=1",
        ] {
            assert_eq!(editable_query(text), None, "{text}");
        }
    }
}
