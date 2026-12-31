//! What a query reaches outside its own cluster, as far as its text tells:
//! files, other clusters and services, and plugins not known to stay inside.
//! A query from a file somebody sent must not contact these unasked. Calls
//! inside a stored function cannot be seen from here.

use super::debug_plan::KNOWN_SAFE_PLUGINS;
use super::lexer::{Token, TokenKind};
use super::tokens::{matching_close, name_at, significant_in, split_commas, unquote_string};

/// Calls that read from somewhere other than the connected cluster.
const OUTSIDE_CALLS: &[&str] = &[
    "cluster",
    "workspace",
    "app",
    "adx",
    "arg",
    "resource",
    "external_table",
];

/// Characters of an address or call that are shown.
const SHOWN: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideContact {
    /// The address, call or plugin, fit to show: without a token in an address.
    pub name: String,
    /// Equal only when the same thing is contacted. It is the whole query where
    /// the text alone does not settle what that is.
    pub id: String,
    /// The argument of a `cluster('…')`, which may be the connected cluster.
    pub cluster: Option<String>,
}

/// Everything `kql` would contact, in order and without repeats.
pub fn outside_contacts(kql: &str) -> Vec<OutsideContact> {
    let tokens = significant_in(kql, 0, kql.len());
    let mut out: Vec<OutsideContact> = Vec::new();
    let mut add = |name: String, id: &str, cluster: Option<String>| {
        let contact = OutsideContact {
            name,
            id: id.to_string(),
            cluster,
        };
        if !out.contains(&contact) {
            out.push(contact);
        }
    };
    for at in 0..tokens.len() {
        if tokens[at].kind == TokenKind::Unknown {
            // Text that cannot be read cannot be judged either.
            add(cut(tokens[at].text(kql)), kql, None);
            continue;
        }
        let Some((name, next)) = name_at(kql, &tokens, at) else {
            continue;
        };
        let word = name.to_ascii_lowercase();
        let called = tokens
            .get(next)
            .is_some_and(|t| t.kind == TokenKind::LParen);
        match word.as_str() {
            "externaldata" | "external_data" => {
                let sources = addresses(kql, &tokens, next);
                if sources.is_empty() {
                    add(word.clone(), kql, None);
                }
                for (shown, id) in sources {
                    add(shown, id.as_deref().unwrap_or(kql), None);
                }
            }
            "evaluate" => {
                if let Some(plugin) = plugin(kql, &tokens, next) {
                    add(plugin, kql, None);
                }
            }
            // Joined into one word only right after a pipe.
            "macro-expand" => add(word.clone(), kql, None),
            "macro" if kql[tokens[at].end..].starts_with("-expand") => {
                add("macro-expand".to_string(), kql, None);
            }
            _ if called && OUTSIDE_CALLS.contains(&word.as_str()) => {
                let close = matching_close(&tokens, next);
                let end = close.map_or(kql.len(), |close| tokens[close].end);
                let call = &kql[tokens[at].start..end];
                let literal = close
                    .filter(|close| *close == next + 2)
                    .and_then(|_| literal(kql, &tokens[next + 1]));
                match literal {
                    Some(value) if word == "cluster" => {
                        add(address(&value), &value, Some(value.clone()));
                    }
                    Some(_) => add(cut(call), call, None),
                    None => add(cut(call), kql, None),
                }
            }
            _ => {}
        }
    }
    out
}

fn literal(kql: &str, token: &Token) -> Option<String> {
    (token.kind == TokenKind::String)
        .then(|| unquote_string(token.text(kql)))
        .flatten()
}

/// The sources of an `externaldata (columns) [sources]` whose columns start at
/// `open`, each with what tells it apart, or `None` when it is not one literal.
fn addresses(kql: &str, tokens: &[Token], open: usize) -> Vec<(String, Option<String>)> {
    let Some(list) = matching_close(tokens, open).map(|close| close + 1) else {
        return Vec::new();
    };
    let Some(end) = tokens
        .get(list)
        .filter(|t| t.kind == TokenKind::LBracket)
        .and_then(|_| matching_close(tokens, list))
    else {
        return Vec::new();
    };
    split_commas(tokens, list + 1, end)
        .into_iter()
        .filter(|(from, to)| from < to)
        .map(|(from, to)| {
            let value = (to - from == 1)
                .then(|| literal(kql, &tokens[from]))
                .flatten();
            match value {
                Some(value) => (address(&value), Some(value)),
                None => (cut(&kql[tokens[from].start..tokens[to - 1].end]), None),
            }
        })
        .collect()
}

/// The plugin after an `evaluate`, past its hints, unless it only computes.
/// The addresses it is given are named with it.
fn plugin(kql: &str, tokens: &[Token], from: usize) -> Option<String> {
    let (name, open) = (from..tokens.len()).find_map(|at| {
        let (name, next) = name_at(kql, tokens, at)?;
        (tokens.get(next)?.kind == TokenKind::LParen).then_some((name, next))
    })?;
    let name = name.to_ascii_lowercase();
    if KNOWN_SAFE_PLUGINS.contains(&name.as_str()) {
        return None;
    }
    let end = matching_close(tokens, open).unwrap_or(tokens.len());
    let within = |tokens: &[Token]| -> Vec<String> {
        tokens
            .iter()
            .filter_map(|t| literal(kql, t))
            .filter(|value| value.contains("://"))
            .map(|value| address(&value))
            .collect()
    };
    let mut named = within(&tokens[open..end]);
    if named.is_empty() {
        // The address may sit in a variable.
        named = within(tokens);
    }
    named.insert(0, name);
    Some(cut(&named.join(" ")))
}

/// An address without what may be a key or token after it.
fn address(value: &str) -> String {
    cut(value.split(['?', ';']).next().unwrap_or_default())
}

/// `text` on one line of bounded length, without characters that could make
/// it read as something else.
fn cut(text: &str) -> String {
    let mut chars = text
        .chars()
        .filter(|c| !matches!(c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut out: String = chars.by_ref().take(SHOWN).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(kql: &str) -> Vec<String> {
        outside_contacts(kql).into_iter().map(|c| c.name).collect()
    }

    #[test]
    fn names_what_a_query_would_contact() {
        for (kql, expected) in [
            (
                "externaldata(x:string)[h@'https://a.example/f.csv?sig=secret', 'https://b.example/g;key'] with (format='csv')",
                &["https://a.example/f.csv", "https://b.example/g"][..],
            ),
            (
                "T | join (cluster('other').database('d').U) on k",
                &["other"],
            ),
            (
                "let f = () { ['cluster']('other').database('d').U }; f()",
                &["other"],
            ),
            (
                "external_table('Sales') | take 1",
                &["external_table('Sales')"],
            ),
            (
                "T | evaluate hint.distribution = per_node ai_embeddings(Text, 'https://m.example/x;impersonate')",
                &["ai_embeddings https://m.example/x"],
            ),
            (
                "let uri = 'https://h.example/v1?key=1'; evaluate http_request(uri)",
                &["http_request https://h.example/v1"],
            ),
            ("T | evaluate python(typeof(*), 'pass')", &["python"]),
            ("macro-expand Group as X (X.T)", &["macro-expand"]),
        ] {
            assert_eq!(names(kql), expected, "{kql}");
        }
    }

    #[test]
    fn a_query_inside_the_cluster_contacts_nothing() {
        for kql in [
            "database('d').T | where cluster == 'x' and app has 'cluster('",
            "T // cluster('other')",
            "T | evaluate bag_unpack(Bag) | summarize count() by resource",
            "print 'externaldata(x:string)[@\"https://a.example\"]'",
            "",
        ] {
            assert!(names(kql).is_empty(), "{kql}");
        }
    }

    #[test]
    fn only_a_plain_literal_is_told_apart_without_the_query() {
        let id = |kql: &str| outside_contacts(kql)[0].id.clone();
        assert_eq!(id("cluster('a').database('d').T"), "a");
        let token = "externaldata(x:string)['https://a.example/f?one']";
        assert_eq!(id(token), "https://a.example/f?one");
        // What these reach depends on more than the call itself.
        for kql in [
            "let c = 'a'; cluster(c).database('d').T",
            "externaldata(x:string)['https://a.example' '.evil.example/f']",
        ] {
            assert_eq!(id(kql), kql);
        }
    }
}
