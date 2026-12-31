//! MCP messages over Streamable HTTP: headers, reply parsing and the tool
//! schema rules of protocol revision 2026-07-28.
//!
//! Sources: <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports>,
//! <https://modelcontextprotocol.io/seps/2243-http-standardization>.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::approval::shown_text;

/// Most characters kept of a tool's description.
const MAX_DESCRIPTION: usize = 4_000;
/// Deepest object nesting searched for header parameters.
const MAX_SCHEMA_DEPTH: usize = 16;

/// A tool as a server described it. Name, description and schema are the
/// server's own words: show them, never act on them.
#[derive(Clone, Debug, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server says the tool only reads. A claim, never a reason to skip
    /// a confirmation.
    pub claims_read_only: bool,
    /// Hash of everything the server sent about the tool. The fields above
    /// are cut and cleaned for showing, so they alone would miss a change.
    definition: String,
}

impl McpTool {
    pub fn parse(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?;
        if name.is_empty() || name.len() > 256 || name != shown_text(name) {
            return None;
        }
        let input_schema = v
            .get("inputSchema")
            .filter(|s| s.is_object())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"type": "object"}));
        // A client must not use a tool whose header annotations are invalid.
        header_params(&input_schema).ok()?;
        let description = v.get("description").and_then(Value::as_str).unwrap_or("");
        Some(Self {
            name: name.to_string(),
            description: shown_text(description)
                .chars()
                .take(MAX_DESCRIPTION)
                .collect(),
            input_schema,
            claims_read_only: v
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            definition: definition_hash(v),
        })
    }

    pub(super) fn definition(&self) -> &str {
        &self.definition
    }

    /// Argument names in the schema's order, required ones first.
    pub fn argument_names(&self) -> Vec<String> {
        let required = self.required();
        let mut names = required.clone();
        if let Some(props) = self
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
        {
            names.extend(props.keys().filter(|k| !required.contains(*k)).cloned());
        }
        names
    }

    pub fn required(&self) -> Vec<String> {
        self.input_schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    }

    /// The only text argument a caller has to fill in: the required string,
    /// or the sole string when nothing is required. `None` when it is not
    /// clear which argument a question or statement belongs in.
    pub fn sole_text_argument(&self) -> Option<String> {
        let props = self.input_schema.get("properties")?.as_object()?;
        let is_text = |name: &String| {
            props
                .get(name)
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                == Some("string")
        };
        let required = self.required();
        if !required.is_empty() {
            return match required.as_slice() {
                [only] if is_text(only) => Some(only.clone()),
                _ => None,
            };
        }
        let texts: Vec<&String> = props.keys().filter(|k| is_text(k)).collect();
        match texts.as_slice() {
            [only] => Some((*only).clone()),
            _ => None,
        }
    }

    /// Whether `arguments` can be sent: every required name present and no
    /// name the schema does not have.
    pub fn check_arguments(&self, arguments: &Map<String, Value>) -> Result<(), ArgumentProblem> {
        if let Some(missing) = self
            .required()
            .into_iter()
            .find(|r| arguments.get(r).is_none_or(Value::is_null))
        {
            return Err(ArgumentProblem::Missing(missing));
        }
        let known = self
            .input_schema
            .get("properties")
            .and_then(Value::as_object);
        if let Some(known) = known
            && let Some(extra) = arguments.keys().find(|k| !known.contains_key(*k))
        {
            return Err(ArgumentProblem::Unknown(extra.clone()));
        }
        Ok(())
    }
}

/// `_meta` is left out: it is about the reply, not the tool.
fn definition_hash(tool: &Value) -> String {
    let mut tool = tool.clone();
    if let Some(fields) = tool.as_object_mut() {
        fields.remove("_meta");
    }
    Sha256::digest(tool.to_string().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgumentProblem {
    NotAnObject,
    Missing(String),
    Unknown(String),
}

impl std::fmt::Display for ArgumentProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnObject => f.write_str("arguments must be a JSON object"),
            Self::Missing(name) => write!(f, "argument `{name}` is required"),
            Self::Unknown(name) => write!(f, "the tool has no argument `{name}`"),
        }
    }
}

/// Parses the arguments a user typed. Empty text is an empty object.
pub fn parse_arguments(text: &str) -> Result<Map<String, Value>, ArgumentProblem> {
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str(text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(ArgumentProblem::NotAnObject),
    }
}

/// Path of a schema property and the header its value is copied to.
type HeaderParam = (Vec<String>, String);

/// The parameters a schema wants repeated as `Mcp-Param-*` headers, or
/// `Err` when an annotation breaks the rules.
fn header_params(schema: &Value) -> Result<Vec<HeaderParam>, ()> {
    fn walk(schema: &Value, path: &mut Vec<String>, out: &mut Vec<HeaderParam>) -> Result<(), ()> {
        if path.len() > MAX_SCHEMA_DEPTH {
            return Err(());
        }
        let Some(props) = schema.get("properties").and_then(Value::as_object) else {
            return Ok(());
        };
        for (name, prop) in props {
            path.push(name.clone());
            if let Some(header) = prop.get("x-mcp-header") {
                let header = header.as_str().filter(|h| is_token(h)).ok_or(())?;
                let primitive = matches!(
                    prop.get("type").and_then(Value::as_str),
                    Some("string" | "integer" | "boolean")
                );
                if !primitive || out.iter().any(|(_, h)| h.eq_ignore_ascii_case(header)) {
                    return Err(());
                }
                out.push((path.clone(), header.to_string()));
            }
            walk(prop, path, out)?;
            path.pop();
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(schema, &mut Vec::new(), &mut out)?;
    Ok(out)
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The `Mcp-Param-*` headers for a call.
pub(crate) fn param_headers(
    schema: &Value,
    arguments: &Map<String, Value>,
) -> Vec<(String, String)> {
    let Ok(params) = header_params(schema) else {
        return Vec::new();
    };
    params
        .into_iter()
        .filter_map(|(path, header)| {
            let (first, rest) = path.split_first()?;
            let value = rest
                .iter()
                .try_fold(arguments.get(first)?, |v, key| v.get(key))?;
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            Some((format!("Mcp-Param-{header}"), header_value(&text)))
        })
        .collect()
}

const SENTINEL_START: &str = "=?base64?";
const SENTINEL_END: &str = "?=";

/// A header value as the transport defines it: plain when it is visible
/// ASCII without outer whitespace, else base64 between markers. No value can
/// add a line or another header.
pub(crate) fn header_value(value: &str) -> String {
    let plain = !value.is_empty()
        && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && value.trim() == value
        && !value.starts_with(SENTINEL_START);
    if plain {
        value.to_string()
    } else {
        format!("{SENTINEL_START}{}{SENTINEL_END}", STANDARD.encode(value))
    }
}

/// The JSON-RPC response to request `id` in a reply body that is either
/// JSON or a stream of server-sent events. Notifications and requests from
/// the server are skipped: nothing here answers them.
pub(crate) fn find_response(content_type: &str, body: &str, id: u64) -> Option<Value> {
    if content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
    {
        return sse_messages(body).into_iter().find(|m| is_response(m, id));
    }
    match serde_json::from_str::<Value>(body).ok()? {
        Value::Array(list) => list.into_iter().find(|m| is_response(m, id)),
        one => is_response(&one, id).then_some(one),
    }
}

/// Whether a stream already holds the response to `id`, so a transport can
/// stop reading a stream the server keeps open.
pub fn stream_is_answered(body: &str, id: u64) -> bool {
    (body.ends_with("\n\n") || body.ends_with("\r\n\r\n"))
        && sse_messages(body).iter().any(|m| is_response(m, id))
}

fn is_response(message: &Value, id: u64) -> bool {
    let answers = message.get("result").is_some() || message.get("error").is_some();
    let same = match message.get("id") {
        Some(Value::Number(n)) => n.as_u64() == Some(id),
        Some(Value::String(s)) => *s == id.to_string(),
        // An error about a request the server could not read has no ID.
        Some(Value::Null) | None => message.get("error").is_some(),
        _ => false,
    };
    answers && same
}

fn sse_messages(body: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut data = String::new();
    for line in body.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if !data.is_empty() {
                out.extend(serde_json::from_str(&data).ok());
                data.clear();
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(schema: Value) -> Option<McpTool> {
        McpTool::parse(&json!({"name": "executeSQL", "inputSchema": schema}))
    }

    #[test]
    fn a_stream_reply_skips_notifications_and_server_requests() {
        let body = ": ping\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"sampling/createMessage\"}\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":7,\"result\":{\"ok\":true}}\n\n";
        let found = find_response("text/event-stream; charset=utf-8", body, 7).unwrap();
        assert_eq!(found["result"]["ok"], true);
        assert!(stream_is_answered(body, 7));
        assert!(!stream_is_answered(body, 8));
    }

    #[test]
    fn a_json_reply_must_answer_the_same_request() {
        let body = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
        assert!(find_response("application/json", body, 3).is_some());
        assert!(find_response("application/json", body, 4).is_none());
    }

    #[test]
    fn header_values_cannot_break_out_of_the_header() {
        assert_eq!(header_value("executeSQL"), "executeSQL");
        assert_eq!(header_value("a\r\nX: y"), "=?base64?YQ0KWDogeQ==?=");
        assert_eq!(header_value(" pad"), "=?base64?IHBhZA==?=");
        assert_eq!(header_value("é"), "=?base64?w6k=?=");
        assert!(header_value("=?base64?x?=").starts_with("=?base64?PT9"));
    }

    #[test]
    fn annotated_parameters_become_headers_and_bad_annotations_drop_the_tool() {
        let schema = json!({"type":"object","properties":{
            "region":{"type":"string","x-mcp-header":"Region"},
            "opts":{"type":"object","properties":{"n":{"type":"integer","x-mcp-header":"N"}}}}});
        let args = json!({"region":"eu","opts":{"n":3}});
        let mut headers = param_headers(&schema, args.as_object().unwrap());
        headers.sort();
        assert_eq!(
            headers,
            vec![
                ("Mcp-Param-N".to_string(), "3".to_string()),
                ("Mcp-Param-Region".to_string(), "eu".to_string())
            ]
        );
        assert!(tool(schema).is_some());
        for bad in [
            json!({"properties":{"a":{"type":"string","x-mcp-header":"a b"}}}),
            json!({"properties":{"a":{"type":"object","x-mcp-header":"A"}}}),
            json!({"properties":{"a":{"type":"string","x-mcp-header":"A"},"b":{"type":"string","x-mcp-header":"a"}}}),
        ] {
            assert!(tool(bad.clone()).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_text_argument_is_used_only_when_it_is_unambiguous() {
        let one = tool(
            json!({"properties":{"q":{"type":"string"},"n":{"type":"integer"}},"required":["q"]}),
        );
        assert_eq!(one.unwrap().sole_text_argument().as_deref(), Some("q"));
        let two = tool(json!({"properties":{"a":{"type":"string"},"b":{"type":"string"}}}));
        assert_eq!(two.unwrap().sole_text_argument(), None);
    }

    #[test]
    fn arguments_are_checked_against_the_schema() {
        let tool = tool(json!({"properties":{"q":{"type":"string"}},"required":["q"]})).unwrap();
        let check = |text: &str| tool.check_arguments(&parse_arguments(text).unwrap());
        assert_eq!(check(r#"{"q":"x"}"#), Ok(()));
        assert_eq!(check(""), Err(ArgumentProblem::Missing("q".into())));
        assert_eq!(
            check(r#"{"q":"x","z":1}"#),
            Err(ArgumentProblem::Unknown("z".into()))
        );
        assert_eq!(parse_arguments("[1]"), Err(ArgumentProblem::NotAnObject));
    }

    #[test]
    fn a_change_that_is_not_shown_still_makes_another_tool() {
        let long = "x".repeat(MAX_DESCRIPTION);
        let base = json!({"name": "t", "description": long});
        let parse = |v: &Value| McpTool::parse(v).unwrap();
        let mut meta = base.clone();
        meta["_meta"] = json!({"n": 1});
        assert_eq!(parse(&base), parse(&meta));
        for (field, value) in [
            ("description", json!(format!("{long} and deletes it"))),
            ("description", json!(format!("{long}\u{200b}"))),
            ("annotations", json!({"destructiveHint": true})),
            ("title", json!("Other")),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            assert_ne!(parse(&base), parse(&changed), "{field}");
        }
    }

    #[test]
    fn a_tool_name_with_hidden_characters_is_dropped() {
        assert!(McpTool::parse(&json!({"name": "read\u{202e}etirw"})).is_none());
    }
}
