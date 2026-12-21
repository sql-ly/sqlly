//! Amazon Redshift text: which statements are pure reads, and which would
//! outlive a rolled-back transaction.
//!
//! `BEGIN READ ONLY` is in Redshift's grammar, but AWS does not document that
//! the server then refuses a write, so nothing here relies on it. This screen
//! is the whole defence: a statement passes only when it is recognised as a
//! read, and a function call passes only when the name is a documented
//! built-in without side effects. A user-defined function is refused because
//! a Lambda UDF can do anything.
//!
//! One gap stays open by design. A user can create a function that shares a
//! built-in's name with different argument types, and a name check cannot see
//! which of the two the server picks.

use super::classify::BlockedSpan;
use super::read_only::ReadOnlyViolation;
use super::statements::{Destination, UnitViews, unit_views};
use crate::query::tokenizer::{Token, TokenKind};
use sqlly_core::DatabaseType;

const NOT_A_READ: &str = "it is not a statement SQLly recognises as a pure read on Amazon Redshift";
const CREATES_TABLE: &str = "it creates a table from the query result";
const WRITES_DATA: &str = "it changes data or objects, or writes files to Amazon S3";
const SIDE_EFFECT_CALL: &str = "the function changes the server or another session";
const UNKNOWN_CALL: &str = "it calls a function that is not a known Amazon Redshift built-in, so it could change data or call out to another service";
const UNREADABLE: &str = "the text can be read in more than one way, so it cannot be judged";

/// Functions that act on the server. They are missing from [`READ_FUNCTIONS`]
/// too; naming them gives the refusal a precise reason.
const SIDE_EFFECT_FUNCTIONS: &[&str] = &[
    "PG_CANCEL_BACKEND",
    "PG_TERMINATE_BACKEND",
    "REBOOT_CLUSTER",
    "SET_CONFIG",
];

/// First words of statements that write or change the session.
const WRITE_VERBS: &[&str] = &[
    "ALTER",
    "ANALYZE",
    "ATTACH",
    "CALL",
    "CANCEL",
    "CLOSE",
    "COMMENT",
    "COPY",
    "CREATE",
    "DEALLOCATE",
    "DECLARE",
    "DELETE",
    "DETACH",
    "DROP",
    "EXECUTE",
    "FETCH",
    "GRANT",
    "INSERT",
    "LOCK",
    "MERGE",
    "PREPARE",
    "REFRESH",
    "REVOKE",
    "SET",
    "TRUNCATE",
    "UNLOAD",
    "UPDATE",
    "VACUUM",
];

/// Words that continue an expression after a column name.
const OPERATOR_WORDS: &[&str] = &[
    "AND", "AS", "ASC", "BETWEEN", "DESC", "ILIKE", "IN", "IS", "LIKE", "NOT", "NULLS", "OR",
    "SIMILAR",
];

/// Reserved words that may sit in front of `(` without calling anything. A
/// function cannot carry one of these names unquoted.
const RESERVED_BEFORE_PAREN: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "AS",
    "BETWEEN",
    "CASE",
    "DISTINCT",
    "ELSE",
    "EXCEPT",
    "FROM",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INTERSECT",
    "IS",
    "JOIN",
    "LIKE",
    "LIMIT",
    "MINUS",
    "NOT",
    "OFFSET",
    "ON",
    "OR",
    "SELECT",
    "SIMILAR",
    "SOME",
    "THEN",
    "TO",
    "TOP",
    "UNION",
    "USING",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Words that are clause syntax only after certain words, and could otherwise
/// be the name of a user's function.
const CONTEXTUAL_BEFORE_PAREN: &[(&str, &[&str])] = &[
    ("BY", &["ORDER", "GROUP", "PARTITION"]),
    (
        "EXISTS",
        &[
            "WHERE", "AND", "OR", "NOT", "SELECT", "WHEN", "ON", "HAVING", "QUALIFY", "(", ",",
        ],
    ),
    ("OVER", &[")", "NULLS"]),
    ("SETS", &["GROUPING"]),
    ("VALUES", &["(", "FROM", "JOIN"]),
];

/// Built-in functions and parameterised type names that only compute.
const READ_FUNCTIONS: &[&str] = &[
    // Aggregate and window functions.
    "ANY_VALUE",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BOOL_AND",
    "BOOL_OR",
    "COUNT",
    "CUME_DIST",
    "DENSE_RANK",
    "FIRST_VALUE",
    "LAG",
    "LAST_VALUE",
    "LEAD",
    "LISTAGG",
    "MAX",
    "MEDIAN",
    "MIN",
    "NTH_VALUE",
    "NTILE",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "PERCENT_RANK",
    "RANK",
    "RATIO_TO_REPORT",
    "ROW_NUMBER",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "SUM",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "GROUPING",
    "GROUPING_ID",
    // HyperLogLog.
    "HLL",
    "HLL_CARDINALITY",
    "HLL_COMBINE",
    "HLL_COMBINE_SKETCHES",
    "HLL_CREATE_SKETCH",
    // Arrays and SUPER.
    "ARRAY",
    "ARRAYS_OVERLAP",
    "ARRAY_CONCAT",
    "ARRAY_CONTAINS",
    "ARRAY_DISTINCT",
    "ARRAY_EXCEPT",
    "ARRAY_FLATTEN",
    "ARRAY_INTERSECTION",
    "ARRAY_POSITION",
    "ARRAY_POSITIONS",
    "ARRAY_SORT",
    "ARRAY_UNION",
    "GET_ARRAY_LENGTH",
    "SPLIT_TO_ARRAY",
    "SUBARRAY",
    "OBJECT",
    "OBJECT_TRANSFORM",
    "CAN_JSON_PARSE",
    "IS_VALID_JSON",
    "IS_VALID_JSON_ARRAY",
    "JSON_ARRAY_LENGTH",
    "JSON_EXTRACT_ARRAY_ELEMENT_TEXT",
    "JSON_EXTRACT_PATH_TEXT",
    "JSON_PARSE",
    "JSON_SERIALIZE",
    "JSON_SERIALIZE_TO_VARBYTE",
    "JSON_SIZE",
    "JSON_TYPEOF",
    "IS_ARRAY",
    "IS_BIGINT",
    "IS_BOOLEAN",
    "IS_CHAR",
    "IS_DECIMAL",
    "IS_FLOAT",
    "IS_INTEGER",
    "IS_OBJECT",
    "IS_SCALAR",
    "IS_SMALLINT",
    "IS_VARCHAR",
    "UNNEST",
    // Conditions and conversion.
    "CAST",
    "COALESCE",
    "CONVERT",
    "DECODE",
    "GREATEST",
    "LEAST",
    "NULLIF",
    "NVL",
    "NVL2",
    "TEXT_TO_INT_ALT",
    "TEXT_TO_NUMERIC_ALT",
    "TO_CHAR",
    "TO_DATE",
    "TO_NUMBER",
    "TO_TIMESTAMP",
    "TRY_CAST",
    // Dates.
    "ADD_MONTHS",
    "AGE",
    "CONVERT_TIMEZONE",
    "DATEADD",
    "DATEDIFF",
    "DATE_ADD",
    "DATE_CMP",
    "DATE_CMP_TIMESTAMP",
    "DATE_CMP_TIMESTAMPTZ",
    "DATE_DIFF",
    "DATE_PART",
    "DATE_PART_YEAR",
    "DATE_TRUNC",
    "EXTRACT",
    "GETDATE",
    "INTERVAL_CMP",
    "LAST_DAY",
    "MONTHS_BETWEEN",
    "NEXT_DAY",
    "NOW",
    "SYSDATE",
    "TIMEOFDAY",
    "TIMESTAMPTZ_CMP",
    "TIMESTAMPTZ_CMP_DATE",
    "TIMESTAMPTZ_CMP_TIMESTAMP",
    "TIMESTAMP_CMP",
    "TIMESTAMP_CMP_DATE",
    "TIMESTAMP_CMP_TIMESTAMPTZ",
    "TIMEZONE",
    // Math.
    "ABS",
    "ACOS",
    "ASIN",
    "ATAN",
    "ATAN2",
    "CBRT",
    "CEIL",
    "CEILING",
    "CHECKSUM",
    "COS",
    "COT",
    "DEGREES",
    "DEXP",
    "DLOG1",
    "DLOG10",
    "EXP",
    "FACTORIAL",
    "FLOOR",
    "LN",
    "LOG",
    "MOD",
    "PI",
    "POWER",
    "RADIANS",
    "RANDOM",
    "ROUND",
    "SIGN",
    "SIN",
    "SQRT",
    "TAN",
    "TRUNC",
    // Strings, hashes and bytes.
    "ASCII",
    "BPCHARCMP",
    "BTRIM",
    "BTTEXT_PATTERN_CMP",
    "CHARACTER_LENGTH",
    "CHARINDEX",
    "CHAR_LENGTH",
    "CHR",
    "COLLATE",
    "CONCAT",
    "CRC32",
    "DIFFERENCE",
    "FARMFINGERPRINT64",
    "FNV_HASH",
    "FROM_HEX",
    "FROM_VARBYTE",
    "FUNC_SHA1",
    "GETBIT",
    "INITCAP",
    "LEFT",
    "LEN",
    "LENGTH",
    "LOWER",
    "LPAD",
    "LTRIM",
    "MD5",
    "MURMUR3_32_HASH",
    "OCTETINDEX",
    "OCTET_LENGTH",
    "POSITION",
    "QUOTE_IDENT",
    "QUOTE_LITERAL",
    "REGEXP_COUNT",
    "REGEXP_INSTR",
    "REGEXP_REPLACE",
    "REGEXP_SUBSTR",
    "REPEAT",
    "REPLACE",
    "REPLICATE",
    "REVERSE",
    "RIGHT",
    "RPAD",
    "RTRIM",
    "SHA",
    "SHA1",
    "SHA2",
    "SOUNDEX",
    "SPLIT_PART",
    "STRPOS",
    "STRTOL",
    "SUBSTR",
    "SUBSTRING",
    "TEXTLEN",
    "TO_HEX",
    "TO_VARBYTE",
    "TRANSLATE",
    "TRIM",
    "UPPER",
    // Session and catalog information.
    "CURRENT_DATABASE",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "CURRENT_SETTING",
    "DB_COLLATION",
    "ARRAY_UPPER",
    "FORMAT_TYPE",
    "GENERATE_SERIES",
    "HAS_ASSUMEROLE_PRIVILEGE",
    "HAS_COLUMN_PRIVILEGE",
    "HAS_DATABASE_PRIVILEGE",
    "HAS_FUNCTION_PRIVILEGE",
    "HAS_LANGUAGE_PRIVILEGE",
    "HAS_SCHEMA_PRIVILEGE",
    "HAS_TABLE_PRIVILEGE",
    "LAST_USER_QUERY_ID",
    "OBJ_DESCRIPTION",
    "COL_DESCRIPTION",
    "PG_BACKEND_PID",
    "PG_GET_COLS",
    "PG_GET_CONSTRAINTDEF",
    "PG_GET_EXPR",
    "PG_GET_LATE_BINDING_VIEW_COLS",
    "PG_GET_SESSION_ROLES",
    "PG_GET_USERBYID",
    "PG_GET_VIEWDEF",
    "PG_LAST_COPY_COUNT",
    "PG_LAST_COPY_ID",
    "PG_LAST_QUERY_ID",
    "PG_LAST_UNLOAD_COUNT",
    "PG_LAST_UNLOAD_ID",
    "PG_TABLE_IS_VISIBLE",
    "ROLE_IS_MEMBER_OF",
    "SLICE_NUM",
    "USER_IS_MEMBER_OF",
    "VERSION",
    // Spatial.
    "ADDBBOX",
    "DROPBBOX",
    "GEOMETRYTYPE",
    "H3_BOUNDARY",
    "H3_CENTER",
    "H3_FROMLONGLAT",
    "H3_FROMPOINT",
    "H3_ISVALID",
    "H3_POLYFILL",
    "H3_RESOLUTION",
    "H3_TOCHILDREN",
    "H3_TOPARENT",
    "ST_ADDPOINT",
    "ST_ANGLE",
    "ST_AREA",
    "ST_ASBINARY",
    "ST_ASEWKB",
    "ST_ASEWKT",
    "ST_ASGEOJSON",
    "ST_ASHEXEWKB",
    "ST_ASHEXWKB",
    "ST_ASTEXT",
    "ST_AZIMUTH",
    "ST_BOUNDARY",
    "ST_BUFFER",
    "ST_CENTROID",
    "ST_COLLECT",
    "ST_CONTAINS",
    "ST_CONTAINSPROPERLY",
    "ST_CONVEXHULL",
    "ST_COVEREDBY",
    "ST_COVERS",
    "ST_CROSSES",
    "ST_DIMENSION",
    "ST_DISJOINT",
    "ST_DISTANCE",
    "ST_DISTANCESPHERE",
    "ST_DWITHIN",
    "ST_ENDPOINT",
    "ST_ENVELOPE",
    "ST_EQUALS",
    "ST_EXTERIORRING",
    "ST_FORCE2D",
    "ST_FORCE3D",
    "ST_FORCE3DM",
    "ST_FORCE3DZ",
    "ST_FORCE4D",
    "ST_GEOGFROMTEXT",
    "ST_GEOGFROMWKB",
    "ST_GEOHASH",
    "ST_GEOMETRYN",
    "ST_GEOMETRYTYPE",
    "ST_GEOMFROMEWKB",
    "ST_GEOMFROMEWKT",
    "ST_GEOMFROMGEOHASH",
    "ST_GEOMFROMGEOJSON",
    "ST_GEOMFROMGEOSQUARE",
    "ST_GEOMFROMTEXT",
    "ST_GEOMFROMWKB",
    "ST_GEOSQUARE",
    "ST_INTERIORRINGN",
    "ST_INTERSECTION",
    "ST_INTERSECTS",
    "ST_ISCLOSED",
    "ST_ISCOLLECTION",
    "ST_ISEMPTY",
    "ST_ISPOLYGONCCW",
    "ST_ISPOLYGONCW",
    "ST_ISRING",
    "ST_ISSIMPLE",
    "ST_ISVALID",
    "ST_LENGTH",
    "ST_LENGTH2D",
    "ST_LENGTHSPHERE",
    "ST_LINEFROMMULTIPOINT",
    "ST_LINEINTERPOLATEPOINT",
    "ST_M",
    "ST_MAKEENVELOPE",
    "ST_MAKELINE",
    "ST_MAKEPOINT",
    "ST_MAKEPOLYGON",
    "ST_MEMSIZE",
    "ST_MMAX",
    "ST_MMIN",
    "ST_MULTI",
    "ST_NDIMS",
    "ST_NPOINTS",
    "ST_NRINGS",
    "ST_NUMGEOMETRIES",
    "ST_NUMINTERIORRINGS",
    "ST_NUMPOINTS",
    "ST_PERIMETER",
    "ST_PERIMETER2D",
    "ST_POINT",
    "ST_POINTN",
    "ST_POINTS",
    "ST_POLYGON",
    "ST_REMOVEPOINT",
    "ST_REVERSE",
    "ST_SETPOINT",
    "ST_SETSRID",
    "ST_SIMPLIFY",
    "ST_SRID",
    "ST_STARTPOINT",
    "ST_TOUCHES",
    "ST_TRANSFORM",
    "ST_UNION",
    "ST_WITHIN",
    "ST_X",
    "ST_XMAX",
    "ST_XMIN",
    "ST_Y",
    "ST_YMAX",
    "ST_YMIN",
    "ST_Z",
    "ST_ZMAX",
    "ST_ZMIN",
    "SUPPORTSBBOX",
    // Types that take a length or precision.
    "BPCHAR",
    "CHAR",
    "CHARACTER",
    "DATE",
    "DEC",
    "DECIMAL",
    "FLOAT",
    "NCHAR",
    "NUMERIC",
    "NVARCHAR",
    "TIME",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "TIMETZ",
    "VARBINARY",
    "VARBYTE",
    "VARCHAR",
    "VARYING",
];

/// The first thing in `sql` that is not a pure read, or `None` when every
/// statement is one under every reading the server could apply. Only
/// `SELECT`, `WITH … SELECT`, `SHOW`, `USE` and `EXPLAIN` of a query pass.
pub fn first_violation(sql: &str) -> Option<ReadOnlyViolation> {
    scan(sql, true)
}

/// The first side effect inside a query: `SELECT … INTO`, a writing CTE, or a
/// call to a function that is not a known built-in. Statements of other kinds
/// are left to the caller, which already judges them by their first word.
pub fn first_side_effect(sql: &str) -> Option<ReadOnlyViolation> {
    scan(sql, false)
}

/// Whether `sql` creates, alters, drops, renames, or refreshes an object on
/// Amazon Redshift, so the object explorer and completion catalog should
/// reload. Catches standard DDL verbs (`CREATE`, `ALTER`, `DROP`, `RENAME`),
/// `REFRESH MATERIALIZED VIEW`, and `SELECT … INTO` table creation.
pub fn changes_schema(sql: &str) -> bool {
    for unit in unit_views(sql, Destination::Engine(DatabaseType::Redshift)) {
        let tokens = unit.views.primary().tokens();
        for statement in statements(&tokens) {
            let Some((_, first)) = lead(&statement) else {
                continue;
            };
            let lead_word = upper(first);
            if matches!(lead_word.as_str(), "CREATE" | "ALTER" | "DROP" | "RENAME") {
                return true;
            }
            if lead_word == "REFRESH"
                && statement.get(1).is_some_and(|t| upper(t) == "MATERIALIZED")
                && statement.get(2).is_some_and(|t| upper(t) == "VIEW")
            {
                return true;
            }
            if matches!(lead_word.as_str(), "SELECT" | "WITH") && has_select_into(&statement) {
                return true;
            }
        }
    }
    false
}

fn has_select_into(statement: &[&Token<'_>]) -> bool {
    statement.iter().enumerate().any(|(i, token)| {
        if !is_word(token) || upper(token) != "INTO" {
            return false;
        }
        let prev = i
            .checked_sub(1)
            .map(|p| upper(statement[p]))
            .unwrap_or_default();
        prev != "." && prev != "AS"
    })
}

/// Why rolling back a transaction around `sql` would not undo it, or `None`
/// when a rollback does. `what` names the wrap for the message.
pub fn rollback_hazard(sql: &str, what: &str) -> Option<String> {
    for unit in unit_views(sql, Destination::Engine(DatabaseType::Redshift)) {
        for view in &unit.views.views {
            let tokens = view.tokens();
            for statement in statements(&tokens) {
                if let Some((verb, why)) = escapes_rollback(&statement) {
                    return Some(format!(
                        "the {what} cannot undo {verb} on Amazon Redshift: {why}"
                    ));
                }
            }
        }
    }
    None
}

type Statement<'t, 'a> = Vec<&'t Token<'a>>;

/// The statements of one reading, without whitespace and comments.
fn statements<'t, 'a>(tokens: &'t [Token<'a>]) -> Vec<Statement<'t, 'a>> {
    let mut out = vec![Vec::new()];
    for token in tokens {
        match token.kind {
            TokenKind::Whitespace | TokenKind::Comment => {}
            TokenKind::Symbol if token.text == ";" => out.push(Vec::new()),
            _ => out.last_mut().expect("starts with one entry").push(token),
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

fn is_word(token: &Token<'_>) -> bool {
    matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
}

fn upper(token: &Token<'_>) -> String {
    token.text.to_ascii_uppercase()
}

/// [`upper`] without the brackets the lexer puts around a quoted name.
fn bare_name(token: &Token<'_>) -> String {
    upper(token).trim_matches(['[', ']', ' ']).to_string()
}

fn escapes_rollback(statement: &Statement<'_, '_>) -> Option<(String, &'static str)> {
    let words: Vec<String> = statement.iter().map(|t| upper(t)).collect();
    let word = |i: usize| words.get(i).map_or("", String::as_str);
    let has = |name: &str| words.iter().any(|w| w == name);
    let found = match (word(0), word(1)) {
        ("TRUNCATE", _) => ("TRUNCATE", "it commits the transaction it runs in"),
        ("UNLOAD", _) => ("UNLOAD", "the files it writes to Amazon S3 stay"),
        ("COPY", "JOB") => ("COPY JOB", "the job keeps loading files"),
        ("VACUUM", _) => ("VACUUM", "it runs outside a transaction"),
        ("CANCEL", _) => ("CANCEL", "it stops another session's query"),
        // A procedure can commit or truncate on its own.
        ("CALL", _) => ("CALL", "the procedure can commit on its own"),
        ("ALTER", "TABLE") if has("APPEND") => {
            ("ALTER TABLE APPEND", "it commits as soon as it finishes")
        }
        (
            "CREATE" | "DROP" | "ALTER",
            "DATABASE" | "EXTERNAL" | "DATASHARE" | "MODEL" | "LIBRARY",
        ) => {
            return Some((
                format!("{} {}", word(0), word(1)),
                "it cannot run inside a transaction or it changes something outside the database",
            ));
        }
        ("ALTER" | "DROP", "TABLE" | "SCHEMA") if has("EXTERNAL") || has("PARTITION") => (
            "changes to external tables",
            "the external catalog is not part of the transaction",
        ),
        _ => {
            let (_, call) = statement.iter().enumerate().find(|(i, t)| {
                SIDE_EFFECT_FUNCTIONS.contains(&bare_name(t).as_str()) && is_call(statement, *i)
            })?;
            return Some((
                format!("a call to {}", bare_name(call)),
                "the function acts outside the transaction",
            ));
        }
    };
    Some((found.0.to_string(), found.1))
}

fn scan(sql: &str, reads_only: bool) -> Option<ReadOnlyViolation> {
    for unit in unit_views(sql, Destination::Engine(DatabaseType::Redshift)) {
        if unit.views.ambiguity().is_some() {
            return Some(violation(
                &unit,
                "TEXT",
                UNREADABLE,
                0,
                unit.unit.text.len(),
            ));
        }
        for view in &unit.views.views {
            let tokens = view.tokens();
            for statement in statements(&tokens) {
                let found = if reads_only {
                    statement_violation(&statement)
                } else if starts_query(&statement) {
                    query_violation(&statement)
                } else {
                    None
                };
                if let Some((name, reason, start, end)) = found {
                    return Some(violation(&unit, &name, reason, start, end));
                }
            }
        }
    }
    None
}

fn violation(
    unit: &UnitViews,
    name: &str,
    reason: &'static str,
    start: usize,
    end: usize,
) -> ReadOnlyViolation {
    let (start, end) = unit.map_span(start, end);
    ReadOnlyViolation {
        name: name.to_string(),
        reason,
        span: BlockedSpan { start, end },
    }
}

type Found = (String, &'static str, usize, usize);

fn at(token: &Token<'_>, reason: &'static str) -> Found {
    (upper(token), reason, token.start, token.end)
}

/// The first word, past any opening parentheses.
fn lead<'t, 'a>(statement: &[&'t Token<'a>]) -> Option<(usize, &'t Token<'a>)> {
    statement
        .iter()
        .enumerate()
        .find(|(_, t)| t.text != "(")
        .map(|(i, t)| (i, *t))
}

fn starts_query(statement: &[&Token<'_>]) -> bool {
    lead(statement).is_some_and(|(_, t)| matches!(upper(t).as_str(), "SELECT" | "WITH"))
}

fn statement_violation(statement: &Statement<'_, '_>) -> Option<Found> {
    let Some((index, first)) = lead(statement) else {
        return Some(at(statement[0], NOT_A_READ));
    };
    match upper(first).as_str() {
        "SELECT" | "WITH" => query_violation(statement),
        // EXPLAIN only plans, but a plan of a write is of no use to a
        // read-only caller and would need the same parsing to judge.
        "EXPLAIN" if index == 0 => {
            let verbose = statement.get(1).is_some_and(|t| upper(t) == "VERBOSE");
            let body = &statement[1 + usize::from(verbose)..];
            match lead(body) {
                Some(_) if starts_query(body) => query_violation(body),
                Some((_, token)) => Some(at(token, NOT_A_READ)),
                None => Some(at(first, NOT_A_READ)),
            }
        }
        "SHOW" | "USE" if index == 0 => None,
        verb if WRITE_VERBS.contains(&verb) => Some(at(first, WRITES_DATA)),
        _ => Some(at(first, NOT_A_READ)),
    }
}

/// Judge a `SELECT` or `WITH` statement word by word.
fn query_violation(statement: &[&Token<'_>]) -> Option<Found> {
    for (i, token) in statement.iter().enumerate() {
        if !is_word(token) {
            continue;
        }
        let name = upper(token);
        let previous = i.checked_sub(1).map(|p| statement[p]);
        let previous_text = previous.map(upper).unwrap_or_default();
        let is_path_part = previous_text == ".";
        let is_alias = previous_text == "AS";

        if name == "INTO" && !is_path_part && !is_alias {
            return Some(at(token, CREATES_TABLE));
        }
        // `WITH c AS (…) DELETE FROM t`, `WITH c AS (INSERT …)`. A column that
        // shares the verb's name is followed by an operator, not by a name.
        if matches!(name.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")
            && matches!(previous_text.as_str(), "(" | ")")
            && statement.get(i + 1).is_some_and(|next| {
                is_word(next) && !OPERATOR_WORDS.contains(&upper(next).as_str())
            })
        {
            return Some(at(token, WRITES_DATA));
        }
        if previous_text == "FOR" && matches!(name.as_str(), "UPDATE" | "SHARE") {
            return Some(at(token, WRITES_DATA));
        }
        if is_call(statement, i)
            && let Some(reason) = call_violation(statement, i, &name, &previous_text)
        {
            return Some(at(token, reason));
        }
    }
    None
}

/// A word directly followed by `(`, except the old outer-join mark `(+)`.
fn is_call(statement: &[&Token<'_>], i: usize) -> bool {
    let text = |at: usize| statement.get(at).map_or("", |t| t.text);
    text(i + 1) == "(" && !(text(i + 2) == "+" && text(i + 3) == ")")
}

fn call_violation(
    statement: &[&Token<'_>],
    i: usize,
    name: &str,
    previous: &str,
) -> Option<&'static str> {
    // The word scanner is ASCII only. A letter it split off (`évil(`) would
    // leave a shorter, innocent-looking name.
    if i > 0 && statement[i - 1].end == statement[i].start && !statement[i - 1].text.is_ascii() {
        return Some(UNKNOWN_CALL);
    }
    let name = match name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
        Some(_) if names_columns(statement, i, previous) => return None,
        // Quoted spellings are case-sensitive and rare; refuse them all.
        Some(inner) => {
            return Some(if SIDE_EFFECT_FUNCTIONS.contains(&inner.trim()) {
                SIDE_EFFECT_CALL
            } else {
                UNKNOWN_CALL
            });
        }
        None => name,
    };
    if SIDE_EFFECT_FUNCTIONS.contains(&name) {
        return Some(SIDE_EFFECT_CALL);
    }
    if previous == "." {
        let schema = i.checked_sub(2).map(|s| upper(statement[s]));
        let deeper = i.checked_sub(3).is_some_and(|s| statement[s].text == ".");
        let builtin = schema.as_deref() == Some("PG_CATALOG") && !deeper;
        return (!(builtin && READ_FUNCTIONS.contains(&name))).then_some(UNKNOWN_CALL);
    }
    if RESERVED_BEFORE_PAREN.contains(&name) || READ_FUNCTIONS.contains(&name) {
        return None;
    }
    let clause = CONTEXTUAL_BEFORE_PAREN
        .iter()
        .any(|(word, after)| *word == name && after.contains(&previous));
    if clause || names_columns(statement, i, previous) {
        return None;
    }
    Some(UNKNOWN_CALL)
}

/// Whether the word at `i` is an alias or CTE name whose parentheses list
/// columns: `AS t(a, b)`, `FROM (SELECT …) t(a)`, `WITH c(a) AS (…)`.
fn names_columns(statement: &[&Token<'_>], i: usize, previous: &str) -> bool {
    if previous == "AS" {
        return true;
    }
    let text = |at: usize| statement.get(at).map(|t| upper(t)).unwrap_or_default();
    if matches!(previous, "WITH" | "RECURSIVE" | ",") {
        return closing(statement, i + 1)
            .is_some_and(|end| text(end + 1) == "AS" && text(end + 2) == "(");
    }
    if previous == ")"
        && let Some(open) = opening(statement, i - 1)
    {
        let before = open.checked_sub(1).map(text).unwrap_or_default();
        return matches!(before.as_str(), "FROM" | "JOIN" | ",")
            && matches!(text(open + 1).as_str(), "SELECT" | "WITH" | "VALUES" | "(");
    }
    false
}

fn closing(statement: &[&Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, token) in statement.iter().enumerate().skip(open) {
        match token.text {
            "(" => depth += 1,
            ")" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn opening(statement: &[&Token<'_>], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for i in (0..=close).rev() {
        match statement[i].text {
            ")" => depth += 1,
            "(" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(sql: &str) -> ReadOnlyViolation {
        first_violation(sql).unwrap_or_else(|| panic!("should be refused: {sql}"))
    }

    #[test]
    fn word_lists_are_uppercase_and_unique() {
        for list in [
            READ_FUNCTIONS,
            RESERVED_BEFORE_PAREN,
            WRITE_VERBS,
            SIDE_EFFECT_FUNCTIONS,
        ] {
            let mut seen = std::collections::HashSet::new();
            for word in list {
                assert_eq!(*word, word.to_ascii_uppercase());
                assert!(seen.insert(word), "{word} is listed twice");
            }
        }
        for word in SIDE_EFFECT_FUNCTIONS {
            assert!(!READ_FUNCTIONS.contains(word), "{word}");
        }
    }

    #[test]
    fn reads_pass() {
        for sql in [
            "select 1",
            "SELECT count(*), max(a)::varchar(20) FROM t WHERE b IN (1, 2) AND NOT (c = 1)",
            "with c(a, b) as (select 1, 2), d as (select 3) select * from c, d",
            "with recursive c(a) as (select 1 union all select a + 1 from c) select * from c",
            "select * from (select 1, 2) t(a, b)",
            "select * from (select 1) as \"T\"(a)",
            "select row_number() over (partition by a order by b) from t",
            "select lag(a) ignore nulls over (order by b) from t",
            "select listagg(a, ',') within group (order by a) from t",
            "select a.x from a, b where a.x = b.y (+)",
            "select pg_catalog.version()",
            "select t.update, count(*) from t group by grouping sets ((a), (b))",
            "select count(comment), (update) from t where (delete is null)",
            "select 'drop table t', \"delete\" from t",
            "select cast(a as decimal(10, 2)), exists (select 1) from t where (a) > 1",
            "show tables from schema dev.public",
            "use dev",
            "explain verbose select * from t",
            "(select 1) union all (select 2)",
            "select date '2020-01-01', sysdate, current_user;",
            "select c.c_orders[0].o_orderkey from customers c",
        ] {
            let found = first_violation(sql);
            assert!(found.is_none(), "{sql}: {found:?}");
        }
    }

    #[test]
    fn statements_with_side_effects_are_refused() {
        for sql in [
            "unload ('select 1') to 's3://b/k' iam_role default",
            "copy t from 's3://b/k' iam_role default",
            "insert into t values (1)",
            "update t set a = 1",
            "delete from t",
            "truncate t",
            "merge into t using s on t.a = s.a remove duplicates",
            "call p()",
            "create table t (a int)",
            "create temp table t as select 1",
            "refresh materialized view m",
            "vacuum",
            "analyze t",
            "set search_path to x",
            "reset all",
            "begin",
            "commit",
            "cancel 123",
            "lock t",
            "prepare p as select 1",
            "execute p",
            "declare c cursor for select 1",
            "fetch 10 from c",
            "grant select on t to u",
            "do something",
            "explain insert into t values (1)",
            "explain",
            "()",
        ] {
            refused(sql);
        }
    }

    #[test]
    fn writes_hidden_in_queries_are_refused() {
        for sql in [
            "select * into t2 from t",
            "select 1 /* a */ INTO/**/t2",
            "with c as (select 1) delete from t using c",
            "with c as (insert into t values (1)) select 1",
            "select 1; drop table t",
            "select 1;;\n-- note\ndrop table t",
            "select 'a'';' ; drop table t --'",
            "select 1 from t for update",
        ] {
            refused(sql);
        }
    }

    #[test]
    fn readings_that_disagree_are_judged_by_the_worst_one() {
        for sql in [
            r"select 'a\'; drop table t; --'",
            "select 1 /* a /* b */ ; drop table t /* c */ */",
            "select 1 -- x\r; drop table t",
            "select 'never closed",
            "select 1\0; drop table t",
        ] {
            refused(sql);
        }
    }

    #[test]
    fn only_known_builtins_may_be_called() {
        for sql in [
            "select f_lambda(a) from t",
            "select public.upper('x')",
            "select dev.pg_catalog.upper('x')",
            "select \"upper\"('x')",
            "select \"pg_terminate_backend\"(1)",
            "select PG_TERMINATE_BACKEND /* x */ (123)",
            "select pg_catalog.pg_cancel_backend(123)",
            "select set_config('a', 'b', false)",
            "select éupper('x')",
            "select filter(1)",
            "select over(1)",
            "select sets(1)",
            "select values(1)",
            "select escape(1)",
            "select distinct on (a) f_evil(b) from t",
            "select 1, f_evil(a) as x from t",
            "select * from f_evil(1)",
            "select * from t where a = 1 and f_evil(a)",
            "explain select f_evil(1)",
        ] {
            refused(sql);
        }
        assert_eq!(
            refused("select pg_terminate_backend(1)").reason,
            SIDE_EFFECT_CALL
        );
    }

    #[test]
    fn the_span_points_into_the_source_text() {
        let sql = "select 1;\n  select f_evil(2)";
        let found = refused(sql);
        assert_eq!(&sql[found.span.start..found.span.end], "f_evil");
        assert_eq!(found.name, "F_EVIL");
    }

    #[test]
    fn side_effect_scan_leaves_other_statements_to_the_caller() {
        assert!(first_side_effect("insert into t values (1)").is_none());
        assert!(first_side_effect("set a to b").is_none());
        assert!(first_side_effect("select f_evil(1)").is_some());
        assert!(first_side_effect("select 1 into t").is_some());
    }

    #[test]
    fn rollback_hazards_name_the_statement() {
        for (sql, verb) in [
            ("truncate table t", "TRUNCATE"),
            ("select 1; unload ('select 1') to 's3://b'", "UNLOAD"),
            ("alter table a append from b", "ALTER TABLE APPEND"),
            ("call p()", "CALL"),
            ("create database d", "CREATE DATABASE"),
            ("create external table s.t (a int)", "CREATE EXTERNAL"),
            ("select pg_terminate_backend(1)", "PG_TERMINATE_BACKEND"),
        ] {
            let text = rollback_hazard(sql, "rollback wrap").unwrap_or_else(|| panic!("{sql}"));
            assert!(text.contains(verb), "{sql}: {text}");
        }
        for sql in [
            "insert into t values (1)",
            "update t set a = upper(b)",
            "create table t (a varchar(10))",
            "drop table t",
            "select count(*) from t",
        ] {
            assert_eq!(rollback_hazard(sql, "rollback wrap"), None, "{sql}");
        }
    }

    #[test]
    fn schema_changes_detect_ddl_select_into_and_refresh_mv() {
        use super::super::classify::changes_schema_for;
        for sql in [
            "CREATE TABLE t (a INT)",
            "ALTER TABLE t ADD COLUMN b INT",
            "DROP TABLE t",
            "RENAME TABLE t TO t2",
            "SELECT * INTO new_table FROM existing_table",
            "WITH cte AS (SELECT 1 AS x) SELECT x INTO new_table FROM cte",
            "REFRESH MATERIALIZED VIEW mv_daily_sales",
            "SELECT 1; REFRESH MATERIALIZED VIEW mv_sales",
        ] {
            assert!(changes_schema(sql), "expected schema change: {sql}");
            assert!(
                changes_schema_for(DatabaseType::Redshift, sql),
                "expected changes_schema_for(Redshift): {sql}"
            );
        }
        for sql in [
            "SELECT * FROM t",
            "SELECT t.into FROM t",
            "SELECT 1 AS into",
            "INSERT INTO t VALUES (1)",
            "SELECT 'CREATE TABLE t (a INT)'",
            "SELECT 'SELECT * INTO t2 FROM t'",
        ] {
            assert!(!changes_schema(sql), "unexpected schema change: {sql}");
            assert!(
                !changes_schema_for(DatabaseType::Redshift, sql),
                "unexpected changes_schema_for(Redshift): {sql}"
            );
        }
    }
}
