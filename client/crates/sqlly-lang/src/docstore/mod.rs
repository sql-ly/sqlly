//! Query text for document, wide-column and vector stores
//! ([`DatabaseType::is_document_store`]). None of it is SQL as the rest of
//! this crate reads it, so it is only cut into statements here. What a
//! statement does is judged by the store's client in `sqlly-docstore`.

pub mod mongo;
pub mod schema;

use crate::sqlmodel::DatabaseType;

/// What SQLly itself asks a document store through a query tab's path, so
/// that the explorer works over a relay like everything else. Reads only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogRequest {
    ServerInfo,
    /// Databases, or what is in one.
    Containers {
        parent: Option<String>,
    },
    /// Go on with a read that stopped early. The statement is repeated in
    /// the text, so that whatever looks at the text still sees its names.
    Continue {
        handle: String,
        statement: String,
    },
}

impl CatalogRequest {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text == "SQLLY.SERVERINFO" {
            return Some(Self::ServerInfo);
        }
        if let Some(rest) = text.strip_prefix("SQLLY.CONTINUE ") {
            let mut values = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            let handle = values.next()?.ok()?;
            let statement = rest[values.byte_offset()..].trim().to_string();
            return (!statement.is_empty()).then_some(Self::Continue { handle, statement });
        }
        let parent = text.strip_prefix("SQLLY.CONTAINERS")?.trim();
        if parent.is_empty() {
            return Some(Self::Containers { parent: None });
        }
        serde_json::from_str(parent)
            .ok()
            .map(|parent| Self::Containers {
                parent: Some(parent),
            })
    }

    pub fn text(&self) -> String {
        match self {
            Self::ServerInfo => "SQLLY.SERVERINFO".to_string(),
            Self::Containers { parent: None } => "SQLLY.CONTAINERS".to_string(),
            Self::Containers {
                parent: Some(parent),
            } => format!("SQLLY.CONTAINERS {}", quoted(parent)),
            Self::Continue { handle, statement } => {
                format!("SQLLY.CONTINUE {} {statement}", quoted(handle))
            }
        }
    }
}

/// `text` as a double-quoted JSON string.
pub fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// Documents [`browse_statement`] asks for when it is `short`.
const BROWSE: usize = 50;

/// A statement that reads the documents of `container`, in the store's own
/// words. `short` stops it after the first ones where the language can say so
/// at no cost; without it, every document is there to page through.
///
/// `parent` is the container this one is in, where the store has such a
/// thing: a keyspace, the table of an index, the index of a namespace.
pub fn browse_statement(
    db: DatabaseType,
    parent: Option<&str>,
    container: &str,
    short: bool,
) -> Option<String> {
    let name = quoted(container);
    let cql = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    Some(match (db, parent) {
        (DatabaseType::MongoDb, _) => {
            let limit = if short {
                format!(".limit({BROWSE})")
            } else {
                String::new()
            };
            format!("db.getCollection({name}).find({{}}){limit}")
        }
        (DatabaseType::DynamoDb, Some(table)) => format!(
            "Scan {{\"TableName\":{},\"IndexName\":{name}}}",
            quoted(table)
        ),
        (DatabaseType::DynamoDb, None) => format!("Scan {{\"TableName\":{name}}}"),
        (DatabaseType::Firestore, _) => {
            let limit = if short {
                format!(",\"limit\":{BROWSE}")
            } else {
                String::new()
            };
            format!("{{\"from\":[{{\"collectionId\":{name}}}]{limit}}}")
        }
        (DatabaseType::CosmosDb, _) => {
            format!("-- container: {container}\n-- cross partition\nSELECT * FROM c")
        }
        (DatabaseType::Cassandra, keyspace) => {
            let place = keyspace.map_or_else(String::new, |k| format!("{}.", cql(k)));
            let limit = if short {
                format!(" LIMIT {BROWSE}")
            } else {
                String::new()
            };
            format!("SELECT * FROM {place}{}{limit}", cql(container))
        }
        (DatabaseType::Qdrant, _) => format!("scroll {{\"collection\":{name}}}"),
        (DatabaseType::Pinecone, Some(index)) => format!(
            "records {{\"index\":{},\"namespace\":{name}}}",
            quoted(index)
        ),
        (DatabaseType::Pinecone, None) => format!("records {{\"index\":{name}}}"),
        _ => return None,
    })
}

/// Byte ranges of the statements in `text`, trimmed, in order.
///
/// - MongoDB: shell method calls. A `;` outside brackets ends one, and so
///   does a line break outside brackets, unless the next line goes on with a
///   `.method()`.
/// - DynamoDB (PartiQL), Cassandra (CQL) and Cosmos DB: a `;` ends one.
///   Cosmos DB names the container in comments before the query, so there
///   the comments that lead a statement belong to it.
/// - Every other store: the whole text is one request.
///
/// A mark inside a string, a quoted name or a comment never ends anything.
/// Text that ends inside one of them, or inside a bracket, is kept whole to
/// its end, so that the client refuses it instead of running a part of it.
pub fn statement_spans(db: DatabaseType, text: &str) -> Vec<(usize, usize)> {
    let rules = match db {
        DatabaseType::MongoDb => Rules {
            semicolon: true,
            line_break: true,
            slash_comments: true,
            dash_comments: false,
            leading_comments: false,
            escapes: true,
        },
        DatabaseType::DynamoDb | DatabaseType::Cassandra | DatabaseType::CosmosDb => Rules {
            semicolon: true,
            line_break: false,
            slash_comments: true,
            dash_comments: true,
            leading_comments: db == DatabaseType::CosmosDb,
            // Cosmos DB strings escape with a backslash; the other two double
            // the quote, which reads as two strings side by side.
            escapes: db == DatabaseType::CosmosDb,
        },
        _ => {
            let start = text.len() - text.trim_start().len();
            let end = text.trim_end().len();
            return if start < end {
                vec![(start, end)]
            } else {
                Vec::new()
            };
        }
    };
    split(text, rules)
}

#[derive(Clone, Copy)]
struct Rules {
    semicolon: bool,
    line_break: bool,
    /// `//` and `/* */`.
    slash_comments: bool,
    /// `--`.
    dash_comments: bool,
    /// Comments before a statement are part of it.
    leading_comments: bool,
    /// A backslash escapes the next character of a string.
    escapes: bool,
}

fn split(text: &str, rules: Rules) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut depth = 0usize;
    // First and one past the last byte of code in the open statement.
    let mut open: Option<(usize, usize)> = None;
    // The first comment since the last statement, until code follows it.
    let mut lead: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(end) = comment_end(bytes, i, rules) {
            if rules.leading_comments && open.is_none() {
                lead.get_or_insert(i);
            }
            i = end;
            continue;
        }
        match b {
            b'\'' | b'"' | b'`' => {
                let end = string_end(bytes, i, rules.escapes);
                extend(&mut open, lead.take().unwrap_or(i), end);
                i = end;
                continue;
            }
            b'/' if rules.line_break && regex_may_start(bytes, open, i) => {
                let end = regex_end(bytes, i);
                extend(&mut open, i, end);
                i = end;
                continue;
            }
            b';' if rules.semicolon && depth == 0 => {
                spans.extend(open.take());
                i += 1;
                continue;
            }
            b'\n'
                if rules.line_break
                    && depth == 0
                    && open.is_some()
                    && !continues(bytes, open, i + 1, rules) =>
            {
                spans.extend(open.take());
                i += 1;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            extend(&mut open, lead.take().unwrap_or(i), i + 1);
        }
        i += 1;
    }
    spans.extend(open);
    spans
}

fn extend(open: &mut Option<(usize, usize)>, start: usize, end: usize) {
    match open {
        Some((_, last)) => *last = end,
        None => *open = Some((start, end)),
    }
}

fn comment_end(bytes: &[u8], i: usize, rules: Rules) -> Option<usize> {
    let two = bytes.get(i..i + 2)?;
    let line = (rules.slash_comments && two == b"//") || (rules.dash_comments && two == b"--");
    if line {
        // The line break stays: it may end the statement.
        return Some(
            bytes[i..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |at| i + at),
        );
    }
    if rules.slash_comments && two == b"/*" {
        return Some(
            bytes[i + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .map_or(bytes.len(), |at| i + 2 + at + 2),
        );
    }
    None
}

fn string_end(bytes: &[u8], start: usize, escapes: bool) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// A `/` opens a regular expression where a value is expected.
fn regex_may_start(bytes: &[u8], open: Option<(usize, usize)>, at: usize) -> bool {
    let Some((start, _)) = open else {
        return false;
    };
    bytes[start..at]
        .iter()
        .rev()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| matches!(b, b'(' | b',' | b':' | b'['))
}

fn regex_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut class = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return i + 1,
            b'\n' => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Whether the statement goes on after a line break: the next code is a
/// `.method`, or the line so far ends with a dot.
fn continues(bytes: &[u8], open: Option<(usize, usize)>, from: usize, rules: Rules) -> bool {
    if open.is_some_and(|(_, end)| bytes[end - 1] == b'.') {
        return true;
    }
    let mut i = from;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if let Some(end) = comment_end(bytes, i, rules) {
            i = end;
        } else {
            return bytes[i] == b'.';
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(db: DatabaseType, text: &str) -> Vec<&str> {
        statement_spans(db, text)
            .into_iter()
            .map(|(start, end)| &text[start..end])
            .collect()
    }

    #[test]
    fn mongo_statements_end_at_a_semicolon_or_an_unbracketed_line_break() {
        let text = "use shop; db.a.find({\n  x: 1\n})\n  .sort({y: 1}) // newest\n  .limit(5)\ndb.b.countDocuments()\n\n";
        assert_eq!(
            cut(DatabaseType::MongoDb, text),
            [
                "use shop",
                "db.a.find({\n  x: 1\n})\n  .sort({y: 1}) // newest\n  .limit(5)",
                "db.b.countDocuments()"
            ]
        );
    }

    #[test]
    fn marks_inside_text_never_split() {
        let text = r#"db.a.find({t: "a;\n'b\"; c", r: /[/;]x\/;/i}); /* ; */ db.b.drop()"#;
        assert_eq!(
            cut(DatabaseType::MongoDb, text),
            [
                r#"db.a.find({t: "a;\n'b\"; c", r: /[/;]x\/;/i})"#,
                "db.b.drop()"
            ]
        );
        assert_eq!(
            cut(
                DatabaseType::Cassandra,
                "SELECT * FROM t WHERE a = 'x;''y' -- ;\nLIMIT 1; SELECT 2"
            ),
            [
                "SELECT * FROM t WHERE a = 'x;''y' -- ;\nLIMIT 1",
                "SELECT 2"
            ]
        );
    }

    #[test]
    fn catalog_requests_survive_their_own_text() {
        for request in [
            CatalogRequest::ServerInfo,
            CatalogRequest::Containers { parent: None },
            CatalogRequest::Containers {
                parent: Some("a \"b\"\n".into()),
            },
            CatalogRequest::Continue {
                handle: "h\"1".into(),
                statement: "-- container: a\nSELECT \"x\"".into(),
            },
        ] {
            assert_eq!(CatalogRequest::parse(&request.text()), Some(request));
        }
        for text in [
            "SQLLY.CONTAINERSX",
            "SQLLY.CONTINUE \"h\"",
            "SQLLY.CONTINUE h Scan {}",
            "SQLLY.CONTAINERS x; db.a.drop()",
            "db.a.find()",
        ] {
            assert_eq!(CatalogRequest::parse(text), None, "{text}");
        }
    }

    /// The query names its container in a comment.
    #[test]
    fn comments_before_a_cosmos_query_stay_with_it() {
        let text = "\n-- container: a\n-- cross partition\nSELECT 1; /* b */ -- container: b\nSELECT 2 -- end\n; -- nothing\n";
        assert_eq!(
            cut(DatabaseType::CosmosDb, text),
            [
                "-- container: a\n-- cross partition\nSELECT 1",
                "/* b */ -- container: b\nSELECT 2"
            ]
        );
        assert_eq!(cut(DatabaseType::Cassandra, "-- a\nSELECT 1"), ["SELECT 1"]);
    }

    #[test]
    fn a_container_name_cannot_end_the_browse_statement() {
        let of = |db, parent, name, short| browse_statement(db, parent, name, short).unwrap();
        assert_eq!(
            of(DatabaseType::MongoDb, Some("shop"), "a\").drop()", true),
            r#"db.getCollection("a\").drop()").find({}).limit(50)"#
        );
        assert_eq!(
            of(DatabaseType::Cassandra, Some("k"), "a\"b", true),
            r#"SELECT * FROM "k"."a""b" LIMIT 50"#
        );
        assert_eq!(
            of(DatabaseType::Cassandra, None, "a", false),
            r#"SELECT * FROM "a""#
        );
        for (db, parent, json) in [
            (DatabaseType::DynamoDb, Some("t"), true),
            (DatabaseType::DynamoDb, None, true),
            (DatabaseType::Firestore, None, true),
            (DatabaseType::Qdrant, None, true),
            (DatabaseType::Pinecone, Some("i"), true),
            (DatabaseType::CosmosDb, None, false),
        ] {
            let text = of(db, parent, "a\"}", true);
            if json {
                let body = &text[text.find('{').unwrap()..];
                assert!(
                    serde_json::from_str::<serde_json::Value>(body).is_ok(),
                    "{text}"
                );
            }
        }
        assert_eq!(
            browse_statement(DatabaseType::Postgres, None, "a", true),
            None
        );
    }

    /// Half of a broken statement must never run as a statement of its own.
    #[test]
    fn unfinished_text_stays_whole() {
        let text = "db.a.find({x: 1\ndb.b.drop();";
        assert_eq!(cut(DatabaseType::MongoDb, text), [text]);
        let text = "db.a.find('x\n; db.b.drop()";
        assert_eq!(cut(DatabaseType::MongoDb, text), [text]);
    }

    #[test]
    fn other_stores_take_one_request() {
        assert_eq!(
            cut(DatabaseType::Qdrant, "\n {\"a\": \";\"};\n x \n"),
            ["{\"a\": \";\"};\n x"]
        );
        for db in [DatabaseType::MongoDb, DatabaseType::Pinecone] {
            assert!(statement_spans(db, " \n ").is_empty());
        }
        assert!(statement_spans(DatabaseType::MongoDb, "; // only a comment").is_empty());
        assert_eq!(
            cut(DatabaseType::MongoDb, "db.é.find()\r\n"),
            ["db.é.find()"]
        );
    }
}
