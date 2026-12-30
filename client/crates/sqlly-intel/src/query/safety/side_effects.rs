//! What a read-shaped statement can still do: T-SQL verbs that follow it
//! without a separator, functions that write or administer when called, and
//! functions that run SQL handed to them as text.
//!
//! Words are judged by position, not by name alone, because people name
//! columns `open`, `kill` and `schedule`. A function counts only when it is
//! called. A T-SQL verb counts only bare: these words are reserved on SQL
//! Server, where a column of that name has to be written in brackets.
//!
//! The function lists cannot name what someone defined themselves. A
//! connection that must not write needs a login that cannot, or the
//! database's own read-only mode (`read_only`).

use super::classify::{BlockedSpan, DangerousArtifact, classify, is_mutating_keyword};
use super::read_only::pg_acts_in_read_only;
use super::statements::Destination;
use crate::query::tokenizer::{Token, TokenKind};
use sqlly_lang::seclex::{LexEngine, View};

/// What [`first_side_effect`] found.
pub(super) enum SideEffect {
    /// A statement verb, by name.
    Verb(DangerousArtifact),
    /// A function or package.
    Function(DangerousArtifact),
}

/// Reserved T-SQL words that start a statement of their own and are not in
/// the tokenizer's keyword table.
const TSQL_VERBS: &[&str] = &[
    "BULK",
    "CHECKPOINT",
    "CLOSE",
    "DEALLOCATE",
    "DUMP",
    "GOTO",
    "KILL",
    "LOAD",
    "OPEN",
    "RAISERROR",
    "RECONFIGURE",
    "REVERT",
    "SAVE",
    "SETUSER",
    "SHUTDOWN",
    "UPDATETEXT",
    "WAITFOR",
    "WHILE",
    "WRITETEXT",
];

/// The ones worth refusing in text whose engine is not known, where the
/// others are far more often a column.
const TSQL_VERBS_ANYWHERE: &[&str] = &[
    "KILL",
    "RECONFIGURE",
    "SHUTDOWN",
    "UPDATETEXT",
    "WAITFOR",
    "WRITETEXT",
];

/// PostgreSQL functions that change data or the server, besides those a
/// read-only transaction does not stop ([`pg_acts_in_read_only`]).
const PG_FUNCTIONS: &[&str] = &[
    "ALTER_DISTRIBUTED_TABLE",
    "ALTER_GRAPH",
    "ALTER_TABLE_SET_ACCESS_METHOD",
    "BRIN_DESUMMARIZE_RANGE",
    "BRIN_SUMMARIZE_NEW_VALUES",
    "BRIN_SUMMARIZE_RANGE",
    "CITUS_ACTIVATE_NODE",
    "CITUS_ADD_INACTIVE_NODE",
    "CITUS_ADD_LOCAL_TABLE_TO_METADATA",
    "CITUS_ADD_NODE",
    "CITUS_ADD_REBALANCE_STRATEGY",
    "CITUS_ADD_SECONDARY_NODE",
    "CITUS_COPY_SHARD_PLACEMENT",
    "CITUS_CREATE_RESTORE_POINT",
    "CITUS_DISABLE_NODE",
    "CITUS_DRAIN_NODE",
    "CITUS_MOVE_SHARD_PLACEMENT",
    "CITUS_REBALANCE_START",
    "CITUS_REBALANCE_STOP",
    "CITUS_REMOVE_NODE",
    "CITUS_SCHEMA_DISTRIBUTE",
    "CITUS_SCHEMA_MOVE",
    "CITUS_SCHEMA_UNDISTRIBUTE",
    "CITUS_SET_COORDINATOR_HOST",
    "CITUS_SET_DEFAULT_REBALANCE_STRATEGY",
    "CITUS_SET_NODE_PROPERTY",
    "CITUS_SPLIT_SHARD_BY_SPLIT_POINTS",
    "CITUS_UPDATE_NODE",
    "CREATE_DISTRIBUTED_FUNCTION",
    "CREATE_DISTRIBUTED_TABLE",
    "CREATE_DISTRIBUTED_TABLE_CONCURRENTLY",
    "CREATE_ELABEL",
    "CREATE_GRAPH",
    "CREATE_REFERENCE_TABLE",
    "CREATE_VLABEL",
    "DROP_GRAPH",
    "DROP_LABEL",
    "GIN_CLEAN_PENDING_LIST",
    "HEAP_FORCE_FREEZE",
    "HEAP_FORCE_KILL",
    "HTTP_DELETE",
    "HTTP_PATCH",
    "HTTP_POST",
    "HTTP_PUT",
    "ISOLATE_TENANT_TO_NEW_SHARD",
    "LOWRITE",
    "LO_CREAT",
    "LO_CREATE",
    "LO_FROM_BYTEA",
    "LO_PUT",
    "LO_TRUNCATE",
    "LO_TRUNCATE64",
    "MASTER_ACTIVATE_NODE",
    "MASTER_ADD_INACTIVE_NODE",
    "MASTER_ADD_NODE",
    "MASTER_ADD_SECONDARY_NODE",
    "MASTER_COPY_SHARD_PLACEMENT",
    "MASTER_DISABLE_NODE",
    "MASTER_DRAIN_NODE",
    "MASTER_MOVE_SHARD_PLACEMENT",
    "MASTER_REMOVE_NODE",
    "MASTER_RUN_ON_WORKER",
    "MASTER_SET_NODE_PROPERTY",
    "MASTER_UPDATE_NODE",
    "NEXTVAL",
    "PG_CLEAR_ATTRIBUTE_STATS",
    "PG_CLEAR_RELATION_STATS",
    "PG_IMPORT_SYSTEM_COLLATIONS",
    "PG_RESTORE_ATTRIBUTE_STATS",
    "PG_RESTORE_RELATION_STATS",
    "PG_SET_ATTRIBUTE_STATS",
    "PG_SET_RELATION_STATS",
    "PG_TRUNCATE_VISIBILITY_MAP",
    "QUERY_EXPORT_TO_S3",
    "REBALANCE_TABLE_SHARDS",
    "REPLICATE_TABLE_SHARDS",
    "RUN_COMMAND_ON_ALL_NODES",
    "RUN_COMMAND_ON_COLOCATED_PLACEMENTS",
    "RUN_COMMAND_ON_COORDINATOR",
    "RUN_COMMAND_ON_PLACEMENTS",
    "RUN_COMMAND_ON_SHARDS",
    "RUN_COMMAND_ON_WORKERS",
    "SETVAL",
    "START_METADATA_SYNC_TO_ALL_NODES",
    "START_METADATA_SYNC_TO_NODE",
    "STOP_METADATA_SYNC_TO_NODE",
    "TABLE_IMPORT_FROM_S3",
    "TRUNCATE_LOCAL_DATA_AFTER_DISTRIBUTING_TABLE",
    "UNDISTRIBUTE_TABLE",
    "UPDATE_DISTRIBUTED_TABLE_COLOCATION",
];

/// Functions whose bare name is an everyday word, by schema. Called without
/// a schema they count too, since `search_path` can lead to this one.
const PG_SCHEMA_FUNCTIONS: &[(&str, &str)] = &[
    ("AWS_LAMBDA", "INVOKE"),
    ("CRON", "ALTER_JOB"),
    ("CRON", "SCHEDULE"),
    ("CRON", "SCHEDULE_IN_DATABASE"),
    ("CRON", "UNSCHEDULE"),
    ("NET", "HTTP_DELETE"),
    ("NET", "HTTP_GET"),
    ("NET", "HTTP_POST"),
];

/// Functions that run a query given as text, and which arguments hold one.
pub(super) const PG_TEXT_QUERIES: &[(&str, &[usize])] = &[
    ("CROSSTAB", &[0, 1]),
    ("CROSSTAB2", &[0]),
    ("CROSSTAB3", &[0]),
    ("CROSSTAB4", &[0]),
    ("QUERY_TO_XML", &[0]),
    ("QUERY_TO_XMLSCHEMA", &[0]),
    ("QUERY_TO_XML_AND_XMLSCHEMA", &[0]),
    ("TS_STAT", &[0]),
];

const MYSQL_FUNCTIONS: &[&str] = &[
    "GET_LOCK",
    "KEYRING_KEY_GENERATE",
    "KEYRING_KEY_REMOVE",
    "KEYRING_KEY_STORE",
    "NEXTVAL",
    "RELEASE_ALL_LOCKS",
    "RELEASE_LOCK",
    "SETVAL",
    "SYS_EVAL",
    "SYS_EXEC",
];

const MYSQL_PREFIXES: &[&str] = &[
    "ASYNCHRONOUS_CONNECTION_FAILOVER_",
    "AUDIT_LOG_",
    "GROUP_REPLICATION_",
    "VERSION_TOKENS_",
];

const DUCKDB_FUNCTIONS: &[&str] = &[
    "CHECKPOINT",
    "FORCE_CHECKPOINT",
    "MYSQL_EXECUTE",
    "MYSQL_QUERY",
    "NEXTVAL",
    "POSTGRES_EXECUTE",
    "POSTGRES_QUERY",
];

const CLICKHOUSE_FUNCTIONS: &[&str] = &["EXECUTABLE", "GENERATESERIALID"];

/// Oracle packages and types that reach the network, the file system or
/// other sessions from inside a query.
const ORACLE_PACKAGES: &[&str] = &[
    "DBMS_JOB",
    "DBMS_LDAP",
    "DBMS_LOCK",
    "DBMS_PIPE",
    "DBMS_SCHEDULER",
    "DBMS_SQL",
    "HTTPURITYPE",
    "UTL_FILE",
    "UTL_HTTP",
    "UTL_INADDR",
    "UTL_MAIL",
    "UTL_SMTP",
    "UTL_TCP",
];

/// How deep SQL inside SQL text is followed before it is refused.
pub(super) const MAX_DEPTH: usize = 4;

/// The first thing in one reading of a unit that acts although every
/// statement reads. `text` is what `view` is a reading of.
pub(super) fn first_side_effect(
    text: &str,
    view: &View,
    dest: Destination,
    depth: usize,
) -> Option<SideEffect> {
    let all = view.tokens();
    let tokens: Vec<&Token<'_>> = all
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    for (i, token) in tokens.iter().enumerate() {
        if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword) {
            continue;
        }
        let found = |name: String| DangerousArtifact {
            name,
            span: BlockedSpan {
                start: token.start,
                end: token.end,
            },
        };
        let at = |n: usize| tokens.get(i + n).copied();
        let word = |n: usize| at(n).map(|t| name_of(t.text)).unwrap_or_default();
        let name = name_of(token.text);

        if view.engine == LexEngine::TSql
            && let Some(verb) = tsql_verb(&view.shadow, &tokens, i, &name, dest)
        {
            return Some(SideEffect::Verb(found(verb)));
        }
        if name == "NEXT" && word(1) == "VALUE" && word(2) == "FOR" {
            return Some(SideEffect::Function(found("NEXT VALUE FOR".into())));
        }
        let postgres = matches!(view.engine, LexEngine::Postgres | LexEngine::CockroachDb);
        // `U&"\0073etval"` spells a name in escapes. Nobody types one, so it
        // is refused rather than decoded.
        if postgres
            && name == "U"
            && at(1).is_some_and(|t| t.text == "&" && t.start == token.end)
            && at(2).is_some_and(|t| t.text.starts_with('[') && t.start == token.end + 1)
        {
            return Some(SideEffect::Function(found("U&\"…\"".into())));
        }
        let qualifier = (i >= 2 && tokens[i - 1].text == ".").then(|| name_of(tokens[i - 2].text));
        if view.engine == LexEngine::Oracle {
            let sequence = name == "NEXTVAL" && qualifier.is_some();
            let package = ORACLE_PACKAGES.contains(&name.as_str())
                && at(1).is_some_and(|t| matches!(t.text, "." | "(" | "@"));
            if sequence || package {
                return Some(SideEffect::Function(found(name)));
            }
        }
        if at(1).is_none_or(|t| t.text != "(") {
            continue;
        }
        let acts = match view.engine {
            LexEngine::Postgres | LexEngine::CockroachDb => {
                PG_FUNCTIONS.contains(&name.as_str())
                    || pg_acts_in_read_only(&name)
                    || PG_SCHEMA_FUNCTIONS.iter().any(|(schema, function)| {
                        *function == name
                            && match qualifier.as_deref() {
                                Some(q) => q == *schema,
                                // `schedule('x')` is somebody's own.
                                None => {
                                    name == "UNSCHEDULE"
                                        || arguments(&tokens[i + 1..])
                                            .is_none_or(|args| args.len() > 1)
                                }
                            }
                    })
                    || runs_text_that_acts(text, &tokens[i + 1..], &name, dest, depth)
            }
            LexEngine::MySql => {
                MYSQL_FUNCTIONS.contains(&name.as_str())
                    || MYSQL_PREFIXES.iter().any(|p| name.starts_with(p))
            }
            LexEngine::DuckDb => DUCKDB_FUNCTIONS.contains(&name.as_str()),
            LexEngine::ClickHouse => CLICKHOUSE_FUNCTIONS.contains(&name.as_str()),
            LexEngine::TSql => name == "OPENQUERY",
            _ => false,
        };
        if acts {
            return Some(SideEffect::Function(found(name)));
        }
    }
    None
}

/// The verb the word at `i` is to SQL Server, if it starts a statement.
fn tsql_verb(
    shadow: &str,
    tokens: &[&Token<'_>],
    i: usize,
    name: &str,
    dest: Destination,
) -> Option<String> {
    let token = tokens[i];
    let previous = i.checked_sub(1).map(|p| tokens[p]);
    // The engine is SQL Server, not one this reading merely might apply to.
    let known = matches!(dest, Destination::Engine(db)
        if LexEngine::for_database(db) == Some(LexEngine::TSql));
    let after_dot = previous.is_some_and(|t| t.text == ".");
    let in_word = |c: Option<char>| c.is_some_and(|c| !c.is_ascii() && c.is_alphanumeric());
    if token.text.starts_with('[')
        // SQL Server takes no reserved word bare after a dot either, and what
        // looks like `$.name` is the amount `$.` and a statement.
        || (after_dot && !known && follows_a_name(&tokens[..i - 1]))
        || in_word(shadow[..token.start].chars().next_back())
        || in_word(shadow[token.end..].chars().next())
    {
        return None;
    }
    let verbs = if known {
        TSQL_VERBS
    } else {
        TSQL_VERBS_ANYWHERE
    };
    let next = tokens.get(i + 1).copied();
    let next_is = |word: &str| next.is_some_and(|t| t.text.eq_ignore_ascii_case(word));
    // `1eKILL 53`: SQL Server reads the number `1e`, then the verb.
    let after_number = previous
        .is_some_and(|t| t.kind == TokenKind::Number && t.end == token.start)
        .then(|| name.strip_prefix('E'))
        .flatten();
    if let Some(verb) = after_number.filter(|v| verbs.contains(v) || is_mutating_keyword(v)) {
        return Some(verb.to_string());
    }
    if verbs.contains(&name) && (known || after_dot || stands_as_statement(previous, next)) {
        return Some(name.to_string());
    }
    let starts_a_pair = |name: &str| match name {
        "DISABLE" | "ENABLE" => next_is("TRIGGER"),
        "RENAME" => next_is("OBJECT") && tokens.get(i + 2).is_some_and(|t| is_operand(t)),
        "ADD" => next_is("SIGNATURE") || next_is("COUNTER") || next_is("SENSITIVITY"),
        // Service Broker. None of these is reserved, so a column can have the
        // name.
        "RECEIVE" => {
            !(wants_an_operand(shadow, &tokens[..i])
                || goes_on_after_a_name(&tokens[i + 1..])
                || (next_is("*")
                    && tokens
                        .get(i + 2)
                        .is_some_and(|t| t.text != "," && !t.text.eq_ignore_ascii_case("FROM"))))
        }
        "SEND" => {
            next_is("ON")
                && tokens
                    .get(i + 2)
                    .is_some_and(|t| t.text.eq_ignore_ascii_case("CONVERSATION"))
        }
        "GET" | "MOVE" => next_is("CONVERSATION"),
        // Not `CASE … END conversation`, a column alias.
        "END" => next_is("CONVERSATION") && !goes_on_after_a_name(&tokens[i + 2..]),
        _ => false,
    };
    let verb = [Some(name), after_number]
        .into_iter()
        .flatten()
        .find(|verb| starts_a_pair(verb))?;
    Some(format!(
        "{verb} {}",
        next.map(|t| name_of(t.text)).unwrap_or_default()
    ))
}

/// Whether SQL Server can only read an operand or a name after `tokens`, so
/// that no statement starts there.
fn wants_an_operand(shadow: &str, tokens: &[&Token<'_>]) -> bool {
    let [before @ .., last] = tokens else {
        return false;
    };
    match last.text {
        "(" | "=" | "<" | ">" | "/" | "%" => return true,
        "." => return follows_a_name(before),
        // Money can hold and end in a comma: `$1,`.
        "," => {
            return before
                .iter()
                .rev()
                .find(|t| t.kind != TokenKind::Number && !matches!(t.text, "." | "," | "+" | "-"))
                .is_some_and(|t| !is_stray(t) && !t.text.starts_with('$'));
        }
        _ => {}
    }
    // Not the end of a variable or of a word this lexer cut: `@from`.
    let whole = !shadow[..last.start]
        .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '@' | '#' | '$' | '_'));
    // Not `ON` and `ELSE`, which a statement can follow.
    whole
        && [
            "AND", "AS", "BY", "CASE", "DISTINCT", "FROM", "HAVING", "JOIN", "LIKE", "NOT", "OR",
            "SELECT", "THEN", "WHEN", "WHERE",
        ]
        .iter()
        .any(|word| last.text.eq_ignore_ascii_case(word))
}

/// Whether `rest` is what can follow a name or an alias and never the first
/// word of a statement.
fn goes_on_after_a_name(rest: &[&Token<'_>]) -> bool {
    let Some(next) = rest.first() else {
        return true;
    };
    let is = |t: &Token<'_>, words: &[&str]| words.iter().any(|w| t.text.eq_ignore_ascii_case(w));
    matches!(
        next.text,
        "," | ")" | ";" | "=" | "<" | ">" | "!" | "/" | "%" | "|" | "&" | "^"
    ) || is(
        next,
        &[
            "AND",
            "AS",
            "ASC",
            "BETWEEN",
            "COLLATE",
            "CROSS",
            "DESC",
            "ELSE",
            "END",
            "EXCEPT",
            "FOR",
            "FROM",
            "FULL",
            "GROUP",
            "HAVING",
            "IN",
            "INNER",
            "INTERSECT",
            "INTO",
            "IS",
            "JOIN",
            "LIKE",
            "NOT",
            "ON",
            "OPTION",
            "OR",
            "ORDER",
            "THEN",
            "UNION",
            "WHEN",
            "WHERE",
            "WITH",
        ],
    ) || (is(next, &["LEFT", "RIGHT"]) && rest.get(1).is_some_and(|t| is(t, &["JOIN", "OUTER"])))
        // `receive.a`; `.5` is a value.
        || (next.text == "."
            && rest
                .get(1)
                .is_some_and(|t| matches!(t.kind, TokenKind::Identifier | TokenKind::Keyword)))
}

/// Whether `tokens` end in a name that a dot can belong to: not in a currency
/// sign or a number (`$.`, `0x.`).
fn follows_a_name(tokens: &[&Token<'_>]) -> bool {
    let [before @ .., name] = tokens else {
        return false;
    };
    name.text
        .starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '[' | '"' | '`' | '@' | '#'))
        && before
            .last()
            .is_none_or(|t| t.kind != TokenKind::Number || t.end < name.start)
}

/// For text of an unknown engine: whether a word stands where a statement
/// starts (`1 KILL 53`) and not where a name does (`kill, 1`, `a kill FROM`).
fn stands_as_statement(previous: Option<&Token<'_>>, next: Option<&Token<'_>>) -> bool {
    previous.is_some_and(|t| is_operand(t) || is_stray(t))
        && next.is_none_or(|t| is_operand(t) || is_stray(t) || matches!(t.text, "(" | ";" | "-"))
}

/// A symbol that joins nothing anywhere is a currency sign or a space to SQL
/// Server: `$`, `\`, `\u{a5}`, a control character.
fn is_stray(t: &Token<'_>) -> bool {
    t.kind == TokenKind::Symbol
        && !t
            .text
            .starts_with(|c: char| c.is_ascii_punctuation() && !matches!(c, '$' | '\\'))
}

/// Whether `t` can end one operand and start another: a value or a name, but
/// none of the words that join them.
fn is_operand(t: &Token<'_>) -> bool {
    match t.kind {
        TokenKind::Number | TokenKind::StringLiteral => true,
        TokenKind::Symbol => t.text == ")",
        TokenKind::Identifier => !matches!(
            t.text.to_ascii_uppercase().as_str(),
            "ALL"
                | "AND"
                | "ANY"
                | "ASC"
                | "BETWEEN"
                | "CASE"
                | "COLLATE"
                | "CROSS"
                | "DESC"
                | "DISTINCT"
                | "ELSE"
                | "ESCAPE"
                | "EXCEPT"
                | "EXISTS"
                | "FOR"
                | "ILIKE"
                | "IN"
                | "INTERSECT"
                | "IS"
                | "LIKE"
                | "LIMIT"
                | "NATURAL"
                | "OFFSET"
                | "OVER"
                | "SOME"
                | "THEN"
                | "UNION"
                | "USING"
                | "WHEN"
                | "WINDOW"
        ),
        _ => false,
    }
}

/// Whether the call `name(…)`, whose tokens from the parenthesis on are
/// `call`, runs query text that does more than read. Text that is not one
/// plain literal cannot be judged and counts as if it did.
fn runs_text_that_acts(
    text: &str,
    call: &[&Token<'_>],
    name: &str,
    dest: Destination,
    depth: usize,
) -> bool {
    // `ts_rewrite(query, 'SELECT …')`; with three arguments none is SQL.
    if name == "TS_REWRITE" {
        return arguments(call).is_none_or(|args| args.len() < 3);
    }
    let Some((_, positions)) = PG_TEXT_QUERIES.iter().find(|(n, _)| *n == name) else {
        return false;
    };
    let Some(args) = arguments(call) else {
        return true;
    };
    positions
        .iter()
        .filter_map(|p| args.get(*p))
        .any(|arg| match literal(text, arg) {
            // `crosstab(sql, 3)`: the old form's column count.
            _ if matches!(arg.as_slice(), [n] if n.kind == TokenKind::Number) => false,
            Some(_) if depth >= MAX_DEPTH => true,
            Some(sql) => {
                let values = sql
                    .trim_start()
                    .get(..6)
                    .is_some_and(|w| w.eq_ignore_ascii_case("VALUES"));
                let sql = if values {
                    format!("SELECT 1 WHERE EXISTS ({sql})")
                } else {
                    sql
                };
                !classify(&sql, dest, depth + 1).select_only
            }
            None => true,
        })
}

/// The arguments of a call whose first token is its parenthesis, or `None`
/// when it never closes.
pub(super) fn arguments<'t, 'a>(call: &[&'t Token<'a>]) -> Option<Vec<Vec<&'t Token<'a>>>> {
    let mut depth = 0usize;
    let mut args = vec![Vec::new()];
    for &token in call {
        match token.text {
            "(" => {
                depth += 1;
                if depth == 1 {
                    continue;
                }
            }
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Some(args);
                }
            }
            "," if depth == 1 => {
                args.push(Vec::new());
                continue;
            }
            _ => {}
        }
        args.last_mut()?.push(token);
    }
    None
}

/// The text of an argument that is one plain literal, with or without a cast.
pub(super) fn literal(text: &str, arg: &[&Token<'_>]) -> Option<String> {
    // `N'…'` is a word and a text.
    let arg = match arg {
        [n, rest @ ..]
            if n.text.eq_ignore_ascii_case("n")
                && rest.first().is_some_and(|own| own.start == n.end) =>
        {
            rest
        }
        _ => arg,
    };
    let (first, cast) = arg.split_first()?;
    let plain_cast = match cast {
        [] => true,
        [a, b, ty] => a.text == ":" && b.text == ":" && ty.kind != TokenKind::Symbol,
        _ => false,
    };
    if first.kind != TokenKind::StringLiteral || !plain_cast {
        return None;
    }
    // The token is blank in the shadow; its span is the literal in the text.
    let source = &text[first.start..first.end];
    if let Some(body) = oracle_q_body(source) {
        return Some(body.to_string());
    }
    if let Some(body) = source.strip_prefix('\'') {
        return Some(body.strip_suffix('\'')?.replace("''", "'"));
    }
    let tag = source.strip_prefix('$')?.find('$')? + 2;
    source
        .get(tag..source.len().checked_sub(tag)?)
        .map(str::to_string)
}

/// What is in Oracle's `q'[…]'`, where nothing is written twice.
fn oracle_q_body(source: &str) -> Option<&str> {
    let source = source.strip_prefix(['n', 'N']).unwrap_or(source);
    let quoted = source.strip_prefix(['q', 'Q'])?.strip_prefix('\'')?;
    let open = quoted.chars().next()?;
    let close = match open {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        _ => open,
    };
    let body = quoted.strip_prefix(open)?.strip_suffix('\'')?;
    body.strip_suffix(close)
}

/// Uppercase a word with its quoting stripped.
pub(super) fn name_of(text: &str) -> String {
    text.trim_matches(['[', ']', '"', '`']).to_ascii_uppercase()
}
