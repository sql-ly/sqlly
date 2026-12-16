use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Read};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError};
use crate::evaluation::{EvaluationSuite, Judgment, JudgmentSource};
use crate::fingerprint::sha256_json;
use crate::id::{QueryId, RecordId};

pub const DEFAULT_QRELS_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_QRELS_MAX_RECORDS: usize = 100_000;
pub const DEFAULT_QRELS_MAX_ID_BYTES: usize = 1024;
pub const DEFAULT_QRELS_MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrelsFormat {
    JsonLines,
    Csv,
    /// TREC qrels: `query_id iteration record_id grade`, whitespace separated.
    Trec,
}

impl QrelsFormat {
    /// Parses the CLI/UI spelling (`jsonl`, `csv`, `trec`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "jsonl" | "json-lines" | "ndjson" => Some(Self::JsonLines),
            "csv" => Some(Self::Csv),
            "trec" | "qrels" => Some(Self::Trec),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::JsonLines => "jsonl",
            Self::Csv => "csv",
            Self::Trec => "trec",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QrelsImportLimits {
    pub max_bytes: usize,
    pub max_records: usize,
    pub max_id_bytes: usize,
    pub max_record_bytes: usize,
}

impl Default for QrelsImportLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_QRELS_MAX_BYTES,
            max_records: DEFAULT_QRELS_MAX_RECORDS,
            max_id_bytes: DEFAULT_QRELS_MAX_ID_BYTES,
            max_record_bytes: DEFAULT_QRELS_MAX_RECORD_BYTES,
        }
    }
}

impl QrelsImportLimits {
    fn validate(self) -> Result<()> {
        if self.max_bytes == 0
            || self.max_records == 0
            || self.max_id_bytes == 0
            || self.max_record_bytes == 0
        {
            return Err(RetrievalError::InvalidDomain(
                "qrels import limits must all be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrelsImportOptions {
    pub source: JudgmentSource,
    pub limits: QrelsImportLimits,
}

impl QrelsImportOptions {
    pub fn imported() -> Self {
        Self {
            source: JudgmentSource::Imported,
            limits: QrelsImportLimits::default(),
        }
    }

    pub fn model_labeled(
        provider: impl Into<String>,
        model_id: impl Into<String>,
        revision: impl Into<String>,
        reviewed: bool,
    ) -> Self {
        Self {
            source: JudgmentSource::Llm {
                provider: provider.into(),
                model_id: model_id.into(),
                revision: revision.into(),
                reviewed,
            },
            limits: QrelsImportLimits::default(),
        }
    }

    fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        match &self.source {
            JudgmentSource::Imported => Ok(()),
            JudgmentSource::Llm {
                provider,
                model_id,
                revision,
                ..
            } => {
                for (field, value) in [
                    ("model-labeled qrels provider", provider),
                    ("model-labeled qrels model ID", model_id),
                    ("model-labeled qrels revision", revision),
                ] {
                    if value.trim().is_empty() {
                        return Err(RetrievalError::InvalidDomain(format!(
                            "{field} must not be empty"
                        )));
                    }
                }
                Ok(())
            }
            JudgmentSource::Human | JudgmentSource::FixtureDeclared => {
                Err(RetrievalError::InvalidDomain(
                    "qrels import source must be imported or model-labeled".into(),
                ))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QrelsImport {
    source: JudgmentSource,
    judgments: BTreeMap<QueryId, BTreeMap<RecordId, Judgment>>,
    record_count: usize,
    fingerprint: String,
}

impl QrelsImport {
    pub fn source(&self) -> &JudgmentSource {
        &self.source
    }

    pub fn judgments(&self) -> &BTreeMap<QueryId, BTreeMap<RecordId, Judgment>> {
        &self.judgments
    }

    pub fn record_count(&self) -> usize {
        self.record_count
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn validate(&self) -> Result<()> {
        QrelsImportOptions {
            source: self.source.clone(),
            limits: QrelsImportLimits::default(),
        }
        .validate()?;
        let mut record_count = 0;
        for (query_id, judgments) in &self.judgments {
            validate_stable_id(query_id.as_str(), "query", usize::MAX)?;
            query_id.validate("qrels query ID")?;
            for (record_id, judgment) in judgments {
                validate_stable_id(record_id.as_str(), "record", usize::MAX)?;
                record_id.validate("qrels record ID")?;
                if judgment.source != self.source {
                    return Err(RetrievalError::InvalidDomain(
                        "qrels judgment source differs from its import source".into(),
                    ));
                }
                record_count += 1;
            }
        }
        if record_count == 0 || record_count != self.record_count {
            return Err(RetrievalError::InvalidDomain(
                "qrels import record count does not match its judgments".into(),
            ));
        }
        if self.fingerprint != sha256_json(&(&self.source, &self.judgments))? {
            return Err(RetrievalError::InvalidDomain(
                "qrels import fingerprint does not match its judgments".into(),
            ));
        }
        Ok(())
    }

    pub fn apply_to_suite(&self, suite: &EvaluationSuite) -> Result<EvaluationSuite> {
        self.validate()?;
        suite.validate()?;
        let mut imported = suite.clone();
        let query_index: HashMap<&QueryId, usize> = suite
            .queries
            .iter()
            .enumerate()
            .map(|(index, query)| (&query.id, index))
            .collect();
        for (query_id, judgments) in &self.judgments {
            let &index = query_index.get(query_id).ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "qrels references unknown query `{query_id}`"
                ))
            })?;
            let query = &mut imported.queries[index];
            for record_id in judgments.keys() {
                if query.judgments.contains_key(record_id) {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "qrels would replace an existing judgment for query `{query_id}` and record `{record_id}`"
                    )));
                }
            }
            query.judgments.extend(judgments.clone());
        }
        imported.validate()?;
        Ok(imported)
    }
}

pub fn import_qrels(
    input: &str,
    format: QrelsFormat,
    options: &QrelsImportOptions,
) -> Result<QrelsImport> {
    options.validate()?;
    if input.len() > options.limits.max_bytes {
        return Err(RetrievalError::InvalidDomain(format!(
            "qrels input is {} bytes, above the {} byte limit",
            input.len(),
            options.limits.max_bytes
        )));
    }
    let normalized = normalize_line_endings(input)?;
    let rows = match format {
        QrelsFormat::JsonLines => parse_json_lines(&normalized, options.limits)?,
        QrelsFormat::Csv => parse_csv(&normalized, options.limits)?,
        QrelsFormat::Trec => parse_trec(&normalized, options.limits)?,
    };
    build_import(rows, options)
}

/// Stream-import qrels from a buffered reader, enforcing `options.limits.max_bytes`
/// and `options.limits.max_record_bytes` incrementally before allocating beyond
/// the configured limits.
pub fn import_qrels_reader<R: BufRead>(
    mut reader: R,
    format: QrelsFormat,
    options: &QrelsImportOptions,
) -> Result<QrelsImport> {
    options.validate()?;
    let rows = match format {
        QrelsFormat::JsonLines => parse_json_lines_reader(&mut reader, options.limits)?,
        QrelsFormat::Trec => parse_trec_reader(&mut reader, options.limits)?,
        QrelsFormat::Csv => {
            let max_bytes = options.limits.max_bytes;
            let mut buffer = Vec::new();
            reader
                .by_ref()
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut buffer)
                .map_err(|error| {
                    RetrievalError::InvalidDomain(format!("reading qrels input failed: {error}"))
                })?;
            if buffer.len() > max_bytes {
                return Err(RetrievalError::InvalidDomain(format!(
                    "qrels input exceeds the {max_bytes} byte limit"
                )));
            }
            let text = std::str::from_utf8(&buffer).map_err(|error| {
                RetrievalError::InvalidDomain(format!("qrels input is not valid UTF-8: {error}"))
            })?;
            let normalized = normalize_line_endings(text)?;
            parse_csv(&normalized, options.limits)?
        }
    };
    build_import(rows, options)
}

pub fn import_qrels_jsonl(input: &str, options: &QrelsImportOptions) -> Result<QrelsImport> {
    import_qrels(input, QrelsFormat::JsonLines, options)
}

pub fn import_qrels_csv(input: &str, options: &QrelsImportOptions) -> Result<QrelsImport> {
    import_qrels(input, QrelsFormat::Csv, options)
}

pub fn import_qrels_trec(input: &str, options: &QrelsImportOptions) -> Result<QrelsImport> {
    import_qrels(input, QrelsFormat::Trec, options)
}

pub fn with_human_judgment(
    suite: &EvaluationSuite,
    query_id: &QueryId,
    record_id: RecordId,
    grade: u32,
) -> Result<EvaluationSuite> {
    suite.validate()?;
    query_id.validate("human judgment query ID")?;
    record_id.validate("human judgment record ID")?;
    let mut judged = suite.clone();
    let query = judged
        .queries
        .iter_mut()
        .find(|query| &query.id == query_id)
        .ok_or_else(|| {
            RetrievalError::InvalidDomain(format!(
                "human judgment references unknown query `{query_id}`"
            ))
        })?;
    if query
        .judgments
        .insert(record_id.clone(), Judgment::human(grade))
        .is_some()
    {
        return Err(RetrievalError::InvalidDomain(format!(
            "human judgment would replace an existing judgment for query `{query_id}` and record `{record_id}`"
        )));
    }
    judged.validate()?;
    Ok(judged)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QrelsRow {
    query_id: QueryId,
    record_id: RecordId,
    grade: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonQrelsRow {
    query_id: QueryId,
    record_id: RecordId,
    grade: u32,
}

fn normalize_line_endings(input: &str) -> Result<Cow<'_, str>> {
    if !input.contains('\r') {
        return Ok(Cow::Borrowed(input));
    }
    let normalized = input.replace("\r\n", "\n");
    if normalized.contains('\r') {
        return Err(RetrievalError::InvalidDomain(
            "qrels input contains a bare carriage return; use LF or CRLF".into(),
        ));
    }
    Ok(Cow::Owned(normalized))
}

fn read_bounded_qrels_line<'a, R: BufRead>(
    reader: &mut R,
    raw: &'a mut Vec<u8>,
    total_bytes: &mut usize,
    line_number: &mut usize,
    limits: QrelsImportLimits,
) -> Result<Option<&'a str>> {
    raw.clear();
    let remaining = limits.max_bytes.saturating_sub(*total_bytes);
    let bom_allowance = if *line_number == 0 { 3_usize } else { 0_usize };
    let line_cap = limits
        .max_record_bytes
        .saturating_add(bom_allowance)
        .saturating_add(2);
    let read_cap = remaining.min(line_cap).saturating_add(1);
    let bytes_read = reader
        .by_ref()
        .take(read_cap as u64)
        .read_until(b'\n', raw)
        .map_err(|error| {
            RetrievalError::InvalidDomain(format!("reading qrels input failed: {error}"))
        })?;
    if bytes_read == 0 {
        return Ok(None);
    }
    *line_number += 1;
    *total_bytes = total_bytes.saturating_add(bytes_read);
    if *total_bytes > limits.max_bytes {
        return Err(RetrievalError::InvalidDomain(format!(
            "qrels input exceeds the {} byte limit",
            limits.max_bytes
        )));
    }
    let ended_with_lf = raw.ends_with(b"\n");
    let hit_cap_without_newline = !ended_with_lf && bytes_read == read_cap;
    let mut line_bytes = if ended_with_lf {
        let without_lf = &raw[..raw.len() - 1];
        without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
    } else {
        &raw[..]
    };
    if line_bytes.contains(&b'\r') {
        return Err(RetrievalError::InvalidDomain(
            "qrels input contains a bare carriage return; use LF or CRLF".into(),
        ));
    }
    if *line_number == 1 {
        line_bytes = line_bytes
            .strip_prefix(b"\xEF\xBB\xBF")
            .unwrap_or(line_bytes);
    }
    if hit_cap_without_newline || line_bytes.len() > limits.max_record_bytes {
        return Err(qrels_line_error(
            *line_number,
            format!("record exceeds the {} byte limit", limits.max_record_bytes),
        ));
    }
    let line = std::str::from_utf8(line_bytes)
        .map_err(|error| qrels_line_error(*line_number, format!("invalid UTF-8: {error}")))?;
    Ok(Some(line))
}

fn parse_json_lines_reader<R: BufRead>(
    reader: &mut R,
    limits: QrelsImportLimits,
) -> Result<Vec<QrelsRow>> {
    let mut rows = Vec::new();
    let mut raw = Vec::new();
    let mut total_bytes = 0_usize;
    let mut line_number = 0_usize;
    while let Some(line) =
        read_bounded_qrels_line(reader, &mut raw, &mut total_bytes, &mut line_number, limits)?
    {
        if line.trim().is_empty() {
            return Err(qrels_line_error(
                line_number,
                "blank JSONL records are not allowed",
            ));
        }
        if rows.len() == limits.max_records {
            return Err(qrels_line_error(
                line_number,
                format!("record count exceeds the {} row limit", limits.max_records),
            ));
        }
        let row: JsonQrelsRow = serde_json::from_str(line).map_err(|error| {
            qrels_line_error(line_number, format!("invalid JSONL qrels record: {error}"))
        })?;
        rows.push(QrelsRow {
            query_id: row.query_id,
            record_id: row.record_id,
            grade: row.grade,
        });
    }
    if rows.is_empty() {
        return Err(RetrievalError::InvalidDomain(
            "qrels JSONL input must contain at least one record".into(),
        ));
    }
    Ok(rows)
}

fn parse_trec_reader<R: BufRead>(
    reader: &mut R,
    limits: QrelsImportLimits,
) -> Result<Vec<QrelsRow>> {
    let mut rows = Vec::new();
    let mut raw = Vec::new();
    let mut total_bytes = 0_usize;
    let mut line_number = 0_usize;
    while let Some(line) =
        read_bounded_qrels_line(reader, &mut raw, &mut total_bytes, &mut line_number, limits)?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if rows.len() == limits.max_records {
            return Err(qrels_line_error(
                line_number,
                format!("record count exceeds the {} row limit", limits.max_records),
            ));
        }
        rows.push(parse_trec_line(trimmed, line_number)?);
    }
    if rows.is_empty() {
        return Err(RetrievalError::InvalidDomain(
            "qrels TREC input must contain at least one record".into(),
        ));
    }
    Ok(rows)
}

fn parse_json_lines(input: &str, limits: QrelsImportLimits) -> Result<Vec<QrelsRow>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if input.trim().is_empty() {
        return Err(RetrievalError::InvalidDomain(
            "qrels JSONL input must contain at least one record".into(),
        ));
    }
    let mut rows = Vec::new();
    let mut lines = input.split('\n').peekable();
    let mut line_number = 0;
    while let Some(line) = lines.next() {
        line_number += 1;
        if line.is_empty() && lines.peek().is_none() {
            continue;
        }
        if line.trim().is_empty() {
            return Err(qrels_line_error(
                line_number,
                "blank JSONL records are not allowed",
            ));
        }
        if line.len() > limits.max_record_bytes {
            return Err(qrels_line_error(
                line_number,
                format!("record exceeds the {} byte limit", limits.max_record_bytes),
            ));
        }
        if rows.len() == limits.max_records {
            return Err(qrels_line_error(
                line_number,
                format!("record count exceeds the {} row limit", limits.max_records),
            ));
        }
        let row: JsonQrelsRow = serde_json::from_str(line).map_err(|error| {
            qrels_line_error(line_number, format!("invalid JSONL qrels record: {error}"))
        })?;
        rows.push(QrelsRow {
            query_id: row.query_id,
            record_id: row.record_id,
            grade: row.grade,
        });
    }
    Ok(rows)
}

/// TREC qrels lines are `query_id iteration record_id grade` separated by
/// spaces or tabs. Blank lines and `#` comment lines are skipped. The
/// iteration column is ignored (TREC tools write `0`). Grades are graded
/// relevance; negative grades (some collections use `-1` for "junk") are
/// refused rather than silently clamped, and duplicate query/record pairs are
/// refused by the shared import builder.
fn parse_trec(input: &str, limits: QrelsImportLimits) -> Result<Vec<QrelsRow>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut rows = Vec::new();
    for (index, line) in input.split('\n').enumerate() {
        let line_number = index + 1;
        if line.len() > limits.max_record_bytes {
            return Err(qrels_line_error(
                line_number,
                format!("record exceeds the {} byte limit", limits.max_record_bytes),
            ));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if rows.len() == limits.max_records {
            return Err(qrels_line_error(
                line_number,
                format!("record count exceeds the {} row limit", limits.max_records),
            ));
        }
        rows.push(parse_trec_line(trimmed, line_number)?);
    }
    if rows.is_empty() {
        return Err(RetrievalError::InvalidDomain(
            "qrels TREC input must contain at least one record".into(),
        ));
    }
    Ok(rows)
}

fn parse_trec_line(trimmed: &str, line_number: usize) -> Result<QrelsRow> {
    let mut fields = trimmed.split_whitespace();
    let (Some(query_id), Some(_iteration), Some(record_id), Some(grade_text), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(qrels_line_error(
            line_number,
            "TREC qrels records require exactly four fields: query_id iteration record_id grade",
        ));
    };
    if grade_text.starts_with('-') {
        return Err(qrels_line_error(
            line_number,
            format!(
                "negative TREC grade `{grade_text}` is not supported; map it to 0 or remove the line"
            ),
        ));
    }
    let grade_text = grade_text.strip_prefix('+').unwrap_or(grade_text);
    if grade_text.is_empty() || !grade_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(qrels_line_error(
            line_number,
            "qrels grade must be an unsigned decimal integer",
        ));
    }
    let grade = grade_text
        .parse::<u32>()
        .map_err(|_| qrels_line_error(line_number, "qrels grade is outside the u32 range"))?;
    Ok(QrelsRow {
        query_id: QueryId::from(query_id.to_owned()),
        record_id: RecordId::from(record_id.to_owned()),
        grade,
    })
}

fn parse_csv(input: &str, limits: QrelsImportLimits) -> Result<Vec<QrelsRow>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let records = csv_records(input, limits.max_record_bytes, limits.max_records)?;
    let Some(header) = records.first() else {
        return Err(RetrievalError::InvalidDomain(
            "qrels CSV input requires a header".into(),
        ));
    };
    if header.len() != 3
        || header
            .iter()
            .zip(["query_id", "record_id", "grade"])
            .any(|(actual, expected)| actual != expected)
    {
        return Err(RetrievalError::InvalidDomain(
            "qrels CSV header must be exactly query_id,record_id,grade".into(),
        ));
    }
    if records.len() == 1 {
        return Err(RetrievalError::InvalidDomain(
            "qrels CSV input must contain at least one data record".into(),
        ));
    }
    records
        .into_iter()
        .skip(1)
        .enumerate()
        .map(|(index, fields)| {
            if fields.len() != 3 {
                return Err(qrels_line_error(
                    index + 2,
                    "CSV qrels records require exactly three fields",
                ));
            }
            let mut iter = fields.into_iter();
            let query_id = iter.next().expect("checked length 3");
            let record_id = iter.next().expect("checked length 3");
            let grade_text = iter.next().expect("checked length 3");
            if !grade_text.is_empty() && grade_text.bytes().all(|byte| byte.is_ascii_digit()) {
                let grade = grade_text.parse::<u32>().map_err(|_| {
                    qrels_line_error(index + 2, "qrels grade is outside the u32 range")
                })?;
                Ok(QrelsRow {
                    query_id: QueryId::from(query_id),
                    record_id: RecordId::from(record_id),
                    grade,
                })
            } else {
                Err(qrels_line_error(
                    index + 2,
                    "qrels grade must be an unsigned decimal integer",
                ))
            }
        })
        .collect()
}

fn csv_records(
    input: &str,
    max_record_bytes: usize,
    max_records: usize,
) -> Result<Vec<Vec<String>>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let max_total_records = max_records.saturating_add(1);
    let push_record = |records: &mut Vec<Vec<String>>, row: Vec<String>| -> Result<()> {
        if records.len() >= max_total_records {
            return Err(RetrievalError::InvalidDomain(format!(
                "qrels CSV record count exceeds the {max_records} row limit"
            )));
        }
        records.push(row);
        Ok(())
    };
    let bytes = input.as_bytes();
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut index = 0;
    let mut record_start = 0;
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut field_started = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if in_quotes {
            if byte == b'"' {
                if bytes.get(index + 1) == Some(&b'"') {
                    field.push('"');
                    index += 2;
                    continue;
                }
                in_quotes = false;
                after_quote = true;
            } else {
                let character = input[index..].chars().next().expect("valid UTF-8 boundary");
                field.push(character);
                index += character.len_utf8() - 1;
            }
        } else if after_quote {
            match byte {
                b',' => {
                    record.push(std::mem::take(&mut field));
                    after_quote = false;
                    field_started = false;
                }
                b'\n' => {
                    record.push(std::mem::take(&mut field));
                    push_record(&mut records, std::mem::take(&mut record))?;
                    after_quote = false;
                    field_started = false;
                    record_start = index + 1;
                }
                _ => {
                    return Err(RetrievalError::InvalidDomain(
                        "qrels CSV has unexpected content after a closing quote".into(),
                    ));
                }
            }
        } else {
            match byte {
                b'"' if !field_started => {
                    in_quotes = true;
                    field_started = true;
                }
                b'"' => {
                    return Err(RetrievalError::InvalidDomain(
                        "qrels CSV has an unescaped quote in an unquoted field".into(),
                    ));
                }
                b',' => {
                    record.push(std::mem::take(&mut field));
                    field_started = false;
                }
                b'\n' => {
                    record.push(std::mem::take(&mut field));
                    if record.len() == 1 && record[0].is_empty() {
                        return Err(RetrievalError::InvalidDomain(
                            "qrels CSV contains a blank record".into(),
                        ));
                    }
                    push_record(&mut records, std::mem::take(&mut record))?;
                    field_started = false;
                    record_start = index + 1;
                }
                _ => {
                    let character = input[index..].chars().next().expect("valid UTF-8 boundary");
                    field.push(character);
                    field_started = true;
                    index += character.len_utf8() - 1;
                }
            }
        }
        index += 1;
        if index - record_start > max_record_bytes {
            return Err(RetrievalError::InvalidDomain(format!(
                "qrels CSV record exceeds the {max_record_bytes} byte limit"
            )));
        }
    }
    if in_quotes {
        return Err(RetrievalError::InvalidDomain(
            "qrels CSV ends inside a quoted field".into(),
        ));
    }
    if input.len().saturating_sub(record_start) > max_record_bytes {
        return Err(RetrievalError::InvalidDomain(format!(
            "qrels CSV record exceeds the {max_record_bytes} byte limit"
        )));
    }
    if after_quote || field_started || !field.is_empty() || !record.is_empty() {
        record.push(field);
        push_record(&mut records, record)?;
    }
    Ok(records)
}

fn build_import(rows: Vec<QrelsRow>, options: &QrelsImportOptions) -> Result<QrelsImport> {
    let mut judgments: BTreeMap<QueryId, BTreeMap<RecordId, Judgment>> = BTreeMap::new();
    let mut record_count = 0_usize;
    for row in rows {
        validate_stable_id(row.query_id.as_str(), "query", options.limits.max_id_bytes)?;
        row.query_id.validate("qrels query ID")?;
        validate_stable_id(
            row.record_id.as_str(),
            "record",
            options.limits.max_id_bytes,
        )?;
        row.record_id.validate("qrels record ID")?;
        let judgment = Judgment {
            grade: row.grade,
            source: options.source.clone(),
            explanation: None,
        };
        if let Some(per_query) = judgments.get_mut(&row.query_id) {
            if per_query.contains_key(&row.record_id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate qrels judgment for query `{}` and record `{}`",
                    row.query_id, row.record_id
                )));
            }
            per_query.insert(row.record_id, judgment);
        } else {
            let mut per_query = BTreeMap::new();
            per_query.insert(row.record_id, judgment);
            judgments.insert(row.query_id, per_query);
        }
        record_count += 1;
    }
    if record_count == 0 {
        return Err(RetrievalError::InvalidDomain(
            "qrels import requires at least one judgment".into(),
        ));
    }
    let fingerprint = sha256_json(&(&options.source, &judgments))?;
    Ok(QrelsImport {
        source: options.source.clone(),
        judgments,
        record_count,
        fingerprint,
    })
}

fn validate_stable_id(id: &str, kind: &str, max_bytes: usize) -> Result<()> {
    if id.len() > max_bytes {
        return Err(RetrievalError::InvalidDomain(format!(
            "qrels {kind} ID exceeds the {max_bytes} byte limit"
        )));
    }
    if id.trim() != id || id.chars().any(char::is_control) {
        return Err(RetrievalError::InvalidDomain(format!(
            "qrels {kind} ID must be trimmed and free of control characters"
        )));
    }
    Ok(())
}

fn qrels_line_error(line: usize, detail: impl Into<String>) -> RetrievalError {
    RetrievalError::InvalidDomain(format!("qrels line {line}: {}", detail.into()))
}
