//! Casing and identifier policy: the keyword category tables backing
//! `KeywordGroupCasing`, keyword/identifier case transforms, and
//! quote-safety decisions.

use crate::sqlformat::prefs::KeywordCase;
use crate::sqlmodel::{Dialect, IdentifierFold, is_reserved_in_dialect};

pub(super) const CAT_CLAUSES: &[&str] = &[
    "select",
    "from",
    "where",
    "group",
    "by",
    "having",
    "order",
    "limit",
    "offset",
    "fetch",
    "first",
    "next",
    "rows",
    "only",
    "into",
    "with",
    "window",
    "returning",
    "output",
];
pub(super) const CAT_JOINS: &[&str] = &[
    "join", "inner", "left", "right", "full", "outer", "cross", "apply", "lateral", "natural",
];
pub(super) const CAT_SET_OPS: &[&str] = &["union", "intersect", "except", "minus"];
pub(super) const CAT_DML: &[&str] = &[
    "insert", "update", "delete", "merge", "values", "set", "replace", "matched",
];
pub(super) const CAT_DDL: &[&str] = &[
    "create",
    "alter",
    "drop",
    "table",
    "view",
    "index",
    "constraint",
    "primary",
    "foreign",
    "key",
    "references",
    "unique",
    "check",
    "default",
    "identity",
    "clustered",
    "nonclustered",
    "sequence",
    "trigger",
    "schema",
    "domain",
    "extension",
    "materialized",
    "synonym",
    "package",
    "procedure",
    "function",
    "returns",
    "modify",
    "change",
    "column",
];
pub(super) const CAT_TRANSACTION: &[&str] = &["begin", "commit", "rollback", "tran", "transaction"];
pub(super) const CAT_WORD_OPERATORS: &[&str] = &[
    "and", "or", "not", "in", "between", "like", "ilike", "is", "exists", "glob", "regexp",
];

pub(super) const TYPE_WORDS: &[&str] = &[
    "int",
    "integer",
    "bigint",
    "smallint",
    "tinyint",
    "bit",
    "bool",
    "boolean",
    "decimal",
    "numeric",
    "float",
    "real",
    "double",
    "money",
    "smallmoney",
    "char",
    "nchar",
    "varchar",
    "nvarchar",
    "text",
    "ntext",
    "date",
    "time",
    "datetime",
    "datetime2",
    "smalldatetime",
    "datetimeoffset",
    "timestamp",
    "timestamptz",
    "interval",
    "uuid",
    "uniqueidentifier",
    "binary",
    "varbinary",
    "image",
    "blob",
    "clob",
    "nclob",
    "json",
    "jsonb",
    "xml",
    "geography",
    "geometry",
    "serial",
    "bigserial",
    "number",
    "varchar2",
    "nvarchar2",
    "raw",
    "bytea",
];

/// SQL grammar written like a call (`ON CONFLICT (`, `OPTION (`,
/// `ROLLUP(`, `GROUPING SETS (`, `ROW(`, `IDENTITY(1, 1)`, Redshift
/// `SORTKEY(`, Snowflake `FLATTEN(`): system
/// syntax rather than a user's function, so it takes the function casing.
pub(super) const GRAMMAR_CALL_WORDS: &[&str] = &[
    "conflict",
    "option",
    "tablesample",
    "pivot",
    "unpivot",
    "match_recognize",
    "partition",
    "rollup",
    "cube",
    "sets",
    "row",
    "array",
    "struct",
    "map",
    "flatten",
    "identity",
    "autoincrement",
    "sortkey",
    "distkey",
];

pub(super) fn word_in(list: &[&str], w: &str) -> bool {
    list.iter().any(|x| w.eq_ignore_ascii_case(x))
}

// ---------------------------------------------------------------------------
// Casing / quoting helpers
// ---------------------------------------------------------------------------

pub(super) fn apply_keyword_case(text: &str, case: KeywordCase, surrounding_upper: bool) -> String {
    match case {
        KeywordCase::Uppercase => text.to_ascii_uppercase(),
        KeywordCase::Lowercase => text.to_ascii_lowercase(),
        KeywordCase::TitleCase => title_case(text),
        KeywordCase::Preserve => text.to_string(),
        KeywordCase::MatchSurroundingStyle => {
            if surrounding_upper {
                text.to_ascii_uppercase()
            } else {
                text.to_ascii_lowercase()
            }
        }
    }
}

pub(super) fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for c in text.chars() {
        if first {
            out.extend(c.to_uppercase());
            first = false;
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

pub(super) fn plain_identifier_ok(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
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
        Dialect::Postgres | Dialect::MySql => inner == inner.to_ascii_lowercase(),
        // Oracle folds to upper.
        Dialect::Oracle => inner == inner.to_ascii_uppercase(),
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

/// The unquoted name `text` quoted so it still names the same object:
/// engines that fold unquoted names (Postgres lower, Oracle upper) get the
/// folded spelling inside the quotes, since `"Orders"` is not `Orders` there.
/// `text` must be a plain identifier (no quote characters to escape).
pub(super) fn quote_plain(text: &str, dialect: Dialect) -> String {
    let (open, close) = default_quotes(dialect);
    let inner = match dialect.identifier_fold() {
        IdentifierFold::Lower => text.to_ascii_lowercase(),
        IdentifierFold::Upper => text.to_ascii_uppercase(),
        IdentifierFold::CaseInsensitive | IdentifierFold::Exact => text.to_string(),
    };
    format!("{open}{inner}{close}")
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
    "first",
    "following",
    "format",
    "forward",
    "function",
    "generated",
    "gist",
    "gin",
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
    "print",
    "prior",
    "privileges",
    "procedural",
    "procedure",
    "program",
    "publication",
    "qualify",
    "quarter",
    "range",
    "raise",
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
    word_in(GRAMMAR_WORDS, word)
        || word_in(TYPE_WORDS, word)
        || word_in(GRAMMAR_CALL_WORDS, word)
        || DIALECTS.into_iter().any(|d| {
            crate::sqllex::dialect_tables::is_keyword(word, d) || is_reserved_in_dialect(d, word)
        })
        || is_builtin_type_in_any_dialect(word)
        || is_builtin_function_in_any_dialect(word)
}
