//! Result-set export to programming-language code snippets.
//!
//! Each supported language emits a record/type definition for one result row
//! plus a collection literal containing every row's data. All functions are
//! pure and take `&[ResultColumn]` + `&[Vec<CellValue>]` so they can be
//! unit-tested without any GPUI types, mirroring `result_export`.
//!
//! Type mapping: SQL types are bucketed into integer, float, boolean, and
//! text categories. Binary and date/time columns map to the language's string
//! type (binary as `0x...` hex, date/time as its display text) to keep the
//! emitted snippets self-contained and dependency-free.

use sqlly_core::{CellValue, ResultColumn};

use crate::codegen_types::{self, CoarseCategory, IdentCase, sanitize_ident, unique_idents};

/// Programming languages available for code-snippet export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeLanguage {
    CSharp,
    Python,
    Rust,
    JavaScript,
    TypeScript,
    Kotlin,
    Swift,
    Java,
    Go,
    Php,
    Cpp,
}

impl CodeLanguage {
    /// All languages, in menu display order.
    pub fn all() -> &'static [CodeLanguage] {
        &[
            CodeLanguage::CSharp,
            CodeLanguage::Python,
            CodeLanguage::Rust,
            CodeLanguage::JavaScript,
            CodeLanguage::TypeScript,
            CodeLanguage::Kotlin,
            CodeLanguage::Swift,
            CodeLanguage::Java,
            CodeLanguage::Go,
            CodeLanguage::Php,
            CodeLanguage::Cpp,
        ]
    }

    /// Human-readable label for menus (e.g. "C#", "C++").
    pub fn label(self) -> &'static str {
        match self {
            CodeLanguage::CSharp => "C#",
            CodeLanguage::Python => "Python",
            CodeLanguage::Rust => "Rust",
            CodeLanguage::JavaScript => "JavaScript",
            CodeLanguage::TypeScript => "TypeScript",
            CodeLanguage::Kotlin => "Kotlin",
            CodeLanguage::Swift => "Swift",
            CodeLanguage::Java => "Java",
            CodeLanguage::Go => "Go",
            CodeLanguage::Php => "PHP",
            CodeLanguage::Cpp => "C++",
        }
    }

    /// File extension for save-as dialogs.
    pub fn extension(self) -> &'static str {
        match self {
            CodeLanguage::CSharp => "cs",
            CodeLanguage::Python => "py",
            CodeLanguage::Rust => "rs",
            CodeLanguage::JavaScript => "js",
            CodeLanguage::TypeScript => "ts",
            CodeLanguage::Kotlin => "kt",
            CodeLanguage::Swift => "swift",
            CodeLanguage::Java => "java",
            CodeLanguage::Go => "go",
            CodeLanguage::Php => "php",
            CodeLanguage::Cpp => "cpp",
        }
    }
}

/// The row exporter only distinguishes numbers, booleans, and text; the
/// finer categories the shared module knows (dates, decimals, binary, JSON)
/// fold into these via [`crate::codegen_types::SqlTypeCategory::coarse`].
type TypeCategory = CoarseCategory;

/// Infers the type bucket from a SQL type name (`"nvarchar(50)"`, `"int"`,
/// `"decimal(10,2)"`, ...). Binary and date/time types intentionally fall
/// into `Text` (see module docs).
fn categorize(data_type: &str) -> TypeCategory {
    codegen_types::categorize(data_type).coarse()
}

/// Rows with the text cells of numeric columns converted to typed numbers.
/// Retained for direct unit testing; `generate` performs the same conversion
/// on the fly without cloning the row matrix.
#[cfg(test)]
fn typed_numeric_rows(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<Vec<CellValue>> {
    let numeric: Vec<bool> = columns
        .iter()
        .map(|col| {
            matches!(
                categorize(&col.data_type),
                TypeCategory::Int | TypeCategory::Float
            )
        })
        .collect();
    if !numeric.iter().any(|flag| *flag) {
        return rows.to_vec();
    }
    rows.iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, value)| match value {
                    CellValue::String(text) if numeric.get(i).copied().unwrap_or(false) => {
                        typed_numeric_cell(text).unwrap_or_else(|| value.clone())
                    }
                    other => other.clone(),
                })
                .collect()
        })
        .collect()
}

/// `text` as an `I64` when it is an integer literal that fits, as a finite
/// `F64` when it is any other plain numeric literal, `None` otherwise.
#[cfg(test)]
fn typed_numeric_cell(text: &str) -> Option<CellValue> {
    let literal = crate::result_cell_format::numeric_literal(text)?;
    if let Ok(n) = literal.parse::<i64>() {
        return Some(CellValue::I64(n));
    }
    literal
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(CellValue::F64)
}

/// Borrowed view of a cell after on-the-fly numeric text coercion (zero clones).
enum ResolvedCell<'a> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(&'a str),
    Bytes(&'a [u8]),
}

#[inline]
fn resolve_cell<'a>(value: &'a CellValue, is_numeric: bool) -> ResolvedCell<'a> {
    match value {
        CellValue::Null => ResolvedCell::Null,
        CellValue::Bool(b) => ResolvedCell::Bool(*b),
        CellValue::I64(n) => ResolvedCell::I64(*n),
        CellValue::F64(v) => ResolvedCell::F64(*v),
        CellValue::Bytes(b) => ResolvedCell::Bytes(b),
        CellValue::String(s) => {
            if is_numeric && let Some(literal) = crate::result_cell_format::numeric_literal(s) {
                if let Ok(n) = literal.parse::<i64>() {
                    return ResolvedCell::I64(n);
                }
                if let Ok(v) = literal.parse::<f64>()
                    && v.is_finite()
                {
                    return ResolvedCell::F64(v);
                }
            }
            ResolvedCell::Str(s)
        }
    }
}

/// A single record field: sanitized identifier, type bucket, nullability, and
/// precomputed numeric flag for on-the-fly numeric text coercion.
struct Field {
    ident: String,
    cat: TypeCategory,
    nullable: bool,
    is_numeric: bool,
}

/// Builds the field list for a result set: unique sanitized identifiers, type
/// buckets, and nullability. A column counts as nullable when declared
/// nullable, when any row actually contains NULL in it, or when any row holds
/// a non-finite float — the literal emitters render NaN/±infinity as the
/// language's null, so the field type has to admit one.
fn fields_for(columns: &[ResultColumn], rows: &[Vec<CellValue>], case: IdentCase) -> Vec<Field> {
    let idents = unique_idents(
        columns
            .iter()
            .map(|col| sanitize_ident(&col.name, case))
            .collect(),
    );
    let mut nullable: Vec<bool> = columns.iter().map(|c| c.nullable).collect();
    let mut unresolved: Vec<usize> = (0..columns.len()).filter(|&i| !nullable[i]).collect();
    if !unresolved.is_empty() {
        for row in rows {
            unresolved.retain(|&i| {
                let needs_null = match row.get(i) {
                    Some(CellValue::Null) | None => true,
                    Some(CellValue::F64(v)) => !v.is_finite(),
                    _ => false,
                };
                if needs_null {
                    nullable[i] = true;
                    false
                } else {
                    true
                }
            });
            if unresolved.is_empty() {
                break;
            }
        }
    }
    columns
        .iter()
        .zip(idents)
        .enumerate()
        .map(|(i, (col, ident))| {
            let cat = categorize(&col.data_type);
            Field {
                ident,
                cat,
                nullable: nullable[i],
                is_numeric: matches!(cat, TypeCategory::Int | TypeCategory::Float),
            }
        })
        .collect()
}

/// Writes a double-quoted C-style escaped string directly into `out`, copying
/// clean slices in bulk. When `escape_dollar` is true (Kotlin, PHP), `$` is
/// escaped as `\$` so interpolated string literals stay plain data.
#[inline]
fn write_quoted_string(out: &mut String, s: &str, escape_dollar: bool) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let repl = match b {
            b'\\' => "\\\\",
            b'"' => "\\\"",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            b'$' if escape_dollar => "\\$",
            _ => continue,
        };
        if i > start {
            out.push_str(&s[start..i]);
        }
        out.push_str(repl);
        start = i + 1;
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

/// Writes a finite float with a guaranteed decimal point (or exponent) so it
/// stays a float literal in languages with separate int/float syntax.
#[inline]
fn write_float_literal(out: &mut String, ryu_buf: &mut ryu::Buffer, v: f64) {
    let s = ryu_buf.format_finite(v);
    out.push_str(s);
    if !s
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'.' | b'e' | b'E'))
    {
        out.push_str(".0");
    }
}

/// Appends a `"0x..."` quoted uppercase hex literal directly into `out`.
#[inline]
fn write_quoted_hex(out: &mut String, bytes: &[u8]) {
    out.push('"');
    crate::result_export::write_hex_prefixed(out, bytes);
    out.push('"');
}

/// Writes a literal shared by C#, JavaScript, TypeScript, Kotlin, Swift, Java,
/// Python, C++, and PHP directly into `out` with zero intermediate allocations.
#[inline]
#[allow(clippy::too_many_arguments)]
fn write_literal(
    out: &mut String,
    cell: ResolvedCell<'_>,
    null_lit: &str,
    true_lit: &str,
    false_lit: &str,
    int_suffix: &str,
    escape_dollar: bool,
    itoa_buf: &mut itoa::Buffer,
    ryu_buf: &mut ryu::Buffer,
) {
    match cell {
        ResolvedCell::Null => out.push_str(null_lit),
        ResolvedCell::Bool(b) => out.push_str(if b { true_lit } else { false_lit }),
        ResolvedCell::I64(n) => {
            out.push_str(itoa_buf.format(n));
            out.push_str(int_suffix);
        }
        ResolvedCell::F64(v) => {
            if v.is_finite() {
                write_float_literal(out, ryu_buf, v);
            } else {
                out.push_str(null_lit);
            }
        }
        ResolvedCell::Str(s) => write_quoted_string(out, s, escape_dollar),
        // Hex bytes (`0x[0-9A-F]*`) never contain `$` or escape characters.
        ResolvedCell::Bytes(b) => write_quoted_hex(out, b),
    }
}

fn estimate_capacity(col_count: usize, row_count: usize) -> usize {
    256 + row_count.saturating_mul(col_count.saturating_mul(20) + 24)
}

/// Generates the full code snippet for `language` from a result set.
/// Returns an empty string when there are no columns.
pub fn generate(
    language: CodeLanguage,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> String {
    if columns.is_empty() {
        return String::new();
    }
    match language {
        CodeLanguage::CSharp => csharp(columns, rows),
        CodeLanguage::Python => python(columns, rows),
        CodeLanguage::Rust => rust(columns, rows),
        CodeLanguage::JavaScript => javascript(columns, rows),
        CodeLanguage::TypeScript => typescript(columns, rows),
        CodeLanguage::Kotlin => kotlin(columns, rows),
        CodeLanguage::Swift => swift(columns, rows),
        CodeLanguage::Java => java(columns, rows),
        CodeLanguage::Go => go(columns, rows),
        CodeLanguage::Php => php(columns, rows),
        CodeLanguage::Cpp => cpp(columns, rows),
    }
}

fn csharp_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "long",
        TypeCategory::Float => "double",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "string",
    }
}

fn csharp(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Pascal);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str("// C# export — record type + data array.\npublic record Row(\n");
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        out.push_str("    ");
        out.push_str(csharp_base_type(f.cat));
        if f.nullable {
            out.push('?');
        }
        out.push(' ');
        out.push_str(&f.ident);
    }
    out.push_str("\n);\n\nvar rows = new Row[]\n{");
    for row in rows {
        out.push_str("\n    new Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "null",
                "true",
                "false",
                "",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("),");
    }
    out.push_str("\n};\n");
    out
}

fn python_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "int",
        TypeCategory::Float => "float",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "str",
    }
}

fn python(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Snake);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "# Python export — dataclass + list of rows.\nfrom dataclasses import dataclass\nfrom typing import Optional\n\n@dataclass\nclass Row:\n",
    );
    for f in &fields {
        out.push_str("    ");
        out.push_str(&f.ident);
        out.push_str(": ");
        if f.nullable {
            out.push_str("Optional[");
            out.push_str(python_base_type(f.cat));
            out.push_str("]\n");
        } else {
            out.push_str(python_base_type(f.cat));
            out.push('\n');
        }
    }
    out.push_str("\nrows = [");
    for row in rows {
        out.push_str("\n    Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push('=');
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "None",
                "True",
                "False",
                "",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("),");
    }
    out.push_str("\n]\n");
    out
}

fn rust_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "i64",
        TypeCategory::Float => "f64",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "String",
    }
}

#[inline]
fn write_rust_literal(
    out: &mut String,
    cell: ResolvedCell<'_>,
    nullable: bool,
    itoa_buf: &mut itoa::Buffer,
    ryu_buf: &mut ryu::Buffer,
) {
    match cell {
        ResolvedCell::Null => {
            out.push_str("None");
            return;
        }
        ResolvedCell::F64(v) if !v.is_finite() => {
            out.push_str("None");
            return;
        }
        _ => {}
    }
    if nullable {
        out.push_str("Some(");
    }
    match cell {
        ResolvedCell::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        ResolvedCell::I64(n) => out.push_str(itoa_buf.format(n)),
        ResolvedCell::F64(v) => write_float_literal(out, ryu_buf, v),
        ResolvedCell::Str(s) => {
            write_quoted_string(out, s, false);
            out.push_str(".to_string()");
        }
        ResolvedCell::Bytes(b) => {
            write_quoted_hex(out, b);
            out.push_str(".to_string()");
        }
        ResolvedCell::Null => unreachable!(),
    }
    if nullable {
        out.push(')');
    }
}

fn rust(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Snake);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "// Rust export — struct + Vec of rows.\n#[derive(Debug, Clone)]\n#[allow(dead_code)]\nstruct Row {\n",
    );
    for f in &fields {
        out.push_str("    ");
        out.push_str(&f.ident);
        out.push_str(": ");
        if f.nullable {
            out.push_str("Option<");
            out.push_str(rust_base_type(f.cat));
            out.push_str(">,\n");
        } else {
            out.push_str(rust_base_type(f.cat));
            out.push_str(",\n");
        }
    }
    out.push_str("}\n\nlet rows = vec![");
    for row in rows {
        out.push_str("\n    Row { ");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(": ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_rust_literal(&mut out, cell, f.nullable, &mut itoa_buf, &mut ryu_buf);
        }
        out.push_str(" },");
    }
    out.push_str("\n];\n");
    out
}

fn js_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int | TypeCategory::Float => "number",
        TypeCategory::Bool => "boolean",
        TypeCategory::Text => "string",
    }
}

fn javascript(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    out.push_str(
        "// JavaScript export — JSDoc-typed record + array.\n/**\n * @typedef {Object} Row\n",
    );
    for f in &fields {
        out.push_str(" * @property {");
        out.push_str(js_base_type(f.cat));
        if f.nullable {
            out.push_str("|null");
        }
        out.push_str("} ");
        out.push_str(&f.ident);
        out.push('\n');
    }
    out.push_str(" */\n\n/** @type {Row[]} */\nconst rows = [");
    write_js_object_rows(&mut out, &fields, rows);
    out
}

fn typescript(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    out.push_str("// TypeScript export — interface + typed array.\ninterface Row {\n");
    for f in &fields {
        out.push_str("  ");
        out.push_str(&f.ident);
        out.push_str(": ");
        out.push_str(js_base_type(f.cat));
        if f.nullable {
            out.push_str(" | null");
        }
        out.push_str(";\n");
    }
    out.push_str("}\n\nconst rows: Row[] = [");
    write_js_object_rows(&mut out, &fields, rows);
    out
}

/// Shared object-literal rows for JavaScript and TypeScript, including the
/// closing `];`.
fn write_js_object_rows(out: &mut String, fields: &[Field], rows: &[Vec<CellValue>]) {
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    for row in rows {
        out.push_str("\n  { ");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(": ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                out,
                cell,
                "null",
                "true",
                "false",
                "",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str(" },");
    }
    out.push_str("\n];\n");
}

fn kotlin_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "Long",
        TypeCategory::Float => "Double",
        TypeCategory::Bool => "Boolean",
        TypeCategory::Text => "String",
    }
}

fn kotlin(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str("// Kotlin export — data class + list.\ndata class Row(\n");
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        out.push_str("    val ");
        out.push_str(&f.ident);
        out.push_str(": ");
        out.push_str(kotlin_base_type(f.cat));
        if f.nullable {
            out.push('?');
        }
    }
    out.push_str("\n)\n\nval rows = listOf(");
    for row in rows {
        out.push_str("\n    Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(" = ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "null",
                "true",
                "false",
                "L",
                true,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("),");
    }
    out.push_str("\n)\n");
    out
}

fn swift_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "Int",
        TypeCategory::Float => "Double",
        TypeCategory::Bool => "Bool",
        TypeCategory::Text => "String",
    }
}

fn swift(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str("// Swift export — struct + array.\nstruct Row {\n");
    for f in &fields {
        out.push_str("    let ");
        out.push_str(&f.ident);
        out.push_str(": ");
        out.push_str(swift_base_type(f.cat));
        if f.nullable {
            out.push('?');
        }
        out.push('\n');
    }
    out.push_str("}\n\nlet rows: [Row] = [");
    for row in rows {
        out.push_str("\n    Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(": ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "nil",
                "true",
                "false",
                "",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("),");
    }
    out.push_str("\n]\n");
    out
}

fn java_type(f: &Field) -> &'static str {
    match f.cat {
        TypeCategory::Int => "Long",
        TypeCategory::Float => "Double",
        TypeCategory::Bool => "Boolean",
        TypeCategory::Text => "String",
    }
}

fn java(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "// Java export — record + List of rows.\nimport java.util.List;\n\npublic class ResultRows {\n    public record Row(",
    );
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(java_type(f));
        out.push(' ');
        out.push_str(&f.ident);
    }
    out.push_str(") {}\n\n    public static final List<Row> ROWS = List.of(");
    // Unlike the other languages' collection literals, Java's method-call
    // argument list rejects a trailing comma.
    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(',');
        }
        out.push_str("\n        new Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "null",
                "true",
                "false",
                "L",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push(')');
    }
    out.push_str("\n    );\n}\n");
    out
}

fn go_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "int64",
        TypeCategory::Float => "float64",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "string",
    }
}

#[inline]
fn write_go_literal(
    out: &mut String,
    cell: ResolvedCell<'_>,
    nullable: bool,
    itoa_buf: &mut itoa::Buffer,
    ryu_buf: &mut ryu::Buffer,
) {
    match cell {
        ResolvedCell::Null => {
            out.push_str("nil");
            return;
        }
        ResolvedCell::F64(v) if !v.is_finite() => {
            out.push_str("nil");
            return;
        }
        _ => {}
    }
    if nullable {
        out.push_str("ptr(");
    }
    match cell {
        ResolvedCell::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        ResolvedCell::I64(n) => out.push_str(itoa_buf.format(n)),
        ResolvedCell::F64(v) => write_float_literal(out, ryu_buf, v),
        ResolvedCell::Str(s) => write_quoted_string(out, s, false),
        ResolvedCell::Bytes(b) => write_quoted_hex(out, b),
        ResolvedCell::Null => unreachable!(),
    }
    if nullable {
        out.push(')');
    }
}

fn go(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Pascal);
    let needs_ptr = fields.iter().any(|f| f.nullable);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "// Go export — struct type + slice of rows.\npackage main\n\ntype Row struct {\n",
    );
    for f in &fields {
        out.push('\t');
        out.push_str(&f.ident);
        out.push(' ');
        if f.nullable {
            out.push('*');
        }
        out.push_str(go_base_type(f.cat));
        out.push('\n');
    }
    out.push_str("}\n");
    if needs_ptr {
        out.push_str("\nfunc ptr[T any](v T) *T { return &v }\n");
    }
    out.push_str("\nvar rows = []Row{");
    for row in rows {
        out.push_str("\n\t{");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(": ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_go_literal(&mut out, cell, f.nullable, &mut itoa_buf, &mut ryu_buf);
        }
        out.push_str("},");
    }
    out.push_str("\n}\n");
    out
}

fn php_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "int",
        TypeCategory::Float => "float",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "string",
    }
}

fn php(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Camel);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "<?php\n// PHP export — class + array of rows (named arguments, PHP 8+).\n\nclass Row {\n    public function __construct(\n",
    );
    for f in &fields {
        out.push_str("        public ");
        if f.nullable {
            out.push('?');
        }
        out.push_str(php_base_type(f.cat));
        out.push_str(" $");
        out.push_str(&f.ident);
        out.push_str(",\n");
    }
    out.push_str("    ) {}\n}\n\n/** @var Row[] */\n$rows = [");
    for row in rows {
        out.push_str("\n    new Row(");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&f.ident);
            out.push_str(": ");
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "null",
                "true",
                "false",
                "",
                true,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("),");
    }
    out.push_str("\n];\n");
    out
}

fn cpp_base_type(cat: TypeCategory) -> &'static str {
    match cat {
        TypeCategory::Int => "int64_t",
        TypeCategory::Float => "double",
        TypeCategory::Bool => "bool",
        TypeCategory::Text => "std::string",
    }
}

fn cpp(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    let fields = fields_for(columns, rows, IdentCase::Snake);
    let mut out = String::with_capacity(estimate_capacity(fields.len(), rows.len()));
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    out.push_str(
        "// C++ export — struct + vector of rows.\n#include <cstdint>\n#include <optional>\n#include <string>\n#include <vector>\n\nstruct Row {\n",
    );
    for f in &fields {
        out.push_str("    ");
        if f.nullable {
            out.push_str("std::optional<");
            out.push_str(cpp_base_type(f.cat));
            out.push('>');
        } else {
            out.push_str(cpp_base_type(f.cat));
        }
        out.push(' ');
        out.push_str(&f.ident);
        out.push_str(";\n");
    }
    out.push_str("};\n\nconst std::vector<Row> rows = {");
    for row in rows {
        out.push_str("\n    {");
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let cell = resolve_cell(row.get(i).unwrap_or(&CellValue::Null), f.is_numeric);
            write_literal(
                &mut out,
                cell,
                "std::nullopt",
                "true",
                "false",
                "",
                false,
                &mut itoa_buf,
                &mut ryu_buf,
            );
        }
        out.push_str("},");
    }
    out.push_str("\n};\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kotlin and PHP double-quoted strings interpolate `$name` / `${expr}`
    /// / `{$expr}`: a database value must stay text in the generated code,
    /// never become an expression that runs when the snippet is compiled or
    /// executed.
    #[test]
    fn interpolating_languages_escape_dollar_signs() {
        let columns = cols(&[("note", "nvarchar(50)", false)]);
        let rows = vec![vec![CellValue::String(
            "${Runtime.getRuntime().exec(\"calc\")} {$x} $y".into(),
        )]];
        let kotlin = generate(CodeLanguage::Kotlin, &columns, &rows);
        assert!(
            kotlin.contains(r#""\${Runtime.getRuntime().exec(\"calc\")} {\$x} \$y""#),
            "{kotlin}"
        );
        let php = generate(CodeLanguage::Php, &columns, &rows);
        assert!(
            php.contains(r#""\${Runtime.getRuntime().exec(\"calc\")} {\$x} \$y""#),
            "{php}"
        );
        // Languages without interpolation keep `$` as-is.
        let java = generate(CodeLanguage::Java, &columns, &rows);
        assert!(java.contains(r#""${Runtime"#), "{java}");
    }

    fn cols(spec: &[(&str, &str, bool)]) -> Vec<ResultColumn> {
        spec.iter()
            .map(|(name, dt, nullable)| ResultColumn {
                name: name.to_string(),
                data_type: dt.to_string(),
                nullable: *nullable,
            })
            .collect()
    }

    fn sample_cols() -> Vec<ResultColumn> {
        cols(&[("id", "int", false), ("name", "varchar(50)", true)])
    }

    fn sample_rows() -> Vec<Vec<CellValue>> {
        vec![
            vec![CellValue::I64(1), CellValue::String("Alice".into())],
            vec![CellValue::I64(2), CellValue::Null],
        ]
    }

    #[test]
    fn code_language_all_has_eleven_entries() {
        assert_eq!(CodeLanguage::all().len(), 11);
        for lang in CodeLanguage::all() {
            assert!(!lang.label().is_empty());
            assert!(!lang.extension().is_empty());
        }
    }

    #[test]
    fn numeric_text_in_numeric_columns_becomes_number_literals() {
        let columns = vec![
            ResultColumn {
                name: "qty".into(),
                data_type: "int".into(),
                nullable: false,
            },
            ResultColumn {
                name: "price".into(),
                data_type: "decimal(10,2)".into(),
                nullable: false,
            },
            ResultColumn {
                name: "sku".into(),
                data_type: "varchar(20)".into(),
                nullable: false,
            },
        ];
        let rows = vec![vec![
            CellValue::String("42".into()),
            CellValue::String("12.50".into()),
            CellValue::String("00123".into()),
        ]];
        let typed = typed_numeric_rows(&columns, &rows);
        assert_eq!(typed[0][0], CellValue::I64(42));
        assert_eq!(typed[0][1], CellValue::F64(12.5));
        assert_eq!(typed[0][2], CellValue::String("00123".into()));
        let out = generate(CodeLanguage::CSharp, &columns, &rows);
        assert!(out.contains("new Row(42, 12.5, \"00123\")"), "{out}");
        let out = generate(CodeLanguage::Python, &columns, &rows);
        assert!(out.contains("qty=42, price=12.5, sku=\"00123\""), "{out}");
        // Text that is not a numeric literal stays a string even in a
        // numeric column.
        let rows = vec![vec![
            CellValue::String("N/A".into()),
            CellValue::String("$1.00".into()),
            CellValue::Null,
        ]];
        let typed = typed_numeric_rows(&columns, &rows);
        assert_eq!(typed[0][0], CellValue::String("N/A".into()));
        assert_eq!(typed[0][1], CellValue::String("$1.00".into()));
    }

    #[test]
    fn categorize_common_sql_types() {
        assert_eq!(categorize("int"), TypeCategory::Int);
        assert_eq!(categorize("bigint"), TypeCategory::Int);
        assert_eq!(categorize("nvarchar(50)"), TypeCategory::Text);
        assert_eq!(categorize("decimal(10,2)"), TypeCategory::Float);
        assert_eq!(categorize("float"), TypeCategory::Float);
        assert_eq!(categorize("bit"), TypeCategory::Bool);
        assert_eq!(categorize("datetime2"), TypeCategory::Text);
        assert_eq!(categorize("varbinary(max)"), TypeCategory::Text);
        assert_eq!(categorize("point"), TypeCategory::Text);
        assert_eq!(categorize(""), TypeCategory::Text);
        assert_eq!(categorize("(unknown)"), TypeCategory::Text);
    }

    #[test]
    fn csharp_emits_record_and_array() {
        let out = generate(CodeLanguage::CSharp, &sample_cols(), &sample_rows());
        assert!(out.contains("public record Row("), "{}", out);
        assert!(out.contains("long Id"), "{}", out);
        assert!(out.contains("string? Name"), "{}", out);
        assert!(out.contains("new Row(1, \"Alice\")"), "{}", out);
        assert!(out.contains("new Row(2, null)"), "{}", out);
    }

    #[test]
    fn python_emits_dataclass_and_list() {
        let out = generate(CodeLanguage::Python, &sample_cols(), &sample_rows());
        assert!(out.contains("@dataclass"), "{}", out);
        assert!(out.contains("class Row:"), "{}", out);
        assert!(out.contains("id: int"), "{}", out);
        assert!(out.contains("name: Optional[str]"), "{}", out);
        assert!(out.contains("Row(id=1, name=\"Alice\")"), "{}", out);
        assert!(out.contains("Row(id=2, name=None)"), "{}", out);
    }

    #[test]
    fn rust_emits_struct_and_vec() {
        let out = generate(CodeLanguage::Rust, &sample_cols(), &sample_rows());
        assert!(out.contains("struct Row {"), "{}", out);
        assert!(out.contains("id: i64,"), "{}", out);
        assert!(out.contains("name: Option<String>,"), "{}", out);
        assert!(
            out.contains("Row { id: 1, name: Some(\"Alice\".to_string()) }"),
            "{}",
            out
        );
        assert!(out.contains("Row { id: 2, name: None }"), "{}", out);
    }

    #[test]
    fn javascript_emits_typedef_and_array() {
        let out = generate(CodeLanguage::JavaScript, &sample_cols(), &sample_rows());
        assert!(out.contains("@typedef {Object} Row"), "{}", out);
        assert!(out.contains("@property {string|null} name"), "{}", out);
        assert!(out.contains("{ id: 1, name: \"Alice\" }"), "{}", out);
        assert!(out.contains("{ id: 2, name: null }"), "{}", out);
    }

    #[test]
    fn typescript_emits_interface_and_array() {
        let out = generate(CodeLanguage::TypeScript, &sample_cols(), &sample_rows());
        assert!(out.contains("interface Row {"), "{}", out);
        assert!(out.contains("id: number;"), "{}", out);
        assert!(out.contains("name: string | null;"), "{}", out);
        assert!(out.contains("const rows: Row[] = ["), "{}", out);
        assert!(out.contains("{ id: 2, name: null }"), "{}", out);
    }

    #[test]
    fn kotlin_emits_data_class() {
        let out = generate(CodeLanguage::Kotlin, &sample_cols(), &sample_rows());
        assert!(out.contains("data class Row("), "{}", out);
        assert!(out.contains("val id: Long"), "{}", out);
        assert!(out.contains("val name: String?"), "{}", out);
        assert!(out.contains("Row(id = 1L, name = \"Alice\")"), "{}", out);
        assert!(out.contains("Row(id = 2L, name = null)"), "{}", out);
    }

    #[test]
    fn swift_emits_struct_and_array() {
        let out = generate(CodeLanguage::Swift, &sample_cols(), &sample_rows());
        assert!(out.contains("struct Row {"), "{}", out);
        assert!(out.contains("let id: Int"), "{}", out);
        assert!(out.contains("let name: String?"), "{}", out);
        assert!(out.contains("Row(id: 1, name: \"Alice\")"), "{}", out);
        assert!(out.contains("Row(id: 2, name: nil)"), "{}", out);
    }

    #[test]
    fn java_emits_record_with_long_literals() {
        let out = generate(CodeLanguage::Java, &sample_cols(), &sample_rows());
        assert!(
            out.contains("public record Row(Long id, String name)"),
            "{}",
            out
        );
        assert!(out.contains("new Row(1L, \"Alice\")"), "{}", out);
        assert!(out.contains("new Row(2L, null)"), "{}", out);
    }

    #[test]
    fn go_emits_struct_slice_and_ptr_helper() {
        let out = generate(CodeLanguage::Go, &sample_cols(), &sample_rows());
        assert!(out.contains("package main"), "{}", out);
        assert!(out.contains("type Row struct {"), "{}", out);
        assert!(out.contains("\tId int64"), "{}", out);
        assert!(out.contains("\tName *string"), "{}", out);
        assert!(
            out.contains("func ptr[T any](v T) *T { return &v }"),
            "{}",
            out
        );
        assert!(out.contains("{Id: 1, Name: ptr(\"Alice\")}"), "{}", out);
        assert!(out.contains("{Id: 2, Name: nil}"), "{}", out);
    }

    #[test]
    fn go_omits_ptr_helper_when_no_nullable_fields() {
        let c = cols(&[("id", "int", false)]);
        let r = vec![vec![CellValue::I64(1)]];
        let out = generate(CodeLanguage::Go, &c, &r);
        assert!(!out.contains("func ptr"), "{}", out);
    }

    #[test]
    fn php_emits_promoted_constructor() {
        let out = generate(CodeLanguage::Php, &sample_cols(), &sample_rows());
        assert!(out.starts_with("<?php"), "{}", out);
        assert!(out.contains("public function __construct("), "{}", out);
        assert!(out.contains("public int $id,"), "{}", out);
        assert!(out.contains("public ?string $name,"), "{}", out);
        assert!(out.contains("new Row(id: 1, name: \"Alice\")"), "{}", out);
        assert!(out.contains("new Row(id: 2, name: null)"), "{}", out);
    }

    #[test]
    fn cpp_emits_optional_struct_and_vector() {
        let out = generate(CodeLanguage::Cpp, &sample_cols(), &sample_rows());
        assert!(out.contains("#include <vector>"), "{}", out);
        assert!(out.contains("int64_t id;"), "{}", out);
        assert!(out.contains("std::optional<std::string> name;"), "{}", out);
        assert!(out.contains("{1, \"Alice\"}"), "{}", out);
        assert!(out.contains("{2, std::nullopt}"), "{}", out);
    }

    #[test]
    fn null_in_non_nullable_column_makes_field_nullable() {
        let c = cols(&[("id", "int", false)]);
        let r = vec![vec![CellValue::Null]];
        let out = generate(CodeLanguage::TypeScript, &c, &r);
        assert!(out.contains("id: number | null;"), "{}", out);
    }

    #[test]
    fn java_rows_have_no_trailing_comma() {
        // Java's List.of(...) is a method call; a trailing comma after the
        // last argument is a syntax error (unlike the other languages'
        // collection literals).
        let out = generate(CodeLanguage::Java, &sample_cols(), &sample_rows());
        assert!(!out.contains("),\n    );"), "{}", out);
        assert!(out.contains(")\n    );"), "{}", out);
    }

    #[test]
    fn non_finite_float_makes_field_nullable() {
        // NaN/infinity render as the language's null, so the field type must
        // admit one even when the column has no NULLs.
        let c = cols(&[("ratio", "float", false)]);
        let r = vec![vec![CellValue::F64(f64::NAN)]];
        let out = generate(CodeLanguage::Rust, &c, &r);
        assert!(out.contains("ratio: Option<f64>,"), "{}", out);
        assert!(out.contains("ratio: None"), "{}", out);
        let out = generate(CodeLanguage::CSharp, &c, &r);
        assert!(out.contains("double? Ratio"), "{}", out);
    }

    #[test]
    fn duplicate_column_names_get_distinct_idents() {
        let c = cols(&[
            ("a b", "int", false),
            ("a_b", "int", false),
            ("a b", "int", false),
        ]);
        let out = generate(CodeLanguage::Python, &c, &[]);
        assert!(out.contains("a_b: int"), "{}", out);
        assert!(out.contains("a_b_2: int"), "{}", out);
        assert!(out.contains("a_b_3: int"), "{}", out);
    }

    #[test]
    fn strings_are_escaped() {
        let c = cols(&[("s", "text", false)]);
        let r = vec![vec![CellValue::String("say \"hi\"\nbye\\".into())]];
        for lang in CodeLanguage::all() {
            let out = generate(*lang, &c, &r);
            assert!(
                out.contains("\\\"hi\\\"\\nbye\\\\"),
                "{} output missing escapes: {}",
                lang.label(),
                out
            );
        }
    }

    #[test]
    fn bool_literals_match_language() {
        let c = cols(&[("b", "bit", false)]);
        let r = vec![vec![CellValue::Bool(true)]];
        assert!(generate(CodeLanguage::Python, &c, &r).contains("b=True"));
        assert!(generate(CodeLanguage::TypeScript, &c, &r).contains("b: true"));
        assert!(generate(CodeLanguage::Swift, &c, &r).contains("b: true"));
    }

    #[test]
    fn empty_columns_yield_empty_output() {
        for lang in CodeLanguage::all() {
            assert_eq!(generate(*lang, &[], &sample_rows()), "");
        }
    }

    #[test]
    fn empty_rows_still_emit_type_and_empty_collection() {
        for lang in CodeLanguage::all() {
            let out = generate(*lang, &sample_cols(), &[]);
            assert!(!out.is_empty(), "{} produced nothing", lang.label());
        }
    }

    #[test]
    fn every_language_produces_nonempty_output() {
        for lang in CodeLanguage::all() {
            let out = generate(*lang, &sample_cols(), &sample_rows());
            assert!(
                out.len() > 40,
                "{} output too short: {:?}",
                lang.label(),
                out
            );
        }
    }
}
