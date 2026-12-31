//! What may be sent to a semantic model.
//!
//! SQLLY never changes a model, whatever the connection's safety settings
//! are. A request goes out only when:
//!
//! * every literal ends and every bracket pairs up, so it is certain where
//!   each statement begins;
//! * every statement starts with a word that begins a read (`EVALUATE`,
//!   `DEFINE`, `SELECT`, `WITH`, `DRILLTHROUGH`);
//! * no word that begins a change (`ALTER`, `DROP`, `REFRESH`, …) stands
//!   outside brackets, where a server could read it as the next statement.
//!   In DAX a few places can only hold a name, such as the one after
//!   `DEFINE VAR`; there the word is let through;
//! * no statement word follows a `;` inside brackets either.
//!
//! A table or column with such a name is written in quotes or brackets
//! (`'Refresh'`, `[Delete]`), which is how it is told from a statement.

use sqlly_core::{ConnectionProfile, StudioError, StudioResult};
use sqlly_lang::dax::lexer::{Token, TokenKind, lex};
use sqlly_lang::dax::{QueryLanguage, queries};

/// The first piece of a script that is not a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAQuery {
    /// 1-based line it starts on.
    pub line: usize,
    /// Its first word, or the literal that never ends.
    pub name: String,
    pub start: usize,
    pub end: usize,
}

impl NotAQuery {
    /// How to write the word when it was meant as a name in `text`, not as
    /// the statement it would begin.
    pub fn name_hint(&self, text: &str) -> Option<String> {
        let name = &self.name;
        let is = |words: &[&str]| words.iter().any(|word| name.eq_ignore_ascii_case(word));
        let first = lex(&text[..self.start]).iter().all(|t| t.kind.is_trivia());
        (!first && (is(&CHANGES) || is(&READS))).then(|| {
            format!(
                "if {name} is a table or column, write '{name}' or [{name}]; if it is a variable or function, give it another name"
            )
        })
    }
}

/// Words that begin a statement of the kinds SQLLY never sends.
const CHANGES: [&str; 30] = [
    "ALTER",
    "ATTACH",
    "BACKUP",
    "BEGIN",
    "CALL",
    "CANCEL",
    "CLEAR",
    "COMMIT",
    "CREATE",
    "DELETE",
    "DENY",
    "DETACH",
    "DROP",
    "EXEC",
    "EXECUTE",
    "FREEZE",
    "GRANT",
    "INSERT",
    "LOCK",
    "MERGE",
    "PROCESS",
    "REFRESH",
    "RENAME",
    "RESTORE",
    "REVOKE",
    "ROLLBACK",
    "SYNCHRONIZE",
    "TRUNCATE",
    "UNLOCK",
    "UPDATE",
];
/// Words that begin a read.
const READS: [&str; 5] = ["DEFINE", "DRILLTHROUGH", "EVALUATE", "SELECT", "WITH"];

/// `None` when every statement of `text` is a query.
pub fn first_non_query(text: &str) -> Option<NotAQuery> {
    let tokens = lex(text);
    let refuse = |start: usize, end: usize| NotAQuery {
        line: text[..start].matches('\n').count() + 1,
        name: text[start..end].chars().take(20).collect(),
        start,
        end,
    };
    if let Some(found) = tokens
        .iter()
        .find(|t| t.kind == TokenKind::Unterminated)
        .or_else(|| unpaired_bracket(&tokens))
        .or_else(|| statement_word(text, &tokens))
    {
        return Some(refuse(found.start, found.end));
    }
    let all = queries(text);
    if let Some(word) = data_mining_word(text, &all) {
        return Some(refuse(word.start, word.end));
    }
    let found = all
        .into_iter()
        .find(|q| q.language == QueryLanguage::Unknown)?;
    let first = lex(&text[found.start..found.end])
        .first()
        .map_or(0, |t| t.end);
    Some(NotAQuery {
        end: found.end,
        ..refuse(found.start, found.start + first)
    })
}

/// A bracket without its partner. A `;` counts as a separator only outside
/// brackets, so one that is never closed would hide every later statement.
fn unpaired_bracket(tokens: &[Token]) -> Option<&Token> {
    let mut open: Vec<&Token> = Vec::new();
    for token in tokens {
        let partner = match token.kind {
            TokenKind::LParen | TokenKind::LBrace => {
                open.push(token);
                continue;
            }
            TokenKind::RParen => TokenKind::LParen,
            TokenKind::RBrace => TokenKind::LBrace,
            _ => continue,
        };
        if open.pop().is_none_or(|opened| opened.kind != partner) {
            return Some(token);
        }
    }
    open.pop()
}

/// Whether a bare word between `before` and `after` can only be the name of
/// something in DAX. What stands before it must be waiting for a name or a
/// value, so no statement can end there, and what follows must fit one:
/// `EVALUATE DROP TABLE x` is not about a table called Drop.
fn is_certainly_a_name(text: &str, before: &Token, after: Option<&Token>) -> bool {
    let is = |token: &Token, words: &[&str]| words.iter().any(|word| token.is_word(text, word));
    let assigned = after
        .is_some_and(|t| t.kind == TokenKind::Op && matches!(&text[t.start..t.end], "=" | ":="));
    if is(before, &["VAR", "TABLE", "FUNCTION"]) {
        return assigned;
    }
    if is(before, &["MEASURE", "COLUMN"]) {
        return after.is_some_and(|t| t.kind == TokenKind::Bracketed);
    }
    let value_expected = is(before, &["EVALUATE", "RETURN", "BY"])
        || matches!(before.kind, TokenKind::Op | TokenKind::Comma);
    value_expected
        && after.is_none_or(|t| match t.kind {
            TokenKind::Ident => is(
                t,
                &["ASC", "DESC", "EVALUATE", "IN", "ORDER", "RETURN", "START"],
            ),
            TokenKind::Bracketed
            | TokenKind::LParen
            | TokenKind::Op
            | TokenKind::Comma
            | TokenKind::Semicolon => true,
            _ => false,
        })
}

/// A bare word that would begin another statement: one that changes
/// something anywhere outside brackets, or any at all after a `;` inside.
fn statement_word<'a>(text: &str, tokens: &'a [Token]) -> Option<&'a Token> {
    let mut depth = 0usize;
    let mut after_semicolon = false;
    let tokens: Vec<&Token> = tokens.iter().filter(|t| !t.kind.is_trivia()).collect();
    // The statement being read is DAX: another language has other places
    // for a name.
    let mut dax = false;
    for (at, &token) in tokens.iter().enumerate() {
        if depth == 0 && (at == 0 || after_semicolon) {
            dax = token.is_word(text, "DEFINE") || token.is_word(text, "EVALUATE");
        }
        match token.kind {
            TokenKind::LParen | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBrace => depth = depth.saturating_sub(1),
            TokenKind::Ident if depth == 0 || after_semicolon => {
                let is = |words: &[&str]| words.iter().any(|word| token.is_word(text, word));
                let named = dax && depth == 0 && at > 0 && {
                    let next = tokens.get(at + 1).copied();
                    is_certainly_a_name(text, tokens[at - 1], next)
                };
                if (is(&CHANGES) && !named) || (depth > 0 && is(&READS)) {
                    return Some(token);
                }
            }
            _ => {}
        }
        after_semicolon = token.kind == TokenKind::Semicolon;
    }
    None
}

/// Data mining statements also start with `SELECT`, and some of them create a
/// model (`SELECT … INTO`) or send text on to another data source
/// (`OPENQUERY`). No MDX or metadata query has these words outside brackets
/// and quotes.
fn data_mining_word(text: &str, all: &[sqlly_lang::dax::Query]) -> Option<Token> {
    const WORDS: [&str; 5] = ["INTO", "OPENQUERY", "OPENROWSET", "SHAPE", "PREDICTION"];
    lex(text).into_iter().find(|token| {
        WORDS.iter().any(|word| token.is_word(text, word))
            && all.iter().any(|q| {
                matches!(q.language, QueryLanguage::Mdx | QueryLanguage::Dmv)
                    && (q.start..q.end).contains(&token.start)
            })
    })
}

/// The policy for a semantic model connection, checked before anything is
/// sent. There is nothing to wrap or unlock: no setting lets a write out.
pub fn apply_dax_policy(_profile: &ConnectionProfile, text: &str) -> StudioResult<()> {
    if queries(text).is_empty() && first_non_query(text).is_none() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    match first_non_query(text) {
        None => Ok(()),
        Some(found) => Err(found.into()),
    }
}

impl From<NotAQuery> for StudioError {
    fn from(found: NotAQuery) -> StudioError {
        StudioError::PermissionDenied(format!(
            "line {}: {} is not part of a query SQLLY sends. SQLLY only reads semantic models: write DAX that starts with EVALUATE or DEFINE, or an MDX or metadata query that starts with SELECT or WITH. Pair up every bracket, and put a table or column named like a statement in quotes or brackets, such as 'Refresh' or [Delete], and give a variable or function of that kind another name",
            found.line, found.name
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretRef};

    fn profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login("m", "x", "", SecretRef::empty_in_memory());
        p.database_type = DatabaseType::AnalysisServices;
        p
    }

    #[test]
    fn queries_pass() {
        for text in [
            "EVALUATE Sales",
            "-- note\nDEFINE MEASURE Sales[x] = 1 EVALUATE ROW(\"DELETE\", [x])",
            "select * from $SYSTEM.TMSCHEMA_TABLES",
            "WITH MEMBER [Measures].[x] AS 1 SELECT [Measures].[x] ON 0 FROM [Model]",
            "DRILLTHROUGH MAXROWS 10 SELECT ([Measures].[Sales]) ON 0 FROM [Model]",
            "EVALUATE A; EVALUATE B;",
            "SELECT [into].[OPENQUERY] ON 0 FROM [Shape] -- into",
            "EVALUATE SELECTCOLUMNS(into, \"into\", 1)",
            "EVALUATE 'Refresh'",
            "DEFINE MEASURE 'Update'[Delete] = 1 // DROP TABLE x\nEVALUATE ROW(\"CREATE\", [Delete])",
            "EVALUATE FILTER(ALL('Process'), 'Process'[Drop] > 1) ORDER BY 'Process'[Drop]",
            "EVALUATE CALCULATETABLE(Refresh, Update[x] = 1)",
            "EVALUATE FILTER(Sales; Sales[Amount] > 1)",
            "SELECT { [Alter].[Drop], ([Create].[x]) } ON 0 FROM (SELECT [Delete] ON 0 FROM [Model])",
            "SELECT LAST_SCHEMA_UPDATE FROM $SYSTEM.DBSCHEMA_CATALOGS",
            // Where only a name can stand, it is one.
            "EVALUATE Refresh",
            "EVALUATE Refresh; EVALUATE Process",
            "EVALUATE Refresh ORDER BY Refresh[x], Update[y] DESC",
            "DEFINE VAR Update = 1 EVALUATE ROW(\"x\", Update)",
            "DEFINE VAR a = 1 + Update * 2 EVALUATE Sales",
            "DEFINE VAR a = VAR Delete = 2 RETURN Delete EVALUATE Sales",
            "DEFINE MEASURE Merge[x] = 1 EVALUATE Merge",
            "DEFINE COLUMN Process[x] = 1 EVALUATE Process",
            "DEFINE TABLE Lock = Sales EVALUATE Lock",
            "DEFINE FUNCTION Clear = (x) => x + 1 EVALUATE ROW(\"x\", Clear(1))",
            "/* a */ define /* b */ var /* c */ Drop /* d */ = 1 evaluate Sales",
        ] {
            assert_eq!(first_non_query(text), None, "{text}");
            assert!(apply_dax_policy(&profile(), text).is_ok(), "{text}");
        }
    }

    /// Regression guard for the promise in the docs: nothing that can change
    /// a model is ever sent, with every safety setting off.
    #[test]
    fn everything_else_is_refused_whatever_the_settings() {
        let mut open = profile();
        open.block_all_but_select = false;
        open.enforce_read_only = false;
        open.auto_wrap_rollback = false;
        for text in [
            "{ \"refresh\": { \"type\": \"full\" } }",
            "<Process xmlns=\"x\"/>",
            "<Batch/>",
            "ALTER CUBE CURRENTCUBE UPDATE DIMENSION x, DEFAULT_MEMBER = y",
            "CREATE SESSION CUBE x",
            "CLEAR CALCULATIONS",
            "UPDATE CUBE [x] SET a = 1",
            "REFRESH CUBE x",
            "CALL Assembly.Proc()",
            "SELECT * INTO [New] USING Microsoft_Clustering FROM [Old]",
            "SELECT * FROM [M] PREDICTION JOIN OPENQUERY([DS], 'DROP TABLE x') AS t ON 1 = 1",
            "select * /* x */ from openrowset('a', 'b', 'c')",
            "DROP TABLE x",
            "EVALUATE A; DROP TABLE x",
            "SELECT 1 ON 0 FROM [m]; ALTER CUBE x",
            "EVALUATE A /* ; */ ; /* hi */ CALL p()",
            "EVALUATE \"open\nstill open",
            "EVALUATE A /* open",
            "Sales",
            "(EVALUATE A)",
            // Brackets that do not pair up hide where a statement ends.
            "EVALUATE (A; DROP TABLE x",
            "EVALUATE A) ; DROP TABLE x",
            "EVALUATE (A}; DROP TABLE x",
            "EVALUATE {A); DROP TABLE x",
            "EVALUATE FILTER(A",
            // A statement after a `;` inside brackets.
            "EVALUATE (A; DROP TABLE x)",
            "EVALUATE FILTER(A; /* x */ alter CUBE y; 1)",
            "EVALUATE {1; EVALUATE A}",
            // A statement with nothing in front of it to split at.
            "EVALUATE A DROP TABLE x",
            "EVALUATE A\nREFRESH CUBE x",
            "SELECT 1 ON 0 FROM [m] ALTER CUBE x",
            "DEFINE VAR x = 1 EVALUATE A CREATE SESSION CUBE x",
            "WITH MEMBER x AS 1 SELECT x ON 0 FROM [m] CLEAR CACHE",
            // Where a name can stand, but what follows makes it a statement.
            "EVALUATE DROP TABLE x",
            "EVALUATE REFRESH 'Sales'",
            "EVALUATE A * DELETE FROM x",
            "DEFINE VAR UPDATE CUBE x",
            "DEFINE VAR UPDATE; DROP",
            "DEFINE MEASURE ALTER CUBE x",
            "DEFINE VAR a = 1 + DROP TABLE x",
            "EVALUATE A ORDER BY DROP TABLE x",
            "EVALUATE A; Refresh",
            "EVALUATE A; Update = 1",
            "EVALUATE A Refresh",
            "EVALUATE A Update[x]",
            "DEFINE VAR a = 1 Delete EVALUATE A",
            // Only DAX has those places.
            "SELECT * FROM $SYSTEM.X WHERE a = DROP",
            "SELECT 1 ON 0 FROM [m] WHERE 1 + CLEAR",
        ] {
            assert!(first_non_query(text).is_some(), "{text}");
            assert!(
                matches!(
                    apply_dax_policy(&open, text),
                    Err(StudioError::PermissionDenied(_))
                ),
                "{text}"
            );
        }
        for empty in ["", "  \n", "-- only a comment", ";;"] {
            assert!(matches!(
                apply_dax_policy(&open, empty),
                Err(StudioError::InvalidInput(_))
            ));
        }
    }
}
