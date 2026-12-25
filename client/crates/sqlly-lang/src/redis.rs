//! Redis command text: one command per line in `redis-cli` syntax (bare
//! words, `"double"` quotes with backslash escapes, `'single'` quotes), or a
//! JSON array of arguments on a line. Blank lines and lines starting with
//! `#` or `--` are comments. What a command may do is judged elsewhere
//! (`sqlly_intel::query::safety::redis`); this module only reads it.

use std::fmt;

/// One parsed command: its arguments as raw bytes (Redis arguments are
/// binary-safe) and the 1-based line it came from, for error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisCommand {
    pub line: usize,
    pub args: Vec<Vec<u8>>,
}

impl RedisCommand {
    /// The command name, upper-cased (`HGETALL`, `JSON.GET`).
    pub fn name(&self) -> String {
        self.arg_text(0).to_ascii_uppercase()
    }

    /// The first argument upper-cased, which is the subcommand for container
    /// commands (`CONFIG GET` → `GET`); empty when absent.
    pub fn subcommand(&self) -> String {
        self.arg_text(1).to_ascii_uppercase()
    }

    /// Argument `index` as lossy UTF-8 text (empty when absent).
    pub fn arg_text(&self, index: usize) -> String {
        self.args
            .get(index)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .unwrap_or_default()
    }

    /// For SQLly's node-targeting prefix `SQLLY.ON <target> <command …>`:
    /// the target text and the command it wraps (on the same line). `None`
    /// for any other command, and for a prefix with no command after it.
    pub fn on_node(&self) -> Option<(String, RedisCommand)> {
        if self.args.len() < 3 || self.name() != ON_NODE_COMMAND {
            return None;
        }
        Some((
            self.arg_text(1),
            RedisCommand {
                line: self.line,
                args: self.args[2..].to_vec(),
            },
        ))
    }

    /// The name of the command that actually runs: the wrapped command's
    /// for `SQLLY.ON <target> <command …>`, this command's otherwise.
    pub fn effective_name(&self) -> String {
        match self.on_node() {
            Some((_, inner)) => inner.effective_name(),
            None => self.name(),
        }
    }

    /// The command as a single `redis-cli` line, quoting arguments that need
    /// it — the inverse of [`parse_script`] for display and "Copy Command".
    pub fn to_cli_line(&self) -> String {
        self.args
            .iter()
            .map(|arg| quote_argument(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// SQLly's node-targeting prefix: `SQLLY.ON <target> <command …>` runs the
/// command on the cluster nodes `target` names instead of routing it by key
/// slot. The safety gates classify the wrapped command, never the prefix.
pub const ON_NODE_COMMAND: &str = "SQLLY.ON";

/// The keyword targets of [`ON_NODE_COMMAND`] (a target may also be a
/// node's `host:port`, or several targets separated by commas).
pub const ON_NODE_KEYWORDS: [&str; 3] = ["masters", "replicas", "all"];

/// Render one argument the way `redis-cli` would accept it back: bare when
/// it is plain, double-quoted with escapes otherwise.
pub fn quote_argument(arg: &[u8]) -> String {
    let plain = !arg.is_empty()
        && arg.iter().all(|&b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-'
                        | b':'
                        | b'.'
                        | b'/'
                        | b'*'
                        | b'@'
                        | b'+'
                        | b'='
                        | b'~'
                        | b'?'
                        | b'!'
                        | b'%'
                        | b'^'
                        | b'&'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'{'
                        | b'}'
                        | b'|'
                        | b'<'
                        | b'>'
                        | b','
                        | b';'
                )
        });
    if plain {
        return String::from_utf8_lossy(arg).into_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for &b in arg {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            b if b.is_ascii_graphic() || b == b' ' => out.push(b as char),
            b => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('"');
    out
}

/// Why a script could not be parsed. Every variant names the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisParseError {
    /// The script holds no commands (only blanks and comments).
    Empty,
    /// A quoted argument never closed.
    UnterminatedQuote { line: usize },
    /// A closing quote was followed by text instead of whitespace.
    TextAfterQuote { line: usize },
    /// A `\x` escape without two hex digits.
    InvalidEscape { line: usize },
    /// A `[`/`{` line that is not a JSON command.
    InvalidJson { line: usize, message: String },
}

impl fmt::Display for RedisParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RedisParseError::Empty => write!(f, "no command to run (only blank and comment lines)"),
            RedisParseError::UnterminatedQuote { line } => {
                write!(f, "line {line}: unterminated quoted argument")
            }
            RedisParseError::TextAfterQuote { line } => {
                write!(
                    f,
                    "line {line}: a closing quote must be followed by a space"
                )
            }
            RedisParseError::InvalidEscape { line } => {
                write!(f, "line {line}: \\x escapes need two hex digits")
            }
            RedisParseError::InvalidJson { line, message } => {
                write!(f, "line {line}: not a JSON command line — {message}")
            }
        }
    }
}

impl std::error::Error for RedisParseError {}

/// True for a line the script parser skips: blank, `#` comment, `--` comment.
pub fn is_comment_or_blank(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("--")
}

/// Parse a script into commands, one per non-comment line, in order.
pub fn parse_script(text: &str) -> Result<Vec<RedisCommand>, RedisParseError> {
    let mut commands = Vec::new();
    for (index, raw) in text.split('\n').enumerate() {
        let line = index + 1;
        let trimmed = raw.trim_end_matches('\r').trim();
        if is_comment_or_blank(trimmed) {
            continue;
        }
        let args = if trimmed.starts_with('[') || trimmed.starts_with('{') {
            parse_json_line(trimmed, line)?
        } else {
            tokenize_line(trimmed, line)?
        };
        if args.is_empty() {
            continue;
        }
        commands.push(RedisCommand { line, args });
    }
    if commands.is_empty() {
        return Err(RedisParseError::Empty);
    }
    Ok(commands)
}

/// `["SET", "k", "v"]`, or `{"command": "SET", "args": ["k", "v"]}`; numbers
/// and booleans become their text, anything else is refused.
fn parse_json_line(text: &str, line: usize) -> Result<Vec<Vec<u8>>, RedisParseError> {
    let invalid = |message: String| RedisParseError::InvalidJson { line, message };
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
    let items: Vec<serde_json::Value> = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(mut map) => {
            let command = map
                .remove("command")
                .ok_or_else(|| invalid("object form needs a \"command\" string".into()))?;
            let mut items = vec![command];
            match map.remove("args") {
                Some(serde_json::Value::Array(args)) => items.extend(args),
                Some(_) => return Err(invalid("\"args\" must be an array".into())),
                None => {}
            }
            items
        }
        _ => return Err(invalid("expected an array of arguments".into())),
    };
    items
        .into_iter()
        .map(|item| match item {
            serde_json::Value::String(s) => Ok(s.into_bytes()),
            serde_json::Value::Number(n) => Ok(n.to_string().into_bytes()),
            serde_json::Value::Bool(b) => Ok(b.to_string().into_bytes()),
            other => Err(invalid(format!(
                "argument {other} must be a string or number"
            ))),
        })
        .collect()
}

/// `redis-cli` argument splitting (`sdssplitargs`): whitespace separates
/// bare words; `"…"` understands `\n \r \t \b \a \xHH \\ \"`; `'…'` only
/// `\'`; a closing quote must be followed by whitespace or the end.
pub fn tokenize_line(text: &str, line: usize) -> Result<Vec<Vec<u8>>, RedisParseError> {
    Ok(tokenize_line_spans(text, line)?.0)
}

/// Arguments of one command line paired with each argument's byte span.
pub type SpannedArgs = (Vec<Vec<u8>>, Vec<(usize, usize)>);

/// [`tokenize_line`] that also returns each argument's byte span in `text`
/// (quotes included), so a diagnostic can underline the argument.
pub fn tokenize_line_spans(text: &str, line: usize) -> Result<SpannedArgs, RedisParseError> {
    let bytes = text.as_bytes();
    let mut args: Vec<Vec<u8>> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut current: Vec<u8> = Vec::new();
        let mut in_double = false;
        let mut in_single = false;
        loop {
            if in_double {
                let Some(&b) = bytes.get(i) else {
                    return Err(RedisParseError::UnterminatedQuote { line });
                };
                // Byte-wise: the two bytes after `\x` need not be ASCII (a
                // multi-byte character can sit right after the escape), so
                // never slice the `&str` at them.
                if b == b'\\' && bytes.get(i + 1) == Some(&b'x') && i + 3 < bytes.len() {
                    match (hex_digit(bytes[i + 2]), hex_digit(bytes[i + 3])) {
                        (Some(high), Some(low)) => {
                            current.push(high << 4 | low);
                            i += 4;
                        }
                        _ => return Err(RedisParseError::InvalidEscape { line }),
                    }
                } else if b == b'\\' && i + 1 < bytes.len() {
                    let escaped = match bytes[i + 1] {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 0x08,
                        b'a' => 0x07,
                        b'x' => return Err(RedisParseError::InvalidEscape { line }),
                        other => other,
                    };
                    current.push(escaped);
                    i += 2;
                } else if b == b'"' {
                    if i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
                        return Err(RedisParseError::TextAfterQuote { line });
                    }
                    i += 1;
                    break;
                } else {
                    current.push(b);
                    i += 1;
                }
            } else if in_single {
                let Some(&b) = bytes.get(i) else {
                    return Err(RedisParseError::UnterminatedQuote { line });
                };
                if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    current.push(b'\'');
                    i += 2;
                } else if b == b'\'' {
                    if i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
                        return Err(RedisParseError::TextAfterQuote { line });
                    }
                    i += 1;
                    break;
                } else {
                    current.push(b);
                    i += 1;
                }
            } else {
                let Some(&b) = bytes.get(i) else {
                    break;
                };
                match b {
                    b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c => break,
                    b'"' => {
                        in_double = true;
                        i += 1;
                    }
                    b'\'' => {
                        in_single = true;
                        i += 1;
                    }
                    other => {
                        current.push(other);
                        i += 1;
                    }
                }
            }
        }
        args.push(current);
        spans.push((start, i));
    }
    Ok((args, spans))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
