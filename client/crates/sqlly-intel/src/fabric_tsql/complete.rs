//! Fits completion, hover and signature help to a Fabric warehouse surface.
//!
//! Completion is adjusted after the shared pipeline built its list, so the
//! cost per keystroke depends on the list and the current statement only.

use super::ai::{fabric_function, fabric_functions};
use super::lint::column_type_advice;
use super::{FabricSurface, Tok, TokKind, tokenize};
use crate::intellisense::signature::builtin_signature_help;
use crate::intellisense::{
    CompletionItem, CompletionKind, CompletionSource, HoverInfo, SignatureHelp, WordDoc,
    call_context_at, qualified_object_score,
};

/// Where completion happens, relative to the current statement.
#[derive(Clone, Copy, Debug)]
pub struct FabricCompletionSite<'a> {
    pub statement: &'a str,
    /// Byte offset of the caret in `statement`.
    pub cursor: usize,
    /// The word being typed.
    pub prefix: &'a str,
    pub keywords_allowed: bool,
    pub functions_allowed: bool,
}

/// Words that make a keyword suggestion useless on a warehouse surface.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/tsql-surface-area>
const UNSUPPORTED_WORDS: &[&str] = &[
    "TRIGGER",
    "SYNONYM",
    "SEQUENCE",
    "ROWCOUNT",
    "ISOLATION",
    "XML",
    "BULK",
    "SAVE",
    "DISTRIBUTED",
    "SPARSE",
    "MAXRECURSION",
    "FILEGROUP",
    "FILLFACTOR",
    "MATERIALIZED",
];

const UNSUPPORTED_FUNCTIONS: &[&str] = &[
    // SQL Server 2025 and SQL databases only.
    "AI_GENERATE_CHUNKS",
    "AI_GENERATE_EMBEDDINGS",
    "PREDICT",
    "REGEXP_MATCHES",
    "REGEXP_SPLIT_TO_TABLE",
    "VECTOR_DISTANCE",
    "VECTOR_NORM",
    "VECTOR_NORMALIZE",
    "VECTOR_SEARCH",
    "VECTORPROPERTY",
    "OPENQUERY",
    "OPENDATASOURCE",
    "OPENXML",
];

/// Above plain keywords, below a slot's fixed words.
const FABRIC_ITEM_SCORE: i32 = 60;

/// Drop what the surface rejects and add what only it has.
pub fn refine_completions(
    items: &mut Vec<CompletionItem>,
    surface: FabricSurface,
    site: FabricCompletionSite<'_>,
) {
    if !surface.has_warehouse_limits() {
        return;
    }
    let first_word = site
        .statement
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let defines_table = matches!(first_word.as_str(), "CREATE" | "ALTER");
    items.retain(|item| !is_unsupported(item, defines_table));
    if site.prefix.is_empty() {
        return;
    }
    if site.keywords_allowed {
        for keyword in keywords_at(site) {
            if let Some(score) = qualified_object_score(site.prefix, keyword)
                && !items.iter().any(|i| i.label.eq_ignore_ascii_case(keyword))
            {
                items.push(CompletionItem {
                    label: keyword.to_string(),
                    insert_text: format!("{keyword} "),
                    kind: CompletionKind::Keyword,
                    source: CompletionSource::Keyword,
                    score: FABRIC_ITEM_SCORE + score,
                    detail: String::new(),
                    replace_span: None,
                });
            }
        }
    }
    if site.functions_allowed {
        for function in fabric_functions() {
            if let Some(score) = qualified_object_score(site.prefix, &function.name) {
                items.push(CompletionItem {
                    label: function.name.clone(),
                    insert_text: function.name.clone(),
                    kind: CompletionKind::Function,
                    source: CompletionSource::Builtin,
                    score: FABRIC_ITEM_SCORE + score,
                    detail: function.label(0).0,
                    replace_span: None,
                });
            }
        }
    }
}

fn is_unsupported(item: &CompletionItem, defines_table: bool) -> bool {
    // The user's own objects and snippets always stay.
    if !matches!(
        item.source,
        CompletionSource::Keyword | CompletionSource::Builtin
    ) {
        return false;
    }
    let label = item.label.to_ascii_uppercase();
    match item.kind {
        CompletionKind::Keyword => {
            label
                .split_whitespace()
                .any(|word| UNSUPPORTED_WORDS.contains(&word))
                || (defines_table && (label == "INDEX" || column_type_advice(&label).is_some()))
        }
        CompletionKind::Function => UNSUPPORTED_FUNCTIONS.contains(&label.as_str()),
        // Variables, parameters and CAST accept every type.
        CompletionKind::Type => defines_table && column_type_advice(&label).is_some(),
        _ => false,
    }
}

/// Clause keywords only Fabric has that fit at the caret.
fn keywords_at(site: FabricCompletionSite<'_>) -> Vec<&'static str> {
    let prefix = site.prefix.to_ascii_uppercase();
    // Most words typed are neither, so the statement is scanned rarely.
    if !"QUALIFY".starts_with(&prefix) && !"ALL".starts_with(&prefix) {
        return Vec::new();
    }
    let end = site
        .cursor
        .min(site.statement.len())
        .saturating_sub(site.prefix.len());
    let Some(before) = site.statement.get(..end) else {
        return Vec::new();
    };
    let tokens = tokenize(before);
    let mut out = Vec::new();
    if qualify_fits(&tokens) {
        out.push("QUALIFY");
    }
    if let [.., clause, by] = tokens.as_slice()
        && by.is_word("BY")
        && (clause.is_word("GROUP") || clause.is_word("ORDER"))
    {
        out.push("ALL");
    }
    out
}

/// Whether a QUALIFY clause can start after `tokens`: past a finished FROM,
/// WHERE, GROUP BY or HAVING of the innermost open query.
/// <https://learn.microsoft.com/en-us/sql/t-sql/queries/select-qualify-transact-sql?view=fabric>
fn qualify_fits(tokens: &[Tok]) -> bool {
    let mut clauses: Vec<bool> = vec![false];
    for token in tokens {
        match token.kind {
            TokKind::LParen => clauses.push(false),
            TokKind::RParen if clauses.len() > 1 => {
                clauses.pop();
            }
            TokKind::Semicolon => clauses = vec![false],
            TokKind::Word => {
                let open = match token.upper.as_str() {
                    "FROM" | "WHERE" | "GROUP" | "HAVING" => true,
                    "SELECT" | "ORDER" | "QUALIFY" | "UPDATE" | "DELETE" | "INSERT" | "MERGE" => {
                        false
                    }
                    _ => continue,
                };
                if let Some(last) = clauses.last_mut() {
                    *last = open;
                }
            }
            _ => {}
        }
    }
    let finished = tokens.last().is_some_and(|last| match last.kind {
        TokKind::RParen | TokKind::Ident => true,
        TokKind::Word => !matches!(
            last.upper.as_str(),
            "FROM"
                | "WHERE"
                | "GROUP"
                | "HAVING"
                | "BY"
                | "AND"
                | "OR"
                | "NOT"
                | "ON"
                | "JOIN"
                | "INNER"
                | "LEFT"
                | "RIGHT"
                | "FULL"
                | "OUTER"
                | "CROSS"
                | "APPLY"
                | "AS"
                | "IN"
                | "LIKE"
                | "BETWEEN"
                | "IS"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "CASE"
        ),
        // The last digit of a number.
        TokKind::Other => true,
        _ => false,
    });
    finished && clauses.last().copied().unwrap_or(false)
}

/// What a warehouse surface does to long text and binary values.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-types>
fn long_type_doc(surface: FabricSurface, name: &str) -> Option<WordDoc> {
    if !surface.has_warehouse_limits() || !matches!(name, "VARCHAR" | "VARBINARY") {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let mut doc = format!(
        "Variable-length data of up to 8,000 bytes, or {lower}(max) for up to 16 MB per value in Fabric."
    );
    if surface == FabricSurface::SqlAnalyticsEndpoint && name == "VARCHAR" {
        doc.push_str(
            " A lakehouse STRING column can appear as varchar(8000), and longer values are then cut at 8 KB.",
        );
    }
    Some(WordDoc {
        name: lower,
        doc,
        syntax: None,
    })
}

/// Hover card for a function only Fabric has, or a type Fabric limits.
pub fn fabric_hover_at(
    surface: FabricSurface,
    sql: &str,
    offset: usize,
) -> Option<(HoverInfo, (usize, usize))> {
    let tokens = tokenize(sql);
    let at = tokens
        .iter()
        .position(|t| t.kind == TokKind::Word && t.start <= offset && offset < t.end)?;
    if at > 0 && tokens[at - 1].kind == TokKind::Dot {
        return None;
    }
    let span = (tokens[at].start, tokens[at].end);
    if let Some(doc) = long_type_doc(surface, &tokens[at].upper) {
        return Some((HoverInfo::DataType(doc), span));
    }
    // A column may carry the name; only a call is the function.
    if !tokens
        .get(at + 1)
        .is_some_and(|t| t.kind == TokKind::LParen)
    {
        return None;
    }
    let function = fabric_function(surface, &tokens[at].upper)?;
    Some((HoverInfo::Builtin(Box::new(function.clone())), span))
}

/// Signature help for a call of a function only Fabric has.
pub fn fabric_signature_help(
    surface: FabricSurface,
    sql: &str,
    cursor: usize,
) -> Option<SignatureHelp> {
    let call = call_context_at(sql, cursor)?;
    let function = fabric_function(surface, &call.callee)?;
    Some(builtin_signature_help(function, &call))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, kind: CompletionKind, source: CompletionSource) -> CompletionItem {
        CompletionItem {
            label: label.into(),
            insert_text: label.into(),
            kind,
            source,
            score: 10,
            detail: String::new(),
            replace_span: None,
        }
    }

    fn labels(before: &str, items: Vec<CompletionItem>, surface: FabricSurface) -> Vec<String> {
        let prefix = before
            .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        let mut items = items;
        refine_completions(
            &mut items,
            surface,
            FabricCompletionSite {
                statement: before,
                cursor: before.len(),
                prefix,
                keywords_allowed: true,
                // Short prefixes match many function names.
                functions_allowed: prefix.len() > 2,
            },
        );
        items.into_iter().map(|i| i.label).collect()
    }

    #[test]
    fn unsupported_vocabulary_goes_and_user_objects_stay() {
        let items = || {
            vec![
                item(
                    "TRIGGER",
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                ),
                item(
                    "FOR XML",
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                ),
                item(
                    "Trigger",
                    CompletionKind::Table,
                    CompletionSource::LiveMetadata,
                ),
                item("TABLE", CompletionKind::Keyword, CompletionSource::Keyword),
            ]
        };
        assert_eq!(
            labels("CREATE T", items(), FabricSurface::Warehouse),
            ["Trigger", "TABLE"]
        );
        assert_eq!(
            labels("CREATE T", items(), FabricSurface::SqlDatabase).len(),
            4
        );
    }

    #[test]
    fn types_are_limited_only_where_a_table_is_defined() {
        let money = || {
            vec![item(
                "money",
                CompletionKind::Type,
                CompletionSource::Builtin,
            )]
        };
        let warehouse = FabricSurface::Warehouse;
        assert!(labels("CREATE TABLE dbo.t (a mo", money(), warehouse).is_empty());
        assert_eq!(labels("DECLARE @a mo", money(), warehouse), ["money"]);
    }

    #[test]
    fn qualify_is_offered_after_a_finished_clause() {
        let offered = |sql: &str| {
            labels(sql, Vec::new(), FabricSurface::Warehouse).contains(&"QUALIFY".to_string())
        };
        for sql in [
            "SELECT a FROM dbo.t QUA",
            "SELECT a FROM dbo.t WHERE a = 1 QUA",
            "SELECT a FROM dbo.t GROUP BY a QUA",
            "SELECT * FROM (SELECT a FROM dbo.t t QUA",
        ] {
            assert!(offered(sql), "{sql}");
        }
        for sql in [
            "SELECT QUA",
            "SELECT a FROM QUA",
            "SELECT a FROM dbo.t WHERE QUA",
            "SELECT a FROM dbo.t ORDER BY a QUA",
            "SELECT a FROM dbo.t WHERE a IN (QUA",
        ] {
            assert!(!offered(sql), "{sql}");
        }
    }

    #[test]
    fn ai_functions_complete_with_card_and_signature() {
        let surface = FabricSurface::SqlAnalyticsEndpoint;
        assert!(labels("SELECT AI_SUM", Vec::new(), surface).contains(&"AI_SUMMARIZE".into()));
        let sql = "SELECT AI_TRANSLATE(body, 'en') FROM t";
        let (card, span) = fabric_hover_at(surface, sql, 9).unwrap();
        assert!(matches!(card, HoverInfo::Builtin(f) if f.name == "AI_TRANSLATE"));
        assert_eq!(&sql[span.0..span.1], "AI_TRANSLATE");
        let help = fabric_signature_help(surface, sql, sql.find("'en'").unwrap()).unwrap();
        assert_eq!(help.active_parameter, Some(1));
        assert!(fabric_hover_at(FabricSurface::SqlDatabase, sql, 9).is_none());
    }

    #[test]
    fn the_varchar_card_names_the_limits_of_the_surface() {
        let sql = "DECLARE @a VARCHAR(MAX)";
        let doc = |surface| match fabric_hover_at(surface, sql, 12) {
            Some((HoverInfo::DataType(doc), _)) => doc.doc,
            other => panic!("{other:?}"),
        };
        assert!(doc(FabricSurface::SqlAnalyticsEndpoint).contains("8 KB"));
        assert!(!doc(FabricSurface::Warehouse).contains("8 KB"));
        assert!(doc(FabricSurface::Warehouse).contains("16 MB"));
    }

    /// Text as it is typed, with the caret anywhere in it and behind it.
    #[test]
    fn half_typed_text_never_panics() {
        let surfaces = [
            FabricSurface::Warehouse,
            FabricSurface::SqlAnalyticsEndpoint,
            FabricSurface::WarehouseSnapshot,
            FabricSurface::SqlDatabase,
        ];
        for sql in [
            "--",
            "--\n\n",
            "SELECT 1 -- x\r\nGO\r\n\r\n",
            "/* a /* b */ */ /*",
            "SELECT AI_TRANSLATE(N'é🎉', 'de'), [ü]] x], \"a\"\"b\" FROM dbo.t OPTION (",
            "CREATE TABLE #é (n NVARCHAR(MAX), d DATETIME2(7) NOT NULL)\nGO 5 -- ü\n",
            "``` { } \" ' [ 表\u{a0}🎉",
        ] {
            for end in (0..=sql.len()).filter(|i| sql.is_char_boundary(*i)) {
                let typed = &sql[..end];
                for surface in surfaces {
                    let input = crate::fabric_tsql::FabricLintInput {
                        context: &crate::fabric_tsql::FabricContext::guess(surface),
                        database: Some("Sales"),
                        catalog: None,
                    };
                    for d in crate::fabric_tsql::lint_fabric(typed, input) {
                        assert!(typed.get(d.start..d.end).is_some(), "{typed:?}: {d:?}");
                    }
                    for cursor in 0..=typed.len() + 2 {
                        let _ = fabric_hover_at(surface, typed, cursor);
                        let _ = fabric_signature_help(surface, typed, cursor);
                    }
                    labels(typed, Vec::new(), surface);
                }
            }
        }
    }
}
