//! JSON as text: shown and edited without a parse and re-write, so a number
//! wider than 64 bits keeps every digit and key order never changes.

use crate::masking::MASKED;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token<'a> {
    Open(char),
    Close(char),
    Colon,
    Comma,
    /// A string with its quotes, or a number, `true`, `false`, `null`.
    Scalar(&'a str),
}

pub fn is_valid(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// The tokens of `text` with their byte offsets. Only for valid JSON.
fn tokens(text: &str) -> Vec<(usize, Token<'_>)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        i += 1;
        let token = match bytes[start] {
            b'{' | b'[' => Token::Open(bytes[start] as char),
            b'}' | b']' => Token::Close(bytes[start] as char),
            b':' => Token::Colon,
            b',' => Token::Comma,
            b if b.is_ascii_whitespace() => continue,
            b'"' => {
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(bytes.len());
                Token::Scalar(&text[start..i])
            }
            _ => {
                while i < bytes.len()
                    && !matches!(bytes[i], b',' | b':' | b'}' | b']')
                    && !bytes[i].is_ascii_whitespace()
                {
                    i += 1;
                }
                Token::Scalar(&text[start..i])
            }
        };
        out.push((start, token));
    }
    out
}

fn unquote(raw: &str) -> String {
    serde_json::from_str(raw).unwrap_or_else(|_| raw.to_string())
}

/// Indented JSON in which a value is written out only when `show` agrees.
/// `show` gets the nearest object key above the value, `None` for a value
/// that has none: such a value cannot be traced to a name. `None` when
/// `text` is not JSON.
pub fn render(text: &str, show: impl Fn(Option<&str>) -> bool) -> Option<String> {
    if !is_valid(text) {
        return None;
    }
    let tokens = tokens(text);
    let mut out = String::with_capacity(text.len() * 2);
    // The key each open container was reached by.
    let mut open: Vec<Option<String>> = Vec::new();
    let mut key: Option<String> = None;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    for (i, (_, token)) in tokens.iter().enumerate() {
        match token {
            Token::Open(c) => {
                out.push(*c);
                open.push(key.clone());
                if !matches!(tokens.get(i + 1), Some((_, Token::Close(_)))) {
                    newline(&mut out, open.len());
                }
            }
            Token::Close(c) => {
                key = open.pop().flatten();
                if !matches!(
                    i.checked_sub(1).and_then(|p| tokens.get(p)),
                    Some((_, Token::Open(_)))
                ) {
                    newline(&mut out, open.len());
                }
                out.push(*c);
            }
            Token::Colon => out.push_str(": "),
            Token::Comma => {
                out.push(',');
                key = open.last().cloned().flatten();
                newline(&mut out, open.len());
            }
            Token::Scalar(raw) => {
                if matches!(tokens.get(i + 1), Some((_, Token::Colon))) {
                    key = Some(unquote(raw));
                    out.push_str(raw);
                } else if *raw == "null" || show(key.as_deref()) {
                    out.push_str(raw);
                } else {
                    out.push('"');
                    out.push_str(MASKED);
                    out.push('"');
                }
            }
        }
    }
    Some(out)
}

/// The members of a JSON object as name and exact value text, in order.
pub fn members(text: &str) -> Option<Vec<(String, &str)>> {
    if !is_valid(text) {
        return None;
    }
    let tokens = tokens(text);
    if !matches!(tokens.first(), Some((_, Token::Open('{')))) {
        return None;
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut name: Option<(String, usize)> = None;
    for (i, (at, token)) in tokens.iter().enumerate() {
        match token {
            Token::Open(_) => depth += 1,
            Token::Close(_) => depth -= 1,
            _ => {}
        }
        let ends = (depth == 1 && *token == Token::Comma) || depth == 0;
        if ends && let Some((name, start)) = name.take() {
            out.push((name, text[start..*at].trim()));
        }
        if depth == 1
            && let Token::Scalar(raw) = token
            && matches!(tokens.get(i + 1), Some((_, Token::Colon)))
            && let Some((start, _)) = tokens.get(i + 2)
        {
            name = Some((unquote(raw), *start));
        }
    }
    Some(out)
}

/// The value of member `name`, exactly as written.
pub fn member<'a>(members: &[(String, &'a str)], name: &str) -> Option<&'a str> {
    members
        .iter()
        .rev()
        .find(|(have, _)| have == name)
        .map(|(_, value)| *value)
}

/// A member's text: a string without its quotes, anything else as written,
/// `None` for null or a missing member.
pub fn member_text(members: &[(String, &str)], name: &str) -> Option<String> {
    member(members, name)
        .filter(|raw| *raw != "null")
        .map(|raw| {
            if raw.starts_with('"') {
                unquote(raw)
            } else {
                raw.to_string()
            }
        })
}

/// The object with members set (`Some`) or removed (`None`). Every other
/// member keeps its text and its place.
pub fn with_members(text: &str, changes: &[(&str, Option<String>)]) -> Option<String> {
    let mut parts: Vec<(String, String)> = members(text)?
        .into_iter()
        .map(|(name, value)| (name, value.to_string()))
        .collect();
    for (name, value) in changes {
        match value {
            None => parts.retain(|(have, _)| have != name),
            Some(value) => match parts.iter_mut().find(|(have, _)| have == name) {
                Some(part) => part.1 = value.clone(),
                None => parts.push((name.to_string(), value.clone())),
            },
        }
    }
    let body: Vec<String> = parts
        .iter()
        .map(|(name, value)| format!("{}:{value}", serde_json::Value::String(name.clone())))
        .collect();
    Some(format!("{{{}}}", body.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_hides_every_value_and_keeps_the_shape() {
        let text =
            r#"{"email":"ann@x.org","n":[1,{"card":"4111"}],"gone":null,"e":{},"a\"b":"x,y:z"}"#;
        let masked = render(text, |_| false).unwrap();
        for secret in ["ann", "4111", "x,y", " 1"] {
            assert!(!masked.contains(secret), "{masked}");
        }
        for kept in ["\"email\"", "\"card\"", "null", "{}", "a\\\"b"] {
            assert!(masked.contains(kept), "{masked}");
        }
        assert!(is_valid(&masked), "{masked}");
    }

    #[test]
    fn a_value_is_judged_by_the_nearest_key_above_it() {
        let text = r#"[{"tags":["a",["b"]],"id":7},"loose"]"#;
        let shown = render(text, |key| key == Some("tags")).unwrap();
        assert!(shown.contains("\"a\"") && shown.contains("\"b\""));
        assert!(!shown.contains('7') && !shown.contains("loose"), "{shown}");
    }

    #[test]
    fn rendering_keeps_every_digit() {
        let text = r#"{"id":123456789012345678901234567890,"r":0.10}"#;
        let shown = render(text, |_| true).unwrap();
        assert!(shown.contains("123456789012345678901234567890") && shown.contains("0.10"));
    }

    #[test]
    fn edits_touch_only_the_named_members() {
        let text = r#"{ "class":"Mail", "args":[123456789012345678901234567890,{"a":","}] ,"retry_count":2,"at":1.5}"#;
        let edited = with_members(
            text,
            &[
                ("retry_count", Some("1".into())),
                ("at", None),
                ("enqueued_at", Some("9".into())),
            ],
        )
        .unwrap();
        assert_eq!(
            edited,
            r#"{"class":"Mail","args":[123456789012345678901234567890,{"a":","}],"retry_count":1,"enqueued_at":9}"#
        );
    }

    #[test]
    fn what_is_not_an_object_is_refused() {
        assert!(members("[1]").is_none());
        assert!(members("{oops").is_none());
        assert!(render("NaN", |_| true).is_none());
        assert_eq!(members("{}").unwrap(), Vec::new());
    }
}
