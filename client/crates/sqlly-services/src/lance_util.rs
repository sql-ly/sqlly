//! Shared utilities for Lance-backed services (`embedding_lab`, `index_lab`,
//! `ingestion`, `media_lab`, `retrieval_lab`).

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::{BufWriter, Write};
use std::path::Path;

use arrow_array::{
    Array, BooleanArray, FixedSizeListArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeListArray, LargeStringArray, ListArray, RecordBatch, StringArray,
    StringViewArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlly_lance::DataType;

/// Redacts the local dataset root path from adapter error messages.
pub fn redact_adapter_path(
    adapter: &sqlly_lance::LanceAdapter,
    error: impl std::fmt::Display,
) -> String {
    redact_path(&error.to_string(), &adapter.info().path.to_string_lossy())
}

/// `message` without `path`, also as object stores and `file:` URLs write it:
/// without the leading slash or Windows' `\\?\`, with `/` for `\`, with
/// doubled backslashes, or percent-encoded.
fn redact_path(message: &str, path: &str) -> String {
    let path = path.trim_end_matches(['/', '\\']);
    let plain = match path.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(path).to_owned(),
    };
    let bare = plain.trim_start_matches(['/', '\\']);
    if bare.is_empty() {
        return message.to_owned();
    }
    let mut forms = vec![path.to_owned(), plain.clone()];
    // A single folder name is too common a word to replace everywhere.
    if bare.contains(['/', '\\']) {
        let slashes = bare.replace('\\', "/");
        forms.extend([
            path.replace('\\', r"\\"),
            plain.replace('\\', r"\\"),
            percent_encoded(&slashes),
            bare.to_owned(),
            slashes,
        ]);
    }
    // The longest first, so that none leaves the start of another behind.
    forms.sort_by_key(|form| std::cmp::Reverse(form.len()));
    forms.iter().fold(message.to_owned(), |message, form| {
        message.replace(form.as_str(), "<local-lance-dataset>")
    })
}

/// `path` as the path of a URL.
fn percent_encoded(path: &str) -> String {
    path.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_graphic() && !b"\"#%<>?`{}".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
        out
    })
}

#[cfg(test)]
mod path_tests {
    use super::redact_path;

    #[test]
    fn every_spelling_of_a_local_path_is_hidden() {
        for (path, message) in [
            ("/Users/ann b/db", "Open /Users/ann b/db/t.lance"),
            ("/Users/ann b/db/", "Not found: Users/ann b/db/t.lance"),
            ("/Users/ann b/db", "Not found: Users/ann%20b/db/t.lance"),
            (
                r"C:\Users\ann b\db",
                "Not found: C:/Users/ann%20b/db/t.lance",
            ),
            ("/Users/annë/db", "Open file:///Users/ann%C3%AB/db/t.lance"),
            (
                r"\\?\C:\Users\ann b\db",
                "Not found: C:/Users/ann b/db/t.lance",
            ),
            (r"\\?\C:\Users\ann\db", r"Open C:\Users\ann\db/t.lance"),
            (r"\\?\C:\Users\ann\db", r"Open C:\\Users\\ann\\db/t.lance"),
            (r"\\?\UNC\srv\ann\db", r"Open \\srv\ann\db/t.lance"),
        ] {
            let shown = redact_path(message, path);
            assert!(!shown.contains("ann"), "{shown}");
            assert!(shown.ends_with("<local-lance-dataset>/t.lance"), "{shown}");
        }
        assert_eq!(
            redact_path("the db is locked", "db"),
            "the <local-lance-dataset> is locked"
        );
        assert_eq!(redact_path("read data", "/data"), "read data");
        assert_eq!(redact_path("nothing", ""), "nothing");
    }
}

/// Formats a single-quoted SQL string literal, doubling embedded `'`.
pub fn sql_quote_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// Formats a double-quoted ANSI / DataFusion SQL identifier, doubling `"`.
pub fn sql_quote_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Formats a backtick-quoted Lance filter identifier, doubling `` ` ``.
pub fn lance_quote_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for ch in name.chars() {
        if ch == '`' {
            out.push('`');
        }
        out.push(ch);
    }
    out.push('`');
    out
}

/// Returns `true` when `data_type` is a signed or unsigned Arrow integer type.
pub fn is_integer_data_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
    )
}

/// Returns `true` when `data_type` is an Arrow UTF-8 string type.
pub fn is_string_data_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

/// Parses `value` as an integer literal when valid (`i64` or `u64`).
fn parse_integer_literal(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.parse::<i64>().is_ok() || trimmed.parse::<u64>().is_ok() {
        Some(trimmed)
    } else {
        None
    }
}

/// Builds a typed equality predicate for an ID column in DataFusion SQL
/// (double-quoted identifier). Uses an unquoted integer literal when the column
/// type is integer and the value parses as one, avoiding `CAST("id" AS VARCHAR)`
/// full scans; uses a string literal for string columns; falls back to
/// `CAST("id" AS VARCHAR) = '...'` only when the type is unknown or non-matching.
pub fn sql_id_eq_predicate(
    id_column: &str,
    id_value: &str,
    column_type: Option<&DataType>,
) -> String {
    let ident = sql_quote_ident(id_column);
    id_eq_predicate_with_ident(&ident, id_value, column_type)
}

/// Builds a typed equality predicate for an ID column in Lance filter SQL
/// (backtick-quoted identifier).
pub fn lance_id_eq_predicate(
    id_column: &str,
    id_value: &str,
    column_type: Option<&DataType>,
) -> String {
    let ident = lance_quote_ident(id_column);
    id_eq_predicate_with_ident(&ident, id_value, column_type)
}

fn id_eq_predicate_with_ident(
    quoted_ident: &str,
    id_value: &str,
    column_type: Option<&DataType>,
) -> String {
    match column_type {
        Some(dt) if is_integer_data_type(dt) => {
            if let Some(int_lit) = parse_integer_literal(id_value) {
                format!("{quoted_ident} = {int_lit}")
            } else {
                format!(
                    "CAST({quoted_ident} AS VARCHAR) = {}",
                    sql_quote_literal(id_value)
                )
            }
        }
        Some(dt) if is_string_data_type(dt) => {
            format!("{quoted_ident} = {}", sql_quote_literal(id_value))
        }
        _ => format!(
            "CAST({quoted_ident} AS VARCHAR) = {}",
            sql_quote_literal(id_value)
        ),
    }
}

/// Builds `` `col` IN (...) `` (or `"col" IN (...)` when `use_backticks` is
/// `false`), de-duplicating IDs in first-seen order and validating every ID.
pub fn id_in_predicate(
    id_column: &str,
    is_integer: bool,
    ids: &[String],
    max_ids: Option<usize>,
    use_backticks: bool,
) -> Result<String, String> {
    if id_column.trim().is_empty() {
        return Err("an id column is required".into());
    }
    let mut seen = BTreeSet::new();
    let unique: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| seen.insert(*id))
        .collect();
    if unique.is_empty() {
        return Err("select at least one item".into());
    }
    if let Some(max) = max_ids
        && unique.len() > max
    {
        return Err(format!("select at most {max} items"));
    }
    let mut literals = Vec::with_capacity(unique.len());
    for id in unique {
        if id.contains('\0') {
            return Err("an id contains a NUL character".into());
        }
        if is_integer {
            match parse_integer_literal(id) {
                Some(lit) => literals.push(lit.to_owned()),
                None => return Err(format!("id `{id}` is not an integer")),
            }
        } else {
            literals.push(sql_quote_literal(id));
        }
    }
    let ident = if use_backticks {
        lance_quote_ident(id_column)
    } else {
        sql_quote_ident(id_column)
    };
    Ok(format!("{ident} IN ({})", literals.join(", ")))
}

/// Atomically writes pretty-printed JSON to `path` via a sibling temporary file,
/// buffered write, `flush`, `sync_all`, and atomic rename.
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(tmp.as_file());
        serde_json::to_writer_pretty(&mut writer, value).map_err(std::io::Error::other)?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Fast single-allocation lowercase hex encoding of raw bytes.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    String::from_utf8(out).expect("hex bytes are always valid ASCII/UTF-8")
}

/// Computes the lowercase hex SHA-256 digest of `bytes` in a single allocation.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex_lower(&digest)
}

/// Layout of a vector column read from an Arrow batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorLayout {
    Fixed,
    Variable,
}

/// Batch-level zero-copy reader for Arrow `f32` vector columns
/// (`FixedSizeList<Float32>`, `List<Float32>`, `LargeList<Float32>`).
/// Downcasts once per batch so per-row reads return borrowed `&[f32]` slices
/// without heap allocation.
pub enum VectorColumnReader<'a> {
    Fixed {
        list: &'a FixedSizeListArray,
        values: &'a Float32Array,
        width: usize,
        has_value_nulls: bool,
    },
    List {
        list: &'a ListArray,
        values: &'a Float32Array,
        has_value_nulls: bool,
    },
    LargeList {
        list: &'a LargeListArray,
        values: &'a Float32Array,
        has_value_nulls: bool,
    },
    Missing,
}

impl<'a> VectorColumnReader<'a> {
    pub fn from_array(array: &'a dyn Array) -> Self {
        if let Some(list) = array.as_any().downcast_ref::<FixedSizeListArray>()
            && let Some(values) = list.values().as_any().downcast_ref::<Float32Array>()
        {
            let width = usize::try_from(list.value_length()).unwrap_or(0);
            let has_value_nulls = values.null_count() > 0;
            return Self::Fixed {
                list,
                values,
                width,
                has_value_nulls,
            };
        }
        if let Some(list) = array.as_any().downcast_ref::<ListArray>()
            && let Some(values) = list.values().as_any().downcast_ref::<Float32Array>()
        {
            let has_value_nulls = values.null_count() > 0;
            return Self::List {
                list,
                values,
                has_value_nulls,
            };
        }
        if let Some(list) = array.as_any().downcast_ref::<LargeListArray>()
            && let Some(values) = list.values().as_any().downcast_ref::<Float32Array>()
        {
            let has_value_nulls = values.null_count() > 0;
            return Self::LargeList {
                list,
                values,
                has_value_nulls,
            };
        }
        Self::Missing
    }

    pub fn from_batch(batch: &'a RecordBatch, column: &str) -> Self {
        batch
            .column_by_name(column)
            .map(|col| Self::from_array(col.as_ref()))
            .unwrap_or(Self::Missing)
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    /// Returns the borrowed `&[f32]` slice and its storage layout for `row`,
    /// or `None` if the row is null, contains a null float element, or is out of bounds.
    pub fn get(&self, row: usize) -> Option<(&'a [f32], VectorLayout)> {
        match self {
            Self::Fixed {
                list,
                values,
                width,
                has_value_nulls,
            } => {
                if row >= list.len() || list.is_null(row) {
                    return None;
                }
                let start = usize::try_from(list.value_offset(row)).ok()?;
                let end = start.checked_add(*width)?;
                let raw = values.values();
                if end > raw.len() {
                    return None;
                }
                if *has_value_nulls && (start..end).any(|i| values.is_null(i)) {
                    return None;
                }
                Some((&raw[start..end], VectorLayout::Fixed))
            }
            Self::List {
                list,
                values,
                has_value_nulls,
            } => {
                if row >= list.len() || list.is_null(row) {
                    return None;
                }
                let offsets = list.value_offsets();
                let start = usize::try_from(offsets[row]).ok()?;
                let end = usize::try_from(offsets[row + 1]).ok()?;
                let raw = values.values();
                if start > end || end > raw.len() {
                    return None;
                }
                if *has_value_nulls && (start..end).any(|i| values.is_null(i)) {
                    return None;
                }
                Some((&raw[start..end], VectorLayout::Variable))
            }
            Self::LargeList {
                list,
                values,
                has_value_nulls,
            } => {
                if row >= list.len() || list.is_null(row) {
                    return None;
                }
                let offsets = list.value_offsets();
                let start = usize::try_from(offsets[row]).ok()?;
                let end = usize::try_from(offsets[row + 1]).ok()?;
                let raw = values.values();
                if start > end || end > raw.len() {
                    return None;
                }
                if *has_value_nulls && (start..end).any(|i| values.is_null(i)) {
                    return None;
                }
                Some((&raw[start..end], VectorLayout::Variable))
            }
            Self::Missing => None,
        }
    }

    /// Returns just the borrowed `&[f32]` slice for `row`.
    pub fn get_slice(&self, row: usize) -> Option<&'a [f32]> {
        self.get(row).map(|(slice, _)| slice)
    }
}

/// Batch-level reader for scalar ID / label columns. Downcasts once per batch
/// and returns borrowed `&str` via `Cow::Borrowed` for string columns.
pub enum ScalarIdReader<'a> {
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
    Utf8View(&'a StringViewArray),
    Int8(&'a Int8Array),
    Int16(&'a Int16Array),
    Int32(&'a Int32Array),
    Int64(&'a Int64Array),
    UInt8(&'a UInt8Array),
    UInt16(&'a UInt16Array),
    UInt32(&'a UInt32Array),
    UInt64(&'a UInt64Array),
    Float32(&'a Float32Array),
    Float64(&'a Float64Array),
    Boolean(&'a BooleanArray),
    Missing,
}

impl<'a> ScalarIdReader<'a> {
    pub fn from_array(array: &'a dyn Array) -> Self {
        let any = array.as_any();
        if let Some(a) = any.downcast_ref::<StringArray>() {
            return Self::Utf8(a);
        }
        if let Some(a) = any.downcast_ref::<LargeStringArray>() {
            return Self::LargeUtf8(a);
        }
        if let Some(a) = any.downcast_ref::<StringViewArray>() {
            return Self::Utf8View(a);
        }
        if let Some(a) = any.downcast_ref::<Int64Array>() {
            return Self::Int64(a);
        }
        if let Some(a) = any.downcast_ref::<Int32Array>() {
            return Self::Int32(a);
        }
        if let Some(a) = any.downcast_ref::<UInt64Array>() {
            return Self::UInt64(a);
        }
        if let Some(a) = any.downcast_ref::<UInt32Array>() {
            return Self::UInt32(a);
        }
        if let Some(a) = any.downcast_ref::<Int16Array>() {
            return Self::Int16(a);
        }
        if let Some(a) = any.downcast_ref::<Int8Array>() {
            return Self::Int8(a);
        }
        if let Some(a) = any.downcast_ref::<UInt16Array>() {
            return Self::UInt16(a);
        }
        if let Some(a) = any.downcast_ref::<UInt8Array>() {
            return Self::UInt8(a);
        }
        if let Some(a) = any.downcast_ref::<Float64Array>() {
            return Self::Float64(a);
        }
        if let Some(a) = any.downcast_ref::<Float32Array>() {
            return Self::Float32(a);
        }
        if let Some(a) = any.downcast_ref::<BooleanArray>() {
            return Self::Boolean(a);
        }
        Self::Missing
    }

    pub fn from_batch(batch: &'a RecordBatch, column: &str) -> Self {
        batch
            .column_by_name(column)
            .map(|col| Self::from_array(col.as_ref()))
            .unwrap_or(Self::Missing)
    }

    pub fn get(&self, row: usize) -> Option<Cow<'a, str>> {
        match self {
            Self::Utf8(a) => (!a.is_null(row)).then(|| Cow::Borrowed(a.value(row))),
            Self::LargeUtf8(a) => (!a.is_null(row)).then(|| Cow::Borrowed(a.value(row))),
            Self::Utf8View(a) => (!a.is_null(row)).then(|| Cow::Borrowed(a.value(row))),
            Self::Int8(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Int16(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Int32(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Int64(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::UInt8(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::UInt16(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::UInt32(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::UInt64(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Float32(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Float64(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Boolean(a) => (!a.is_null(row)).then(|| Cow::Owned(a.value(row).to_string())),
            Self::Missing => None,
        }
    }

    pub fn get_string(&self, row: usize) -> Option<String> {
        self.get(row).map(Cow::into_owned)
    }
}

/// Checked dot product verifying equal length and finite values.
pub fn dot_product(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let mut sum = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        sum += f64::from(x) * f64::from(y);
    }
    sum.is_finite().then_some(sum)
}

/// Checked squared Euclidean distance verifying equal length and finite values.
pub fn squared_l2(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let mut sum = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let d = f64::from(x) - f64::from(y);
        sum += d * d;
    }
    sum.is_finite().then_some(sum)
}

/// Checked cosine similarity verifying equal length, finiteness, and non-zero norms.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let fx = f64::from(x);
        let fy = f64::from(y);
        dot += fx * fy;
        norm_a += fx * fx;
        norm_b += fy * fy;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if !denom.is_finite() || denom <= 0.0 {
        return None;
    }
    let cos = dot / denom;
    cos.is_finite().then_some(cos.clamp(-1.0, 1.0))
}

/// Error returned by [`read_response_bounded`].
#[derive(Debug, thiserror::Error)]
pub enum BoundedReadError {
    #[error("response body exceeded limit of {max_bytes} bytes (observed {observed} bytes)")]
    TooLarge { max_bytes: usize, observed: u64 },
    #[error("http read failed: {0}")]
    Transport(#[from] reqwest::Error),
}

/// Streams an HTTP response body into a `Vec<u8>` with a hard upper bound.
/// Checks `content_length()` upfront and aborts mid-stream if the received
/// bytes ever exceed `max_bytes`.
pub async fn read_response_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(BoundedReadError::TooLarge {
            max_bytes,
            observed: len,
        });
    }
    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(1024 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response.chunk().await? {
        let new_len = out.len().saturating_add(chunk.len());
        if new_len > max_bytes {
            return Err(BoundedReadError::TooLarge {
                max_bytes,
                observed: new_len as u64,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::builder::{Float32Builder, ListBuilder};
    use arrow_array::{FixedSizeListArray, Float32Array, Int64Array, StringArray};
    use sqlly_lance::Field;

    use super::*;

    #[test]
    fn quoting_helpers_escape_delimiters() {
        assert_eq!(sql_quote_literal("it's"), "'it''s'");
        assert_eq!(sql_quote_ident("col\"name"), "\"col\"\"name\"");
        assert_eq!(lance_quote_ident("col`name"), "`col``name`");
    }

    #[test]
    fn typed_id_eq_predicate_uses_integer_literal_when_integer_column() {
        assert_eq!(
            sql_id_eq_predicate("id", "42", Some(&DataType::Int64)),
            "\"id\" = 42"
        );
        assert_eq!(
            sql_id_eq_predicate("id", " -7 ", Some(&DataType::Int32)),
            "\"id\" = -7"
        );
        assert_eq!(
            sql_id_eq_predicate("id", "abc", Some(&DataType::Utf8)),
            "\"id\" = 'abc'"
        );
        assert_eq!(
            sql_id_eq_predicate("id", "not-an-int", Some(&DataType::Int64)),
            "CAST(\"id\" AS VARCHAR) = 'not-an-int'"
        );
        assert_eq!(
            sql_id_eq_predicate("id", "42", None),
            "CAST(\"id\" AS VARCHAR) = '42'"
        );
        assert_eq!(
            lance_id_eq_predicate("id", "42", Some(&DataType::UInt64)),
            "`id` = 42"
        );
    }

    #[test]
    fn vector_column_reader_handles_fixed_and_sliced_lists() {
        let values = Arc::new(Float32Array::from(vec![
            Some(1.0),
            Some(2.0),
            Some(3.0),
            Some(4.0),
            Some(5.0),
            None,
        ]));
        let field = Arc::new(Field::new("item", DataType::Float32, true));
        let fixed = FixedSizeListArray::try_new(field.clone(), 2, values, None).unwrap();
        let reader = VectorColumnReader::from_array(&fixed);
        assert_eq!(
            reader.get(0),
            Some((&[1.0_f32, 2.0][..], VectorLayout::Fixed))
        );
        assert_eq!(
            reader.get(1),
            Some((&[3.0_f32, 4.0][..], VectorLayout::Fixed))
        );
        // Row 2 has a null element inside the fixed-size list.
        assert_eq!(reader.get(2), None);

        // Sliced FixedSizeListArray preserves offsets.
        let sliced = fixed.slice(1, 2);
        let sliced_reader = VectorColumnReader::from_array(&sliced);
        assert_eq!(
            sliced_reader.get(0),
            Some((&[3.0_f32, 4.0][..], VectorLayout::Fixed))
        );
        assert_eq!(sliced_reader.get(1), None);

        // Variable-length ListArray.
        let mut builder = ListBuilder::new(Float32Builder::new());
        builder.values().append_value(10.0);
        builder.values().append_value(20.0);
        builder.append(true);
        builder.values().append_value(30.0);
        builder.append(true);
        let list = builder.finish();
        let list_reader = VectorColumnReader::from_array(&list);
        assert_eq!(
            list_reader.get(0),
            Some((&[10.0_f32, 20.0][..], VectorLayout::Variable))
        );
        assert_eq!(
            list_reader.get(1),
            Some((&[30.0_f32][..], VectorLayout::Variable))
        );
    }

    #[test]
    fn scalar_id_reader_borrows_strings_and_formats_ints() {
        let strings = StringArray::from(vec![Some("a"), None, Some("b")]);
        let reader = ScalarIdReader::from_array(&strings);
        assert!(matches!(reader.get(0), Some(Cow::Borrowed("a"))));
        assert_eq!(reader.get(1), None);
        assert!(matches!(reader.get(2), Some(Cow::Borrowed("b"))));

        let ints = Int64Array::from(vec![Some(7), None]);
        let int_reader = ScalarIdReader::from_array(&ints);
        assert_eq!(int_reader.get_string(0).as_deref(), Some("7"));
        assert_eq!(int_reader.get(1), None);
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn checked_vector_math_guards_lengths_and_finiteness() {
        assert_eq!(dot_product(&[1.0, 2.0], &[3.0]), None);
        assert_eq!(dot_product(&[f32::NAN, 1.0], &[1.0, 1.0]), None);
        assert_eq!(dot_product(&[2.0, 3.0], &[4.0, 5.0]), Some(23.0));

        assert_eq!(squared_l2(&[1.0], &[1.0, 2.0]), None);
        assert_eq!(squared_l2(&[1.0, 4.0], &[4.0, 0.0]), Some(25.0));

        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 0.0]), None);
        assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0, 0.0]), Some(1.0));
        assert_eq!(cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]), Some(-1.0));
    }

    #[test]
    fn write_json_atomic_writes_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("data.json");
        write_json_atomic(&path, &serde_json::json!({"a": 1})).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains("\"a\": 1"));

        write_json_atomic(&path, &serde_json::json!({"a": 2})).unwrap();
        let second = std::fs::read_to_string(&path).unwrap();
        assert!(second.contains("\"a\": 2"));
    }
}
