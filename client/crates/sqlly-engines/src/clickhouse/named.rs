//! Typed named parameters for the ClickHouse driver: the `{name:Type}`
//! placeholders ClickHouse substitutes server-side, with the values sent as
//! `param_<name>` URL parameters — per-query data, not server settings.
//!
//! This is a separate mechanism from the `?` placeholder path
//! ([`super::bind_params`]) and does not touch it: `?` splices ClickHouse
//! literals into the SQL text client-side (strings quoted, `NULL` spelled
//! out), while `{name:Type}` leaves the SQL text alone and lets the server
//! parse each value against the declared type. The two scanners share the
//! same ClickHouse lexical skipper (quotes with `\` and doubled closers,
//! `$tag$…$tag$` heredocs, `--` and `# ` / `#!` comments, and nested
//! `/* /* */ */` block comments) so they agree on every character of SQL.
//!
//! Non-parameter braces such as ClickHouse `Map` literals (`{'a': 1}` or
//! `{1: 2}`) are left untouched instead of causing errors, repeated
//! `{x:UInt64}` placeholders are allowed (and checked for type agreement),
//! and [`encode_named_params_envelope`] / [`decode_named_params_envelope`]
//! let callers transport typed named parameter bindings alongside SQL text
//! through `sqlly-cli engine` and `sqlly-bridge` without modifying driver
//! trait signatures.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sqlly_core::{SqlParam, StudioError, StudioResult};

use super::format::{base_name, is_nullable};

/// Prefix of the comment envelope carrying serialized ClickHouse named
/// parameters into [`super::execute_on_client`].
pub const NAMED_PARAMS_PREFIX: &str = "/* sqlly:ch_params ";

/// One named parameter value (`(name, value)`).
pub type NamedParamValue = (String, SqlParam);

/// One `{name:Type}` placeholder found in a SQL text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedParam {
    /// The placeholder name, validated as a ClickHouse identifier.
    pub name: String,
    /// The declared type text, e.g. `UInt8`, `Nullable(String)`,
    /// `DateTime64(3, 'UTC')`, `Enum8('a}b' = 1)`.
    pub type_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct WireNamedParam {
    name: String,
    #[serde(flatten)]
    value: WireParamValue,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum WireParamValue {
    Null,
    Bool(bool),
    I64(i64),
    F64(WireF64),
    String(String),
    Bytes(String),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum WireF64 {
    Finite(f64),
    NonFinite(String),
}

impl WireParamValue {
    fn from_sql_param(param: &SqlParam) -> Self {
        match param {
            SqlParam::Null => Self::Null,
            SqlParam::Bool(b) => Self::Bool(*b),
            SqlParam::I64(n) => Self::I64(*n),
            SqlParam::F64(f) => {
                if f.is_nan() {
                    Self::F64(WireF64::NonFinite("nan".to_string()))
                } else if f.is_infinite() {
                    Self::F64(WireF64::NonFinite(
                        if *f > 0.0 { "inf" } else { "-inf" }.to_string(),
                    ))
                } else {
                    Self::F64(WireF64::Finite(*f))
                }
            }
            SqlParam::String(s) => Self::String(s.clone()),
            SqlParam::Bytes(bytes) => {
                Self::Bytes(base64::engine::general_purpose::STANDARD.encode(bytes))
            }
        }
    }

    fn into_sql_param(self) -> StudioResult<SqlParam> {
        Ok(match self {
            Self::Null => SqlParam::Null,
            Self::Bool(b) => SqlParam::Bool(b),
            Self::I64(n) => SqlParam::I64(n),
            Self::F64(WireF64::Finite(f)) => SqlParam::F64(f),
            Self::F64(WireF64::NonFinite(tag)) => match tag.as_str() {
                "nan" | "NaN" => SqlParam::F64(f64::NAN),
                "inf" | "+inf" | "Infinity" => SqlParam::F64(f64::INFINITY),
                "-inf" | "-Infinity" => SqlParam::F64(f64::NEG_INFINITY),
                other => {
                    let parsed = other.parse::<f64>().map_err(|_| {
                        StudioError::InvalidInput(format!(
                            "invalid float '{other}' in named parameter envelope"
                        ))
                    })?;
                    SqlParam::F64(parsed)
                }
            },
            Self::String(s) => SqlParam::String(s),
            Self::Bytes(encoded) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|e| {
                        StudioError::InvalidInput(format!(
                            "invalid base64 bytes in named parameter envelope: {e}"
                        ))
                    })?;
                SqlParam::Bytes(decoded)
            }
        })
    }
}

/// Encode `params` into a leading `/* sqlly:ch_params <json> */` comment
/// ahead of `sql`. Forward slashes inside the JSON payload are escaped as
/// `\/` so neither `/*` nor `*/` can ever appear inside a string value and
/// confuse ClickHouse's nested block-comment scanner.
pub fn encode_named_params_envelope(params: &[NamedParamValue], sql: &str) -> String {
    if params.is_empty() {
        return sql.to_string();
    }
    let wire: Vec<WireNamedParam> = params
        .iter()
        .map(|(name, value)| WireNamedParam {
            name: name.clone(),
            value: WireParamValue::from_sql_param(value),
        })
        .collect();
    let json = serde_json::to_string(&wire)
        .expect("WireNamedParam serialization is infallible")
        .replace('/', "\\u002f");
    format!("{NAMED_PARAMS_PREFIX}{json} */ {sql}")
}

/// Decode an optional leading `/* sqlly:ch_params <json> */` comment from
/// `sql`, returning `(params, clean_sql)`. When `sql` does not start with
/// [`NAMED_PARAMS_PREFIX`], returns `(Vec::new(), sql)`.
pub fn decode_named_params_envelope(
    sql: &str,
) -> Result<(Vec<NamedParamValue>, &str), StudioError> {
    let Some(after_prefix) = sql.strip_prefix(NAMED_PARAMS_PREFIX) else {
        return Ok((Vec::new(), sql));
    };
    let Some(close_idx) = find_envelope_close(after_prefix) else {
        return Err(StudioError::InvalidInput(
            "unterminated /* sqlly:ch_params ... */ envelope".into(),
        ));
    };
    let json_text = after_prefix[..close_idx].trim();
    let wire: Vec<WireNamedParam> = serde_json::from_str(json_text).map_err(|e| {
        StudioError::InvalidInput(format!("invalid /* sqlly:ch_params ... */ JSON: {e}"))
    })?;
    let mut out = Vec::with_capacity(wire.len());
    for item in wire {
        out.push((item.name, item.value.into_sql_param()?));
    }
    let remainder = &after_prefix[close_idx + 2..];
    let clean_sql = remainder.strip_prefix(' ').unwrap_or(remainder);
    Ok((out, clean_sql))
}

/// Locate the closing `*/` of the JSON comment envelope while skipping `*/`
/// inside JSON string literals.
fn find_envelope_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
        } else {
            if b == b'"' {
                in_string = true;
                i += 1;
                continue;
            }
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                return Some(i);
            }
            i += 1;
        }
    }
    None
}

/// A placeholder name is a plain unquoted ClickHouse identifier: ASCII letter
/// or `_`, followed by ASCII letters, digits or `_`.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// If `bytes[pos..]` starts a ClickHouse non-code token (single/double/backtick
/// quote, `$tag$…$tag$` heredoc when `!in_word`, `--` comment, `# ` / `#!`
/// comment, or nested `/* … */` block comment), return the byte index right
/// after it.
pub(crate) fn skip_clickhouse_non_code(bytes: &[u8], pos: usize, in_word: bool) -> Option<usize> {
    let b = *bytes.get(pos)?;
    match b {
        b'\'' | b'"' | b'`' => Some(skip_quoted(bytes, pos + 1, b)),
        b'-' if bytes.get(pos + 1) == Some(&b'-') => Some(skip_line_bytes(bytes, pos + 2)),
        b'#' if matches!(bytes.get(pos + 1), Some(b' ' | b'!')) => {
            Some(skip_line_bytes(bytes, pos + 2))
        }
        b'/' if bytes.get(pos + 1) == Some(&b'*') => {
            Some(skip_nested_block_comment(bytes, pos + 2))
        }
        b'$' if !in_word => skip_heredoc(bytes, pos),
        _ => None,
    }
}

fn skip_quoted(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_line_bytes(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_nested_block_comment(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
            continue;
        }
        i += 1;
    }
    bytes.len()
}

/// ClickHouse heredoc: `$tag$...$tag$` where `tag` is `[A-Za-z0-9_]*`
/// (possibly empty `$$...$$`) and a matching closing `$tag$` exists.
fn skip_heredoc(bytes: &[u8], pos: usize) -> Option<usize> {
    let tag_len = bytes[pos + 1..]
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
        .count();
    let close = pos + 1 + tag_len;
    if bytes.get(close) != Some(&b'$') {
        return None;
    }
    let tag = &bytes[pos..=close];
    let body = close + 1;
    if body + tag.len() > bytes.len() {
        return None;
    }
    let rel = bytes[body..].windows(tag.len()).position(|w| w == tag)?;
    Some(body + rel + tag.len())
}

/// Find every `{ident:Type}` placeholder in `sql`, in first-seen order,
/// skipping quotes, `$tag$…$tag$` heredocs, `--` and `# ` / `#!` line
/// comments, and nested `/* */` block comments.
///
/// Non-matching `{…}` constructs (such as ClickHouse Map literals
/// `{'a': 1}` or `{1: 2}`) are ignored. Repeated `{x:UInt64}` placeholders
/// are deduplicated when their declared types agree and rejected when two
/// occurrences declare conflicting types (`{x:UInt64}` vs `{x:String}`).
pub fn named_placeholders(sql: &str) -> StudioResult<Vec<NamedParam>> {
    let bytes = sql.as_bytes();
    let mut found: Vec<NamedParam> = Vec::new();
    let mut seen_types: HashMap<String, String> = HashMap::new();
    let mut pos = 0usize;
    let mut in_word = false;

    while pos < bytes.len() {
        if let Some(next_pos) = skip_clickhouse_non_code(bytes, pos, in_word) {
            pos = next_pos;
            in_word = false;
            continue;
        }
        let b = bytes[pos];
        if b == b'{'
            && let Some((param, next_pos)) = try_scan_placeholder(sql, pos)
        {
            let canonical = canonical_type(&param.type_name);
            match seen_types.get(&param.name) {
                Some(existing) if existing != &canonical => {
                    return Err(StudioError::QueryExecution(format!(
                        "named parameter '{}' is declared with conflicting types ({} vs {})",
                        param.name, existing, param.type_name
                    )));
                }
                Some(_) => {}
                None => {
                    seen_types.insert(param.name.clone(), canonical);
                    found.push(param);
                }
            }
            pos = next_pos;
            in_word = false;
            continue;
        }
        in_word = is_word_byte(b);
        pos += 1;
    }
    Ok(found)
}

/// Speculatively match `{` + optional whitespace + `ident` + optional
/// whitespace + `:` + optional whitespace + `Type` + optional whitespace + `}`.
/// Returns `None` if `sql[brace_pos..]` is not a valid `{ident:Type}`
/// placeholder (leaving Map literals and other braces untouched).
fn try_scan_placeholder(sql: &str, brace_pos: usize) -> Option<(NamedParam, usize)> {
    let bytes = sql.as_bytes();
    let mut i = brace_pos + 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    match bytes.get(i) {
        Some(c) if c.is_ascii_alphabetic() || *c == b'_' => i += 1,
        _ => return None,
    }
    while let Some(c) = bytes.get(i) {
        if c.is_ascii_alphanumeric() || *c == b'_' {
            i += 1;
        } else {
            break;
        }
    }
    let name = &sql[name_start..i];
    if !valid_name(name) {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    // ClickHouse type names always begin with an ASCII letter.
    let type_start = i;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut paren_depth = 0usize;
    let mut in_quote = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote {
            if b == b'\\' {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += 2;
                continue;
            }
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if paren_depth == 0 {
            if b == b'}' {
                let type_name = sql[type_start..i].trim();
                if type_name.is_empty() {
                    return None;
                }
                return Some((
                    NamedParam {
                        name: name.to_string(),
                        type_name: type_name.to_string(),
                    },
                    i + 1,
                ));
            }
            if b == b'(' {
                paren_depth = 1;
                i += 1;
                continue;
            }
            if b.is_ascii_alphanumeric() || b == b'_' || b == b' ' || b == b'\t' {
                i += 1;
                continue;
            }
            return None;
        } else {
            match b {
                b'\'' => in_quote = true,
                b'(' => paren_depth += 1,
                b')' => paren_depth -= 1,
                _ => {}
            }
            i += 1;
        }
    }
    None
}

/// Normalize whitespace outside single-quoted literals inside a type name so
/// `{d:DateTime64(3, 'UTC')}` and `{d:DateTime64(3,'UTC')}` are recognized as
/// the same declared type while `{x:UInt64}` vs `{x:String}` still conflict.
fn canonical_type(type_name: &str) -> String {
    let mut out = String::with_capacity(type_name.len());
    let mut chars = type_name.trim().chars().peekable();
    let mut in_quote = false;
    let mut pending_space = false;
    while let Some(ch) = chars.next() {
        if in_quote {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().unwrap());
                } else {
                    in_quote = false;
                }
            }
            continue;
        }
        if ch.is_ascii_whitespace() {
            pending_space = true;
            continue;
        }
        if matches!(ch, '(' | ')' | ',' | '=') {
            pending_space = false;
            out.push(ch);
            while chars.peek().is_some_and(char::is_ascii_whitespace) {
                chars.next();
            }
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        if ch == '\'' {
            in_quote = true;
        }
        out.push(ch);
    }
    out
}

/// The unique placeholder names a SQL text uses, in first-seen order.
pub fn placeholder_names(sql: &str) -> StudioResult<Vec<String>> {
    Ok(named_placeholders(sql)?
        .into_iter()
        .map(|p| p.name)
        .collect())
}

fn is_raw_structured_type(base: &str) -> bool {
    matches!(
        base,
        "Array" | "Tuple" | "Map" | "Nested" | "JSON" | "Object" | "Variant" | "Dynamic"
    )
}

fn is_integer_type(base: &str) -> bool {
    matches!(
        base,
        "UInt8"
            | "UInt16"
            | "UInt32"
            | "UInt64"
            | "UInt128"
            | "UInt256"
            | "Int8"
            | "Int16"
            | "Int32"
            | "Int64"
            | "Int128"
            | "Int256"
    )
}

/// Encode one value for one declared type, as ClickHouse's HTTP `param_<name>`
/// reader expects.
///
/// - `NULL` rides as `\N` and is rejected for non-`Nullable` types.
/// - `Array(…)` / `Tuple(…)` / `Map(…)` / `JSON` / `Object('json')` values
///   keep their raw literal/JSON escaping untouched (`['it\'s']` is never
///   corrupted into `['it\\'s']`).
/// - Integer types (`Int8`..`Int256`, `UInt8`..`UInt256`) range-check both
///   `I64` and `String` inputs (rejecting negative numbers for `UInt128` /
///   `UInt256` and out-of-range numeric strings).
/// - `Bytes` encode cleanly as UTF-8 when valid or `\xHH` escapes for
///   `String` / `FixedString`.
pub fn encode_named_param(declared_type: &str, value: &SqlParam) -> StudioResult<String> {
    let base = base_name(declared_type);
    if matches!(value, SqlParam::Null) {
        if is_nullable(declared_type) {
            return Ok("\\N".to_string());
        }
        return Err(StudioError::QueryExecution(format!(
            "NULL is not valid for non-Nullable type {declared_type}"
        )));
    }

    if is_raw_structured_type(base) {
        return match value {
            SqlParam::String(s) => Ok(s.clone()),
            SqlParam::Bytes(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(|_| {
                    StudioError::QueryExecution(format!(
                        "a {declared_type} parameter must be valid UTF-8"
                    ))
                })?;
                Ok(s.to_string())
            }
            SqlParam::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
            SqlParam::I64(n) => Ok(n.to_string()),
            SqlParam::F64(f) => Ok(encode_float(base, *f)),
            SqlParam::Null => unreachable!(),
        };
    }

    let text = match value {
        SqlParam::Null => unreachable!(),
        SqlParam::Bool(b) => {
            if is_integer_type(base) {
                if *b { "1" } else { "0" }.to_string()
            } else {
                if *b { "true" } else { "false" }.to_string()
            }
        }
        SqlParam::I64(n) => checked_integer(base, *n)?,
        SqlParam::F64(f) => encode_float(base, *f),
        SqlParam::String(s) => text_for(base, s)?,
        SqlParam::Bytes(bytes) => {
            if matches!(base, "String" | "FixedString") {
                return Ok(escape_raw_bytes(bytes));
            }
            let s = std::str::from_utf8(bytes).map_err(|_| {
                StudioError::QueryExecution(format!(
                    "a {declared_type} parameter must be valid UTF-8"
                ))
            })?;
            text_for(base, s)?
        }
    };
    Ok(escape_escaped_text(&text))
}

fn encode_float(base: &str, f: f64) -> String {
    if f.is_nan() {
        "nan".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "inf" } else { "-inf" }.to_string()
    } else if base == "Float32" {
        format!("{}", f as f32)
    } else {
        format!("{f:?}")
    }
}

fn text_for(base: &str, value: &str) -> StudioResult<String> {
    if is_integer_type(base) {
        return checked_integer_str(base, value);
    }
    Ok(value.to_string())
}

fn checked_integer(base: &str, n: i64) -> StudioResult<String> {
    let fits = match base {
        "UInt8" => (0..=255).contains(&n),
        "UInt16" => (0..=65_535).contains(&n),
        "UInt32" => (0..=4_294_967_295).contains(&n),
        "UInt64" | "UInt128" | "UInt256" => n >= 0,
        "Int8" => (-128..=127).contains(&n),
        "Int16" => (-32_768..=32_767).contains(&n),
        "Int32" => (-2_147_483_648..=2_147_483_647).contains(&n),
        _ => true,
    };
    if fits {
        Ok(n.to_string())
    } else {
        Err(StudioError::QueryExecution(format!(
            "value {n} does not fit {base}"
        )))
    }
}

fn checked_integer_str(base: &str, raw: &str) -> StudioResult<String> {
    let trimmed = raw.trim();
    let invalid = || {
        StudioError::QueryExecution(format!(
            "value '{raw}' is not a valid in-range {base} integer"
        ))
    };
    match base {
        "UInt8" => trimmed
            .parse::<u8>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "UInt16" => trimmed
            .parse::<u16>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "UInt32" => trimmed
            .parse::<u32>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "UInt64" => trimmed
            .parse::<u64>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "UInt128" => trimmed
            .parse::<u128>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "UInt256" => parse_u256_decimal(trimmed).ok_or_else(invalid),
        "Int8" => trimmed
            .parse::<i8>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "Int16" => trimmed
            .parse::<i16>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "Int32" => trimmed
            .parse::<i32>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "Int64" => trimmed
            .parse::<i64>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "Int128" => trimmed
            .parse::<i128>()
            .map(|n| n.to_string())
            .map_err(|_| invalid()),
        "Int256" => parse_i256_decimal(trimmed).ok_or_else(invalid),
        _ => Ok(trimmed.to_string()),
    }
}

/// Multiply a 256-bit unsigned integer `(hi, lo)` by 10 and add `digit` (0..=9),
/// returning `None` on overflow past `2^256 - 1`.
fn u256_mul10_add((hi, lo): (u128, u128), digit: u8) -> Option<(u128, u128)> {
    let lo_low = (lo & 0xFFFF_FFFF_FFFF_FFFF) * 10 + u128::from(digit);
    let lo_high = (lo >> 64) * 10 + (lo_low >> 64);
    let new_lo = (lo_low & 0xFFFF_FFFF_FFFF_FFFF) | ((lo_high & 0xFFFF_FFFF_FFFF_FFFF) << 64);
    let carry = lo_high >> 64;
    let new_hi = hi.checked_mul(10)?.checked_add(carry)?;
    Some((new_hi, new_lo))
}

fn parse_u256_limbs(digits: &str) -> Option<(u128, u128)> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut acc = (0u128, 0u128);
    for b in digits.bytes() {
        acc = u256_mul10_add(acc, b - b'0')?;
    }
    Some(acc)
}

fn parse_u256_decimal(s: &str) -> Option<String> {
    let digits = s.strip_prefix('+').unwrap_or(s);
    let (hi, lo) = parse_u256_limbs(digits)?;
    if hi == 0 {
        Some(lo.to_string())
    } else {
        Some(digits.trim_start_matches('0').to_string())
    }
}

fn parse_i256_decimal(s: &str) -> Option<String> {
    let (negative, digits) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };
    let (hi, lo) = parse_u256_limbs(digits)?;
    let sign_bit = 1u128 << 127;
    if negative {
        // Magnitude up to 2^255 (`hi == sign_bit && lo == 0`).
        if hi > sign_bit || (hi == sign_bit && lo > 0) {
            return None;
        }
        if hi == 0 && lo == 0 {
            return Some("0".to_string());
        }
        Some(format!("-{}", digits.trim_start_matches('0')))
    } else {
        // Magnitude up to 2^255 - 1 (`hi < sign_bit`).
        if hi >= sign_bit {
            return None;
        }
        if hi == 0 {
            Some(lo.to_string())
        } else {
            Some(digits.trim_start_matches('0').to_string())
        }
    }
}

fn escape_escaped_text(value: &str) -> String {
    if !value
        .chars()
        .any(|c| matches!(c, '\\' | '\t' | '\n' | '\r' | '\0'))
    {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out
}

fn escape_raw_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\0' => out.push_str("\\0"),
            0x20..=0x7E => out.push(char::from(b)),
            other => out.push_str(&format!("\\x{other:02X}")),
        }
    }
    out
}

/// Check a value list against the names a whole script uses, both directions.
pub fn validate_named_values(script: &str, values: &[NamedParamValue]) -> StudioResult<()> {
    let used = named_placeholders(script)?;
    for (name, _) in values {
        if !valid_name(name) {
            return Err(StudioError::QueryExecution(format!(
                "'{name}' is not a valid parameter name (plain identifier expected)"
            )));
        }
    }
    let given: HashSet<&str> = values.iter().map(|(name, _)| name.as_str()).collect();
    for placeholder in &used {
        if !given.contains(placeholder.name.as_str()) {
            return Err(StudioError::QueryExecution(format!(
                "no value for named parameter '{}' of type {}",
                placeholder.name, placeholder.type_name
            )));
        }
    }
    for (name, _) in values {
        if !used.iter().any(|p| &p.name == name) {
            return Err(StudioError::QueryExecution(format!(
                "named parameter '{name}' has a value but the SQL uses no {{{name}:Type}} placeholder"
            )));
        }
    }
    Ok(())
}

/// Build deduplicated `param_<name>` URL parameters for one statement.
pub fn named_url_params(
    sql: &str,
    values: &[NamedParamValue],
) -> StudioResult<Vec<(String, String)>> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let mut params = Vec::new();
    let mut emitted: HashSet<String> = HashSet::new();
    for placeholder in named_placeholders(sql)? {
        if !emitted.insert(placeholder.name.clone()) {
            continue;
        }
        let Some((_, value)) = values.iter().find(|(name, _)| name == &placeholder.name) else {
            return Err(StudioError::QueryExecution(format!(
                "no value for named parameter '{}' of type {}",
                placeholder.name, placeholder.type_name
            )));
        };
        let encoded = encode_named_param(&placeholder.type_name, value)?;
        params.push((format!("param_{}", placeholder.name), encoded));
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(sql: &str) -> Vec<(String, String)> {
        named_placeholders(sql)
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.type_name))
            .collect()
    }

    #[test]
    fn placeholders_are_found_with_optional_whitespace_and_complex_types() {
        assert_eq!(
            find("SELECT {v:UInt8} + 1 AS a, { s : String } AS s"),
            vec![
                ("v".to_string(), "UInt8".to_string()),
                ("s".to_string(), "String".to_string()),
            ]
        );
        assert_eq!(
            find(
                "WHERE d > {d:DateTime64(3, 'UTC')} AND x IN {xs:Array(UInt8)} AND e = {e:Enum8('a}b' = 1, 'c' = 2)}"
            ),
            vec![
                ("d".to_string(), "DateTime64(3, 'UTC')".to_string()),
                ("xs".to_string(), "Array(UInt8)".to_string()),
                ("e".to_string(), "Enum8('a}b' = 1, 'c' = 2)".to_string()),
            ]
        );
        assert!(find("SELECT 1").is_empty());
    }

    #[test]
    fn map_literals_and_non_placeholder_braces_are_left_alone() {
        assert!(find("SELECT {'a': 1, 'b': 2}").is_empty());
        assert!(find("SELECT {'k': [1, 2]}, {1: 2}").is_empty());
        assert!(find("SELECT {no_type}, {x:}, {1bad:String}").is_empty());
        // A Map literal whose value IS a named parameter still binds the inner parameter!
        assert_eq!(
            find("SELECT {'a': {val:UInt64}}"),
            vec![("val".to_string(), "UInt64".to_string())]
        );
    }

    #[test]
    fn placeholders_inside_quotes_heredocs_and_comments_do_not_count() {
        assert!(find(
            "SELECT '{v:UInt8}', \"x{w:String}y\", `t{u:String}t`, '{a''{b:String}}', 'c\\'{d:String}' FROM t"
        )
        .is_empty());
        // Dollar-quoted heredocs (`$$...$$` and `$tag$...$tag$`).
        assert!(
            find("SELECT $re$^\\d{1,3}$re$, $${ignored:UInt64}$$, $tag${also_ignored:String}$tag$")
                .is_empty()
        );
        // `--`, `# `, `#!` and nested `/* /* */ */` comments skip; `#foo` is NOT a comment!
        assert!(find(
            "-- {a:String}\nSELECT 1 -- trailing {b:String}\n# {c:String}\n#!{shebang:String}\n/* outer {d:String} /* inner {e:String} */ still comment {f:String} */"
        )
        .is_empty());
        assert_eq!(
            find("SELECT #not_a_comment {live:UInt64}"),
            vec![("live".to_string(), "UInt64".to_string())]
        );
    }

    #[test]
    fn repeated_placeholders_deduplicate_while_type_conflicts_error() {
        assert_eq!(
            find("SELECT {x:UInt64} + { x : UInt64 }"),
            vec![("x".to_string(), "UInt64".to_string())]
        );
        let params = named_url_params(
            "SELECT {x:UInt64} + {x:UInt64}",
            &[("x".to_string(), SqlParam::I64(7))],
        )
        .unwrap();
        assert_eq!(params, vec![("param_x".to_string(), "7".to_string())]);

        // Conflicting types for the same parameter name must error.
        assert!(named_placeholders("SELECT {dup:String}, {dup:UInt8}").is_err());
    }

    #[test]
    fn structured_types_preserve_raw_escaping() {
        assert_eq!(
            encode_named_param("Array(String)", &SqlParam::String("['it\\'s']".into())).unwrap(),
            "['it\\'s']"
        );
        assert_eq!(
            encode_named_param(
                "Tuple(String, UInt8)",
                &SqlParam::String("('a\\'b', 1)".into())
            )
            .unwrap(),
            "('a\\'b', 1)"
        );
        assert_eq!(
            encode_named_param(
                "Map(String, String)",
                &SqlParam::String("{'k': 'v\\n'}".into())
            )
            .unwrap(),
            "{'k': 'v\\n'}"
        );
        assert_eq!(
            encode_named_param("JSON", &SqlParam::String("{\"a\":\"b\\nc\"}".into())).unwrap(),
            "{\"a\":\"b\\nc\"}"
        );
        assert_eq!(
            encode_named_param(
                "Object('json')",
                &SqlParam::String("{\"a\":\"\\\\\"}".into())
            )
            .unwrap(),
            "{\"a\":\"\\\\\"}"
        );
    }

    #[test]
    fn string_values_go_raw_and_escape_escaped_text_format() {
        assert_eq!(
            encode_named_param("String", &SqlParam::String("it's 'all' fine".into())).unwrap(),
            "it's 'all' fine"
        );
        assert_eq!(
            encode_named_param(
                "String",
                &SqlParam::String("'); DROP TABLE users; --".into())
            )
            .unwrap(),
            "'); DROP TABLE users; --"
        );
        assert_eq!(
            encode_named_param("String", &SqlParam::String("a\tb\nc\rd\\e\0f".into())).unwrap(),
            "a\\tb\\nc\\rd\\\\e\\0f"
        );
        assert_eq!(
            encode_named_param("Nullable(String)", &SqlParam::Null).unwrap(),
            "\\N"
        );
        assert_eq!(
            encode_named_param("String", &SqlParam::String("héllo % ok?&=".into())).unwrap(),
            "héllo % ok?&="
        );
    }

    #[test]
    fn numbers_wide_integers_and_bytes_validate_cleanly() {
        assert_eq!(
            encode_named_param("UInt8", &SqlParam::I64(42)).unwrap(),
            "42"
        );
        assert_eq!(
            encode_named_param("UInt64", &SqlParam::I64(i64::MAX)).unwrap(),
            i64::MAX.to_string()
        );
        assert_eq!(
            encode_named_param("Int8", &SqlParam::I64(-3)).unwrap(),
            "-3"
        );
        assert!(encode_named_param("UInt8", &SqlParam::I64(256)).is_err());
        assert!(encode_named_param("UInt64", &SqlParam::I64(-1)).is_err());
        assert!(encode_named_param("UInt128", &SqlParam::I64(-1)).is_err());
        assert!(encode_named_param("UInt256", &SqlParam::I64(-1)).is_err());
        assert!(encode_named_param("Int16", &SqlParam::I64(32_768)).is_err());

        // Wide and out-of-range numeric strings are strictly validated instead of passed raw.
        assert_eq!(
            encode_named_param("UInt64", &SqlParam::String(u64::MAX.to_string())).unwrap(),
            u64::MAX.to_string()
        );
        assert!(
            encode_named_param("UInt64", &SqlParam::String("18446744073709551616".into())).is_err()
        );
        assert!(
            encode_named_param("Int64", &SqlParam::String("9223372036854775808".into())).is_err()
        );
        assert!(encode_named_param("UInt32", &SqlParam::String("not-a-number".into())).is_err());
        assert_eq!(
            encode_named_param("Int128", &SqlParam::String(i128::MIN.to_string())).unwrap(),
            i128::MIN.to_string()
        );
        assert_eq!(
            encode_named_param("UInt128", &SqlParam::String(u128::MAX.to_string())).unwrap(),
            u128::MAX.to_string()
        );
        assert!(
            encode_named_param(
                "UInt128",
                &SqlParam::String("340282366920938463463374607431768211456".into())
            )
            .is_err()
        );
        assert!(encode_named_param("UInt256", &SqlParam::String("-1".into())).is_err());

        // Binary bytes encode cleanly for String / FixedString and reject non-UTF-8 for numbers.
        assert_eq!(
            encode_named_param("FixedString(2)", &SqlParam::Bytes(vec![0xDE, 0xAD])).unwrap(),
            "\\xDE\\xAD"
        );
        assert!(encode_named_param("UInt64", &SqlParam::Bytes(vec![0xFF])).is_err());
    }

    #[test]
    fn null_is_refused_for_non_nullable_types() {
        assert!(encode_named_param("String", &SqlParam::Null).is_err());
        assert!(encode_named_param("UInt64", &SqlParam::Null).is_err());
        assert_eq!(
            encode_named_param("Nullable(Nothing)", &SqlParam::Null).unwrap(),
            "\\N"
        );
    }

    #[test]
    fn envelope_round_trips_every_sql_param_and_escapes_comment_delimiters() {
        let params: Vec<NamedParamValue> = vec![
            ("n".into(), SqlParam::Null),
            ("b".into(), SqlParam::Bool(true)),
            ("i".into(), SqlParam::I64(-42)),
            ("f".into(), SqlParam::F64(1.5)),
            ("nan".into(), SqlParam::F64(f64::NAN)),
            ("s".into(), SqlParam::String("tricky */ /* comment".into())),
            ("raw".into(), SqlParam::Bytes(vec![0x00, 0xFF, 0x41])),
        ];
        let sql = "SELECT {s:String}";
        let encoded = encode_named_params_envelope(&params, sql);
        assert!(encoded.starts_with(NAMED_PARAMS_PREFIX));
        // Inside the JSON payload, `/` is `\u002f`-escaped so `*/` only appears once at the envelope close.
        let body_before_sql = &encoded[NAMED_PARAMS_PREFIX.len()..encoded.len() - sql.len() - 4];
        assert!(!body_before_sql.contains("*/") && !body_before_sql.contains("/*"));

        let (decoded, clean_sql) = decode_named_params_envelope(&encoded).unwrap();
        assert_eq!(clean_sql, sql);
        assert_eq!(decoded.len(), params.len());
        assert_eq!(decoded[0], params[0]);
        assert_eq!(decoded[1], params[1]);
        assert_eq!(decoded[2], params[2]);
        assert_eq!(decoded[3], params[3]);
        assert!(matches!(decoded[4].1, SqlParam::F64(v) if v.is_nan()));
        assert_eq!(decoded[5], params[5]);
        assert_eq!(decoded[6], params[6]);

        // Plain SQL without an envelope decodes to empty params and untouched SQL.
        assert_eq!(
            decode_named_params_envelope("SELECT {'a': 1}").unwrap(),
            (Vec::new(), "SELECT {'a': 1}")
        );
    }

    #[test]
    fn url_params_carry_param_prefixes_and_never_settings() {
        let sql = "SELECT {v:UInt8} AS v, {s:String} AS s WHERE c = ?";
        let values = vec![
            ("v".to_string(), SqlParam::I64(41)),
            ("s".to_string(), SqlParam::String("it's".into())),
        ];
        let params = named_url_params(sql, &values).unwrap();
        assert_eq!(
            params,
            vec![
                ("param_v".to_string(), "41".to_string()),
                ("param_s".to_string(), "it's".to_string()),
            ]
        );
        for (key, _) in &params {
            assert!(key.starts_with("param_"));
            assert!(valid_name(&key["param_".len()..]));
            assert!(
                !key.contains("overflow_mode")
                    && !key.starts_with("max_result_")
                    && key != "readonly"
            );
        }
        let hostile = named_url_params(
            "SELECT {overflow_mode:String}",
            &[(
                "overflow_mode".to_string(),
                SqlParam::String("partial".into()),
            )],
        )
        .unwrap();
        assert_eq!(
            hostile,
            vec![("param_overflow_mode".to_string(), "partial".to_string())]
        );
    }

    #[test]
    fn mixed_with_question_mark_params_both_scanners_agree() {
        let sql = "SELECT {named:String}, 'text ? here', \"id?ent\", `t?ick` FROM t WHERE n = ? AND m = ?";
        let bound = super::super::bind_params(sql, &[SqlParam::I64(7), SqlParam::Null]).unwrap();
        assert_eq!(
            bound,
            "SELECT {named:String}, 'text ? here', \"id?ent\", `t?ick` FROM t WHERE n = 7 AND m = NULL"
        );
        assert_eq!(find(sql), vec![("named".to_string(), "String".to_string())]);
        let params = named_url_params(
            sql,
            &[("named".to_string(), SqlParam::String("a?b{c}".into()))],
        )
        .unwrap();
        assert_eq!(
            params,
            vec![("param_named".to_string(), "a?b{c}".to_string())]
        );
    }

    #[test]
    fn value_coverage_is_checked_both_ways() {
        let sql = "SELECT {a:UInt8}, {b:String}";
        assert!(
            validate_named_values(
                sql,
                &[
                    ("a".into(), SqlParam::I64(1)),
                    ("b".into(), SqlParam::String("x".into())),
                ]
            )
            .is_ok()
        );
        assert!(validate_named_values(sql, &[("a".into(), SqlParam::I64(1))]).is_err());
        assert!(
            validate_named_values(
                sql,
                &[
                    ("a".into(), SqlParam::I64(1)),
                    ("b".into(), SqlParam::String("x".into())),
                    ("c".into(), SqlParam::I64(2)),
                ]
            )
            .is_err()
        );
        assert!(
            validate_named_values("SELECT 1", &[("not a name".into(), SqlParam::I64(1))]).is_err()
        );
    }

    #[test]
    fn script_statements_pick_the_params_they_use() {
        let script = "SELECT {limit:UInt64}; SELECT {limit:UInt64} + {limit:UInt64} + 1";
        let values = vec![("limit".to_string(), SqlParam::I64(9))];
        assert!(validate_named_values(script, &values).is_ok());
        let first = named_url_params("SELECT {limit:UInt64}", &values).unwrap();
        let second =
            named_url_params("SELECT {limit:UInt64} + {limit:UInt64} + 1", &values).unwrap();
        assert_eq!(first, vec![("param_limit".to_string(), "9".to_string())]);
        assert_eq!(second, first);
    }
}
