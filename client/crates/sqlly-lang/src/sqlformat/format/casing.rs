//! Casing and identifier policy: the keyword category tables backing
//! `KeywordGroupCasing`, keyword/identifier case transforms, and
//! quote-safety decisions.

use std::cmp::Ordering;
use std::sync::OnceLock;

use crate::sqlformat::prefs::KeywordCase;
use crate::sqlmodel::{Dialect, IdentifierFold, is_reserved_in_dialect};

pub(super) const CAT_CLAUSES: &[&str] = &[
    "by",
    "fetch",
    "first",
    "format",
    "from",
    "group",
    "having",
    "into",
    "limit",
    "next",
    "offset",
    "only",
    "order",
    "output",
    "prewhere",
    "returning",
    "rows",
    "select",
    "settings",
    "where",
    "window",
    "with",
];
pub(super) const CAT_JOINS: &[&str] = &[
    "apply", "cross", "full", "inner", "join", "lateral", "left", "natural", "outer", "right",
];
pub(super) const CAT_SET_OPS: &[&str] = &["except", "intersect", "minus", "union"];
pub(super) const CAT_DML: &[&str] = &[
    "delete", "insert", "matched", "merge", "replace", "set", "update", "values",
];
pub(super) const CAT_DDL: &[&str] = &[
    "alter",
    "change",
    "check",
    "clustered",
    "column",
    "constraint",
    "create",
    "default",
    "domain",
    "drop",
    "extension",
    "foreign",
    "function",
    "identity",
    "index",
    "key",
    "materialized",
    "modify",
    "nonclustered",
    "package",
    "primary",
    "procedure",
    "references",
    "returns",
    "schema",
    "sequence",
    "synonym",
    "table",
    "trigger",
    "unique",
    "view",
];
pub(super) const CAT_TRANSACTION: &[&str] = &["begin", "commit", "rollback", "tran", "transaction"];
pub(super) const CAT_WORD_OPERATORS: &[&str] = &[
    "and", "between", "exists", "glob", "ilike", "in", "is", "like", "not", "or", "regexp",
];

pub(super) const TYPE_WORDS: &[&str] = &[
    "bigint",
    "bigserial",
    "binary",
    "bit",
    "blob",
    "bool",
    "boolean",
    "bytea",
    "char",
    "clob",
    "date",
    "datetime",
    "datetime2",
    "datetimeoffset",
    "decimal",
    "double",
    "float",
    "geography",
    "geometry",
    "image",
    "int",
    "integer",
    "interval",
    "json",
    "jsonb",
    "money",
    "nchar",
    "nclob",
    "ntext",
    "number",
    "numeric",
    "nvarchar",
    "nvarchar2",
    "raw",
    "real",
    "serial",
    "smalldatetime",
    "smallint",
    "smallmoney",
    "text",
    "time",
    "timestamp",
    "timestamptz",
    "tinyint",
    "uniqueidentifier",
    "uuid",
    "varbinary",
    "varchar",
    "varchar2",
    "xml",
];

/// SQL grammar written like a call (`ON CONFLICT (`, `OPTION (`,
/// `ROLLUP(`, `GROUPING SETS (`, `ROW(`, `IDENTITY(1, 1)`, Redshift
/// `SORTKEY(`, Snowflake `FLATTEN(`): system
/// syntax rather than a user's function, so it takes the function casing.
pub(super) const GRAMMAR_CALL_WORDS: &[&str] = &[
    "array",
    "autoincrement",
    "conflict",
    "cube",
    "distkey",
    "flatten",
    "identity",
    "map",
    "match_recognize",
    "option",
    "partition",
    "pivot",
    "rollup",
    "row",
    "sets",
    "sortkey",
    "struct",
    "tablesample",
    "unpivot",
];

/// Fold `s` into ASCII lowercase inside `buf`, returning `None` when `s` is
/// longer than `N` bytes (so it cannot match any shorter ASCII keyword).
#[inline]
pub(super) fn fold_ascii_lower<'b, const N: usize>(
    s: &str,
    buf: &'b mut [u8; N],
) -> Option<&'b str> {
    let bytes = s.as_bytes();
    if bytes.len() > N {
        return None;
    }
    for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

/// Zero-allocation comparison between an already-ASCII-lowercase table entry
/// and `candidate` folded to ASCII lowercase on the fly.
#[inline]
pub(super) fn ascii_cmp_lower(lower_entry: &str, candidate: &str) -> Ordering {
    let eb = lower_entry.as_bytes();
    let cb = candidate.as_bytes();
    let len = eb.len().min(cb.len());
    for i in 0..len {
        let ord = eb[i].cmp(&cb[i].to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    eb.len().cmp(&cb.len())
}

/// Zero-alloc case-insensitive lookup in an ASCII-lowercased, sorted slice.
#[inline]
pub(super) fn word_in_sorted(sorted_lower: &[&str], w: &str) -> bool {
    sorted_lower
        .binary_search_by(|&entry| ascii_cmp_lower(entry, w))
        .is_ok()
}

// ---------------------------------------------------------------------------
// Casing / quoting helpers
// ---------------------------------------------------------------------------

#[inline]
fn write_ascii_upper(out: &mut String, text: &str) {
    if !text.bytes().any(|b| b.is_ascii_lowercase()) {
        out.push_str(text);
    } else {
        out.reserve(text.len());
        for c in text.chars() {
            out.push(c.to_ascii_uppercase());
        }
    }
}

#[inline]
fn write_ascii_lower(out: &mut String, text: &str) {
    if !text.bytes().any(|b| b.is_ascii_uppercase()) {
        out.push_str(text);
    } else {
        out.reserve(text.len());
        for c in text.chars() {
            out.push(c.to_ascii_lowercase());
        }
    }
}

pub(super) fn write_title_case(out: &mut String, text: &str) {
    out.reserve(text.len());
    let mut first = true;
    for c in text.chars() {
        if first {
            out.extend(c.to_uppercase());
            first = false;
        } else {
            out.extend(c.to_lowercase());
        }
    }
}

#[inline]
pub(super) fn write_keyword_case(
    out: &mut String,
    text: &str,
    case: KeywordCase,
    surrounding_upper: bool,
) {
    match case {
        KeywordCase::Uppercase => write_ascii_upper(out, text),
        KeywordCase::Lowercase => write_ascii_lower(out, text),
        KeywordCase::TitleCase => write_title_case(out, text),
        KeywordCase::Preserve => out.push_str(text),
        KeywordCase::MatchSurroundingStyle => {
            if surrounding_upper {
                write_ascii_upper(out, text);
            } else {
                write_ascii_lower(out, text);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    write_title_case(&mut out, text);
    out
}

pub(super) fn plain_identifier_ok(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether stripping the quotes off `"inner"` keeps the identifier resolving
/// to the same object under `dialect`'s case-folding rules.
pub(super) fn safe_to_unquote(inner: &str, dialect: Dialect) -> bool {
    if !plain_identifier_ok(inner) {
        return false;
    }
    // The lexer's keyword table is only the words the parser dispatches on;
    // `[User]`, `[Order]` and `"group"` need the engine's full reserved list.
    if crate::sqllex::dialect_tables::is_keyword(inner, dialect)
        || is_reserved_in_dialect(dialect, inner)
    {
        return false;
    }
    match dialect {
        // Postgres folds unquoted names to lowercase: only already-lowercase
        // quoted names survive unquoting. MySQL table names can be
        // case-sensitive on Linux; be equally conservative.
        Dialect::Postgres | Dialect::MySql => !inner.bytes().any(|b| b.is_ascii_uppercase()),
        // Oracle folds to upper.
        Dialect::Oracle => !inner.bytes().any(|b| b.is_ascii_lowercase()),
        // SQLite and SQL Server (default collation) are case-insensitive.
        Dialect::Sqlite | Dialect::SqlServer => true,
    }
}

fn default_quotes(dialect: Dialect) -> (char, char) {
    match dialect {
        Dialect::SqlServer => ('[', ']'),
        Dialect::MySql => ('`', '`'),
        _ => ('"', '"'),
    }
}

/// Whether the unquoted name `text` is a reserved word that only parses as
/// a name once quoted (`Shared.User` → `Shared.[User]` on SQL Server).
pub(super) fn reserved_needs_quotes(text: &str, dialect: Dialect) -> bool {
    plain_identifier_ok(text) && is_reserved_in_dialect(dialect, text)
}

/// Write the unquoted name `text` quoted directly into `out`, folding case
/// per `dialect` so it still names the same object.
/// `text` must be a plain identifier (no quote characters to escape).
pub(super) fn write_quoted_plain(out: &mut String, text: &str, dialect: Dialect) {
    let (open, close) = default_quotes(dialect);
    out.reserve(text.len() + 2);
    out.push(open);
    match dialect.identifier_fold() {
        IdentifierFold::Lower => write_ascii_lower(out, text),
        IdentifierFold::Upper => write_ascii_upper(out, text),
        IdentifierFold::CaseInsensitive | IdentifierFold::Exact => out.push_str(text),
    }
    out.push(close);
}

/// Words that act as keywords somewhere in some dialect's grammar but that
/// the lexers read as plain names (their keyword tables are deliberately the
/// structural subset parsers dispatch on): statement heads (`MERGE`, `CALL`,
/// `EXPLAIN`, `VACUUM`), window-frame and lock words (`UNBOUNDED`, `SKIP
/// LOCKED`), literal prefixes and units (`DATE '…'`, `INTERVAL '1' DAY`),
/// hint and option names (`MAXDOP`, `WAITFOR DELAY`), and the like.
/// [`is_keyword_anywhere`] adds every dialect's keyword and reserved tables
/// and the built-in type and function names.
const GRAMMAR_WORDS: &[&str] = &[
    "absolute",
    "action",
    "after",
    "always",
    "analyse",
    "analyze",
    "apply",
    "array",
    "at",
    "authorization",
    "before",
    "begin",
    "binary",
    "both",
    "break",
    "btree",
    "call",
    "cascade",
    "cascaded",
    "catalog",
    "chain",
    "checkpoint",
    "close",
    "cluster",
    "clustered",
    "codec",
    "collation",
    "comment",
    "committed",
    "concurrently",
    "conflict",
    "connect",
    "constraints",
    "content",
    "continue",
    "copy",
    "cost",
    "csv",
    "cube",
    "current",
    "cursor",
    "cycle",
    "data",
    "day",
    "days",
    "deallocate",
    "declare",
    "deferrable",
    "deferred",
    "definer",
    "delay",
    "delimiter",
    "depth",
    "describe",
    "dictionary",
    "disable",
    "discard",
    "do",
    "domain",
    "dow",
    "doy",
    "each",
    "enable",
    "encoding",
    "epoch",
    "escape",
    "exclude",
    "excluding",
    "exclusive",
    "exec",
    "execute",
    "explain",
    "extension",
    "extract",
    "filter",
    "final",
    "first",
    "following",
    "format",
    "forward",
    "function",
    "generated",
    "gin",
    "gist",
    "global",
    "granted",
    "groups",
    "handler",
    "hash",
    "hold",
    "hour",
    "hours",
    "identity",
    "if",
    "ignore",
    "ilike",
    "immediate",
    "immutable",
    "include",
    "including",
    "increment",
    "inherit",
    "initially",
    "inout",
    "input",
    "insensitive",
    "instead",
    "interval",
    "invoker",
    "isolation",
    "json",
    "jsonb",
    "key",
    "language",
    "large",
    "last",
    "lateral",
    "leading",
    "level",
    "listen",
    "load",
    "local",
    "location",
    "lock",
    "locked",
    "logged",
    "loop",
    "mapping",
    "match",
    "matched",
    "materialized",
    "maxdop",
    "maxvalue",
    "merge",
    "method",
    "microsecond",
    "microseconds",
    "millisecond",
    "milliseconds",
    "minute",
    "minutes",
    "minvalue",
    "mode",
    "month",
    "months",
    "move",
    "names",
    "next",
    "no",
    "nocheck",
    "nolock",
    "none",
    "nothing",
    "notify",
    "nowait",
    "nulls",
    "object",
    "of",
    "off",
    "offset",
    "oids",
    "only",
    "open",
    "operator",
    "option",
    "options",
    "ordinality",
    "others",
    "out",
    "output",
    "over",
    "overlaps",
    "overriding",
    "owned",
    "owner",
    "parallel",
    "parser",
    "partial",
    "partition",
    "passing",
    "password",
    "percent",
    "pivot",
    "placing",
    "plans",
    "policy",
    "position",
    "pragma",
    "preceding",
    "prepare",
    "prepared",
    "preserve",
    "prewhere",
    "print",
    "prior",
    "privileges",
    "procedural",
    "procedure",
    "program",
    "publication",
    "qualify",
    "quarter",
    "raise",
    "range",
    "read",
    "reassign",
    "recheck",
    "recursive",
    "ref",
    "referencing",
    "refresh",
    "reindex",
    "relative",
    "release",
    "rename",
    "repeat",
    "repeatable",
    "replace",
    "replica",
    "reset",
    "restart",
    "restrict",
    "return",
    "returning",
    "returns",
    "revoke",
    "role",
    "rollup",
    "routine",
    "row",
    "rows",
    "rule",
    "sample",
    "savepoint",
    "schema",
    "scroll",
    "search",
    "second",
    "seconds",
    "security",
    "sequence",
    "serializable",
    "server",
    "session",
    "setof",
    "sets",
    "settings",
    "share",
    "show",
    "signal",
    "similar",
    "simple",
    "skip",
    "snapshot",
    "stable",
    "start",
    "statement",
    "statistics",
    "stdin",
    "stdout",
    "storage",
    "stored",
    "strict",
    "subscription",
    "symmetric",
    "sysdate",
    "system",
    "systimestamp",
    "tables",
    "tablesample",
    "tablespace",
    "temp",
    "template",
    "temporary",
    "throw",
    "ties",
    "time",
    "timestamp",
    "timezone",
    "top",
    "trailing",
    "tran",
    "transaction",
    "transform",
    "treat",
    "trigger",
    "truncate",
    "trusted",
    "ttl",
    "type",
    "types",
    "unbounded",
    "uncommitted",
    "unencrypted",
    "unlisten",
    "unlogged",
    "unpivot",
    "until",
    "upsert",
    "use",
    "vacuum",
    "valid",
    "validate",
    "validator",
    "value",
    "varying",
    "version",
    "view",
    "views",
    "volatile",
    "waitfor",
    "week",
    "while",
    "window",
    "within",
    "without",
    "work",
    "wrapper",
    "write",
    "year",
    "years",
    "zone",
];

fn all_grammar_words() -> &'static [&'static str] {
    static ALL: OnceLock<Vec<&'static str>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut merged =
            Vec::with_capacity(GRAMMAR_WORDS.len() + TYPE_WORDS.len() + GRAMMAR_CALL_WORDS.len());
        merged.extend_from_slice(GRAMMAR_WORDS);
        merged.extend_from_slice(TYPE_WORDS);
        merged.extend_from_slice(GRAMMAR_CALL_WORDS);
        merged.sort_unstable();
        merged.dedup();
        merged
    })
}

/// Whether `word` is a keyword, reserved word, or built-in type or function
/// name in any dialect: a word that, standing bare, may be grammar rather
/// than a name. Quoting such a word turns grammar into a column reference
/// (`[merge] t USING …`, `ROWS BETWEEN "unbounded" …`), so the formatter only
/// adds quotes to one when its position proves it is a name.
pub(super) fn is_keyword_anywhere(word: &str) -> bool {
    use crate::sqlmodel::{is_builtin_function_in_any_dialect, is_builtin_type_in_any_dialect};
    const DIALECTS: [Dialect; 5] = [
        Dialect::SqlServer,
        Dialect::Postgres,
        Dialect::MySql,
        Dialect::Oracle,
        Dialect::Sqlite,
    ];
    word_in_sorted(all_grammar_words(), word)
        || DIALECTS.into_iter().any(|d| {
            crate::sqllex::dialect_tables::is_keyword(word, d) || is_reserved_in_dialect(d, word)
        })
        || is_builtin_type_in_any_dialect(word)
        || is_builtin_function_in_any_dialect(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_tables_are_strictly_sorted_and_lowercase() {
        for table in [
            CAT_CLAUSES,
            CAT_JOINS,
            CAT_SET_OPS,
            CAT_DML,
            CAT_DDL,
            CAT_TRANSACTION,
            CAT_WORD_OPERATORS,
            TYPE_WORDS,
            GRAMMAR_CALL_WORDS,
            GRAMMAR_WORDS,
        ] {
            assert!(
                table.windows(2).all(|w| w[0] < w[1]),
                "table not strictly sorted: {:?}",
                table.windows(2).find(|w| w[0] >= w[1])
            );
            assert!(
                table.iter().all(|w| *w == w.to_ascii_lowercase()),
                "table contains non-lowercase entry"
            );
        }
    }
}
