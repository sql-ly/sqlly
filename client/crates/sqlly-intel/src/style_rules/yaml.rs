//! Reads YAML into a small tree that remembers line numbers, so a mistake in
//! a style file is reported where it is. Aliases are refused: they can make
//! a small file expand without limit, and a style file has no use for them.

use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

use super::config::{StyleError, StyleProblem};

pub(super) const MAX_BYTES: usize = 256 * 1024;
const MAX_DEPTH: usize = 16;

#[derive(Debug)]
pub(super) struct Node {
    pub line: usize,
    pub value: Value,
}

#[derive(Debug)]
pub(super) enum Value {
    Scalar { text: String, plain: bool },
    List(Vec<Node>),
    Map(Vec<Entry>),
}

#[derive(Debug)]
pub(super) struct Entry {
    pub key: String,
    pub line: usize,
    pub node: Node,
}

enum Open {
    List(usize, Vec<Node>),
    Map(usize, Vec<Entry>, Option<(String, usize)>),
}

fn problem(line: usize, problem: StyleProblem) -> StyleError {
    StyleError {
        line: Some(line),
        problem,
    }
}

/// `None` for a file with nothing in it.
pub(super) fn parse(text: &str) -> Result<Option<Node>, StyleError> {
    if text.len() > MAX_BYTES {
        return Err(StyleError {
            line: None,
            problem: StyleProblem::TooLarge,
        });
    }
    let mut parser = Parser::new_from_str(text);
    let mut stack: Vec<Open> = Vec::new();
    let mut root = None;
    let mut documents = 0;
    loop {
        let (event, mark) = parser.next_token().map_err(|e| {
            problem(
                e.marker().line(),
                StyleProblem::NotYaml(e.info().to_string()),
            )
        })?;
        let line = mark.line();
        let done = match event {
            Event::StreamEnd => return Ok(root),
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(problem(line, StyleProblem::SeveralDocuments));
                }
                None
            }
            Event::Alias(_) => return Err(problem(line, StyleProblem::Alias)),
            Event::Scalar(text, style, _, _) => Some(Node {
                line,
                value: Value::Scalar {
                    text,
                    plain: style == TScalarStyle::Plain,
                },
            }),
            Event::SequenceStart(..) => {
                stack.push(Open::List(line, Vec::new()));
                None
            }
            Event::MappingStart(..) => {
                stack.push(Open::Map(line, Vec::new(), None));
                None
            }
            Event::SequenceEnd | Event::MappingEnd => match stack.pop() {
                Some(Open::List(line, items)) => Some(Node {
                    line,
                    value: Value::List(items),
                }),
                Some(Open::Map(line, entries, _)) => Some(Node {
                    line,
                    value: Value::Map(entries),
                }),
                None => None,
            },
            Event::Nothing | Event::StreamStart | Event::DocumentEnd => None,
        };
        if stack.len() > MAX_DEPTH {
            return Err(problem(line, StyleProblem::TooDeep));
        }
        let Some(node) = done else {
            continue;
        };
        match stack.last_mut() {
            None => root = Some(node),
            Some(Open::List(_, items)) => items.push(node),
            Some(Open::Map(_, entries, key)) => match key.take() {
                Some((name, line)) => entries.push(Entry {
                    key: name,
                    line,
                    node,
                }),
                None => {
                    let Value::Scalar { text, .. } = node.value else {
                        return Err(problem(
                            node.line,
                            StyleProblem::NotYaml("a key must be a word".into()),
                        ));
                    };
                    if entries.iter().any(|e| e.key == text) {
                        return Err(problem(node.line, StyleProblem::Duplicate { key: text }));
                    }
                    *key = Some((text, node.line));
                }
            },
        }
    }
}

impl Node {
    pub fn is_empty(&self) -> bool {
        match &self.value {
            Value::Scalar { text, plain } => *plain && (text.is_empty() || text == "~"),
            Value::List(items) => items.is_empty(),
            Value::Map(entries) => entries.is_empty(),
        }
    }

    /// The value as JSON, with YAML's own reading of plain words.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::Value as Json;
        match &self.value {
            Value::Scalar { text, plain: false } => Json::String(text.clone()),
            Value::Scalar { text, plain: true } => match text.as_str() {
                "true" => Json::Bool(true),
                "false" => Json::Bool(false),
                "" | "~" | "null" => Json::Null,
                other => match other.parse::<i64>() {
                    Ok(number) => Json::from(number),
                    Err(_) => Json::String(other.to_string()),
                },
            },
            Value::List(items) => Json::Array(items.iter().map(Node::to_json).collect()),
            Value::Map(entries) => Json::Object(
                entries
                    .iter()
                    .map(|e| (e.key.clone(), e.node.to_json()))
                    .collect(),
            ),
        }
    }
}
