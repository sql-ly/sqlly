//! Pattern-based sensitive-column matching for result auto-masking.
//!
//! Globbing is implemented by hand (`*` any run, `?` one character, ASCII
//! case-insensitive). Patterns wrapped in slashes (`/…/`) are compiled as
//! case-insensitive regular expressions via the `regex` crate.

use std::ops::Range;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_intel::query::safety::duckdb_file_reads;

mod code;
mod dax;
mod documents;
mod plan;
mod trace;
#[cfg(test)]
mod trace_file_tests;
#[cfg(test)]
mod trace_name_tests;
#[cfg(test)]
mod trace_scope_tests;
#[cfg(test)]
pub(crate) mod trace_tests;
pub use code::CodeMasks;
pub use documents::{
    FieldNames, has_parameters, hides_saved_result, hides_whole_result, table_is_unsure,
};
pub use plan::{plan_names_masked_column, plan_without_values};
pub use sqlly_core::{MaskRule, MaskingOverrides, RuleScope};
pub(crate) use trace::is_followed_function;
pub use trace::{
    KqlNames, Reads, Traced, columns_for_ai, columns_for_ai_by_name, columns_for_ai_from,
    columns_for_ai_of, columns_for_ai_on, columns_for_people_from, names_in_kql, settings_columns,
    table_column_is_masked, what_it_reads,
};

/// What a masked cell reads as when it leaves the app.
pub const MASKED: &str = "[masked]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MaskingRules {
    pub enabled: bool,
    pub patterns: Vec<MaskRule>,
}

impl Default for MaskingRules {
    /// Conservative default set. `email` is intentionally OFF by default: email columns are
    /// used as join/display keys far more often than as secrets, so masking them by default
    /// breaks everyday work; users add `*email*` in Preferences when their policy needs it.
    fn default() -> Self {
        Self {
            enabled: true,
            patterns: [
                "*password*",
                "*passwd*",
                "*secret*",
                "*token*",
                "*api_key*",
                "*apikey*",
                "ssn",
                "*_ssn",
                "ssn_*",
                "social_security*",
                "*credit_card*",
                "*card_number*",
                "*iban*",
            ]
            .iter()
            .map(|p| MaskRule {
                pattern: (*p).to_string(),
                scope: RuleScope::ColumnName,
            })
            .collect(),
        }
    }
}

/// The column half of a name written `table.column`, and any other name
/// whole: a dot can also be part of the name (`Customer No.`, `No. of kids`).
pub fn bare_column_name(column: &str) -> &str {
    let is_word = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@'))
    };
    match column.rsplit_once('.') {
        Some((_, bare)) if column.split('.').all(is_word) => bare,
        _ => column,
    }
}

/// Case does not count in a name, in any script. One character stays one, or
/// a `?` would no longer stand for `İ`; `ς` and `σ` have the same capital.
fn lower(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().map(|c| {
        let mut upper = c.to_uppercase();
        let upper = match (upper.next(), upper.next()) {
            (Some(upper), None) => upper,
            _ => c,
        };
        upper.to_lowercase().next().unwrap_or(upper)
    })
}

/// Whether two names are one name in any case, for lists of columns to hide.
pub fn same_name(a: &str, b: &str) -> bool {
    lower(a).eq(lower(b))
        || !(is_composed(a) && is_composed(b)) && composed_lower(a) == composed_lower(b)
}

/// Whether [`composed`] would change nothing: no accent in `text` may be a
/// character of its own (`n` and U+0303 for `ñ`).
fn is_composed(text: &str) -> bool {
    text.is_ascii() || is_nfc_quick(text.chars()) == IsNormalized::Yes
}

/// `text` in Unicode's NFC, where a letter and its accent are one character.
fn composed(text: &str) -> String {
    text.nfc().collect()
}

/// [`lower`] for the [`composed`] text. `J̌` has only a small letter in one
/// character, so it is put together again.
fn composed_lower(text: &str) -> Vec<char> {
    lower(&composed(text)).nfc().collect()
}

/// Whether `test` holds for the two as they are written, or [`composed`]. Only
/// for a rule that hides a column: an exemption counts as it is written.
fn in_either_form(a: &str, b: &str, test: impl Fn(&str, &str) -> bool) -> bool {
    test(a, b) || !(is_composed(a) && is_composed(b)) && test(&composed(a), &composed(b))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = lower(pattern).collect();
    let txt: Vec<char> = lower(text).collect();
    glob_match_chars(&pat, &txt)
        || !(is_composed(pattern) && is_composed(text))
            && glob_match_chars(&composed_lower(pattern), &composed_lower(text))
}

/// Goes back only to the last `*`, and takes no stack for a long `txt`.
fn glob_match_chars(pat: &[char], txt: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    // Where to go on when the last `*` takes one character more.
    let mut star: Option<(usize, usize)> = None;
    while t < txt.len() {
        match pat.get(p) {
            Some('*') => {
                p += 1;
                star = Some((p, t));
            }
            Some(own) if *own == '?' || *own == txt[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((after, taken)) = star else {
                    return false;
                };
                p = after;
                t = taken + 1;
                star = Some((after, t));
            }
        }
    }
    pat[p..].iter().all(|own| *own == '*')
}

fn regex_inner(pattern: &str) -> Option<&str> {
    if pattern.len() >= 2 && pattern.starts_with('/') && pattern.ends_with('/') {
        Some(&pattern[1..pattern.len() - 1])
    } else {
        None
    }
}

/// Compiled patterns by their text and whether case counts. Rules are checked
/// against every word of a statement for every column of its result, and
/// compiling takes far longer than matching.
type Patterns = std::collections::HashMap<(bool, String), Option<regex::Regex>>;

thread_local! {
    static PATTERNS: std::cell::RefCell<Patterns> = std::cell::RefCell::default();
    #[cfg(test)]
    static COMPILED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Calls `test` with the compiled `pattern`, `None` when it is not valid.
fn with_regex<T>(
    pattern: String,
    any_case: bool,
    test: impl FnOnce(Option<&regex::Regex>) -> T,
) -> T {
    const MAX_KEPT: usize = 1_000;
    let regex = PATTERNS.with_borrow_mut(|kept| {
        if kept.len() >= MAX_KEPT {
            kept.clear();
        }
        let key = (any_case, pattern);
        if let Some(regex) = kept.get(&key) {
            return regex.clone();
        }
        #[cfg(test)]
        COMPILED.set(COMPILED.get() + 1);
        let regex = regex::RegexBuilder::new(&key.1)
            .case_insensitive(any_case)
            .build()
            .ok();
        kept.insert(key, regex.clone());
        regex
    });
    test(regex.as_ref())
}

fn pattern_matches(pattern: &str, candidate: &str) -> bool {
    match regex_inner(pattern) {
        Some(inner) => in_either_form(inner, candidate, regex_matches),
        None => glob_match(pattern, candidate),
    }
}

fn regex_matches(inner: &str, candidate: &str) -> bool {
    with_regex(inner.to_string(), true, |regex| {
        regex.is_some_and(|regex| regex.is_match(candidate))
    })
}

/// [`pattern_matches`] letter by letter.
fn pattern_matches_exactly(pattern: &str, candidate: &str) -> bool {
    if let Some(inner) = regex_inner(pattern) {
        return with_regex(inner.to_string(), false, |regex| {
            regex.is_some_and(|regex| regex.is_match(candidate))
        });
    }
    let letters = |text: &str| -> Vec<char> { text.chars().collect() };
    glob_match_chars(&letters(pattern), &letters(candidate))
}

/// [`pattern_matches`] with only `A` to `Z` in any case, outside a regular
/// expression, and accents as they are written.
fn pattern_matches_ascii_case(pattern: &str, candidate: &str) -> bool {
    if let Some(inner) = regex_inner(pattern) {
        return regex_matches(inner, candidate);
    }
    let letters = |text: &str| -> Vec<char> {
        let letters = text.chars().map(|c| c.to_ascii_lowercase());
        letters.collect()
    };
    glob_match_chars(&letters(pattern), &letters(candidate))
}

/// The table and column of a DAX result column: `Table[Column]`, or `[Column]`
/// with no table.
pub(crate) fn dax_column_parts(column: &str) -> Option<(String, String)> {
    if mdx_parts(column).is_some() {
        return None;
    }
    let inner = column.strip_suffix(']')?;
    let (table, name) = match inner.strip_prefix('\'') {
        Some(quoted) => quoted.split_once("'[")?,
        None => inner.split_once('[')?,
    };
    // `Price [USD]` is one name; no table's name ends in a space.
    (!table.ends_with(' ')).then(|| (table.replace("''", "'"), name.replace("]]", "]")))
}

/// Whether `written` (`Email`, `[Email]` or `Sales[Email]`) names the DAX result
/// column `column`.
pub fn names_model_column(written: &str, column: &str) -> bool {
    let Some((table, name)) = dax_column_parts(column) else {
        return false;
    };
    match dax_column_parts(written) {
        Some((own, written)) => {
            same_name(&written, &name) && (own.is_empty() || same_name(&own, &table))
        }
        None => same_name(written, &name),
    }
}

/// The parts of an MDX result column: `[Customer].[Email].[Email]`, its
/// dimension first.
fn mdx_parts(column: &str) -> Option<Vec<String>> {
    let inner = column.strip_prefix('[')?.strip_suffix(']')?;
    let inner = inner.replace("].&[", "].[");
    inner.contains("].[").then(|| {
        let parts = inner.split("].[");
        parts.map(|part| part.replace("]]", "]")).collect()
    })
}

/// The tables and columns that the name of a semantic model's result column
/// may stand for. Empty for the columns of any other engine.
fn model_names(column: &str) -> Vec<(String, String)> {
    if let Some(parts) = mdx_parts(column) {
        let dimension = parts[0].clone();
        return parts
            .into_iter()
            .map(|part| (dimension.clone(), part))
            .collect();
    }
    dax_column_parts(column).into_iter().collect()
}

/// A rule saved under the name of a model's result column (`Sales[Email]`,
/// from "Always mask" in the grid), as rules for that column wherever it is
/// read: over MCP the table and the column are two names. The first is the
/// column itself. `dbo.Sales[Email]` is also a column of `Sales`, and
/// `[Geography].[Geo].[City]` may show the column of any of its levels.
fn model_rules(rule: &MaskRule) -> Vec<MaskRule> {
    if regex_inner(&rule.pattern).is_some() || !rule.pattern.ends_with(']') {
        return Vec::new();
    }
    let own = |table: &str, column: &str| {
        if table.is_empty() || table.eq_ignore_ascii_case("Measures") {
            MaskRule {
                pattern: column.to_string(),
                scope: RuleScope::ColumnName,
            }
        } else {
            MaskRule {
                pattern: format!("{table}.{column}"),
                scope: RuleScope::TableDotColumn,
            }
        }
    };
    if let Some(parts) = mdx_parts(&rule.pattern) {
        let levels = parts[1..].iter().filter(|part| {
            // `MEMBER_CAPTION` and the like say what is shown of a member.
            !part.starts_with("MEMBER_")
        });
        return levels.map(|level| own(&parts[0], level)).collect();
    }
    let Some((table, column)) = dax_column_parts(&rule.pattern) else {
        return Vec::new();
    };
    let mut rules = vec![own(&table, &column)];
    if let Some((_, last)) = table.rsplit_once('.') {
        rules.push(own(last, &column));
    }
    rules
}

/// A regular expression that may be written for names like `Sales[Email]`.
fn is_model_regex(rule: &MaskRule) -> bool {
    regex_inner(&rule.pattern).is_some_and(|inner| inner.contains("\\["))
}

/// The names a rule that hides a column is checked against: the whole name
/// and what follows its last dot, whatever the rest looks like.
fn readings(column: &str) -> [&str; 2] {
    [column, column.rsplit('.').next().unwrap_or(column)]
}

/// Whether a rule that hides a column applies. `users.email` may be the
/// `email` of `users` or one name with a dot in it, so both readings count.
pub fn rule_matches(rule: &MaskRule, column: &str, table: Option<&str>) -> bool {
    matches_as_written(rule, column, table)
        || model_rules(rule)
            .iter()
            .any(|plain| matches_as_written(plain, column, table))
}

fn matches_as_written(rule: &MaskRule, column: &str, table: Option<&str>) -> bool {
    let names = readings(column);
    let matches = match rule.scope {
        RuleScope::ColumnName => names
            .iter()
            .any(|name| pattern_matches(&rule.pattern, name)),
        RuleScope::TableDotColumn => {
            // The column's own name may carry the table.
            column.contains('.') && pattern_matches(&rule.pattern, column)
                || table.is_some_and(|table| {
                    names
                        .iter()
                        .any(|name| pattern_matches(&rule.pattern, &format!("{table}.{name}")))
                })
        }
    };
    matches
        || model_names(column).iter().any(|(own, name)| {
            let in_table = |table: &str| pattern_matches(&rule.pattern, &format!("{table}.{name}"));
            match rule.scope {
                RuleScope::ColumnName => pattern_matches(&rule.pattern, name),
                RuleScope::TableDotColumn => in_table(own) || table.is_some_and(in_table),
            }
        })
        || table.is_some_and(|table| {
            is_model_regex(rule) && pattern_matches(&rule.pattern, &format!("{table}[{column}]"))
        })
}

/// What an exemption takes a name such as `a[b]` for. A rule that hides goes
/// by both, so only what shows a value has to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// The column `b` of the table `a`, as in a semantic model.
    Model,
    /// One name, as Databricks calls an entry of the map `a`. Also when the
    /// engine is not known.
    Other,
    /// A field of a document store, letter by letter: `SSN` and `ssn` are two.
    Field,
}

impl Names {
    pub fn of(engine: sqlly_core::DatabaseType) -> Self {
        if engine.is_dax() {
            Self::Model
        } else if engine.is_document_store() {
            Self::Field
        } else {
            Self::Other
        }
    }

    /// Those in the result of `sql`, which ran on `engine`, if that is known.
    pub fn in_result(engine: Option<DatabaseType>, sql: &str) -> Self {
        let other = engine.is_some_and(|engine| !engine.is_dax());
        if !other && dax::Dax::read(sql).is_some_and(|dax| dax.certain) {
            Self::Model
        } else {
            Self::Other
        }
    }
}

/// Whether a rule that shows a column applies. Stricter than
/// [`rule_matches`]: `user*` shows `user_id`, not `users.password`.
fn exemption_matches(rule: &MaskRule, column: &str, table: Option<&str>, names: Names) -> bool {
    // Only a rule that hides a column takes letters like `Ñ` and `ñ` for one.
    let (pattern_matches, whole): (fn(&str, &str) -> bool, bool) = match names {
        Names::Field => (pattern_matches_exactly, rule.pattern == column),
        Names::Model | Names::Other => (
            pattern_matches_ascii_case,
            rule.pattern.eq_ignore_ascii_case(column),
        ),
    };
    let dax = match names {
        Names::Model => dax_column_parts(column),
        Names::Field | Names::Other => None,
    };
    let (table, bare) = match &dax {
        Some((own, name)) if own.is_empty() => (table, name.as_str()),
        Some((own, name)) => (Some(own.as_str()), name.as_str()),
        None => (table, bare_column_name(column)),
    };
    let matches = match rule.scope {
        RuleScope::ColumnName => pattern_matches(&rule.pattern, bare) || whole,
        RuleScope::TableDotColumn => {
            table.is_some_and(|table| pattern_matches(&rule.pattern, &format!("{table}.{bare}")))
        }
    };
    // `[Total]` shows only what is called that, not every column `Total`.
    matches
        || names == Names::Model
            && model_rules(rule).first().is_some_and(|plain| {
                plain.scope == RuleScope::TableDotColumn
                    && exemption_matches(plain, column, table, names)
            })
}

/// Whether a `table.column` rule could apply to `column`, whose table is not
/// known. `words` are the names in the statement, `None` when that is not known
/// either: a rule for every column of a table counts only when it names it.
fn could_apply(rule: &MaskRule, column: &str, words: Option<&[String]>) -> bool {
    let could = |rule: &MaskRule| could_apply_as_written(rule, column, words);
    could(rule) || model_rules(rule).iter().any(could)
}

fn could_apply_as_written(rule: &MaskRule, column: &str, words: Option<&[String]>) -> bool {
    if rule.scope != RuleScope::TableDotColumn {
        return false;
    }
    if let Some((own, name)) = dax_column_parts(column) {
        // A DAX column says its table, but a table defined in the query
        // (`TABLE t = Customer`) gives its own name to what it copies.
        let applies = match words {
            Some(words) if !own.is_empty() => words
                .iter()
                .any(|table| matches_as_written(rule, &name, Some(table))),
            _ => could_apply_as_written(rule, &name, words),
        };
        // `emails[0]` can also be an element of the column `emails`.
        if applies {
            return true;
        }
    }
    let every_column = hides_every_column(rule);
    if !every_column && column_half_matches(rule, column) {
        return true;
    }
    // `dbo.customers.*` names `customers` too.
    let patterns: Vec<&str> = match regex_inner(&rule.pattern) {
        Some(inner) if every_column && inner.matches("\\.").count() > 1 => return true,
        Some(_) => vec![&rule.pattern],
        None => std::iter::once(rule.pattern.as_str())
            .chain(
                rule.pattern
                    .match_indices('.')
                    .map(|(at, _)| &rule.pattern[at + 1..])
                    .filter(|rest| rest.contains('.')),
            )
            .collect(),
    };
    match words {
        None => every_column,
        Some(words) => words.iter().any(|table| {
            let name = format!("{table}.{column}");
            patterns
                .iter()
                .any(|pattern| pattern_matches(pattern, &name))
        }),
    }
}

/// `customers.*`, whose column half says nothing about the column.
fn hides_every_column(rule: &MaskRule) -> bool {
    let Some(inner) = regex_inner(&rule.pattern) else {
        return match rule.pattern.rsplit_once('.') {
            Some((_, half)) => half.chars().all(|c| matches!(c, '*' | '?')),
            None => rule.pattern.chars().all(|c| c == '*'),
        };
    };
    let Some((_, half)) = inner.rsplit_once("\\.") else {
        return false;
    };
    // However it is written, it matches a name that nobody would think of.
    with_regex(format!("^(?:{half})$"), false, |half| {
        half.is_some_and(|half| half.is_match("zq7") && half.is_match("no_such_column"))
    })
}

fn column_half_matches(rule: &MaskRule, column: &str) -> bool {
    let names = readings(column);
    if let Some(inner) = regex_inner(&rule.pattern) {
        let column_half = match inner.rsplit_once("\\.") {
            Some((_, half)) => half,
            None => inner.trim_start_matches('^'),
        };
        // Half of a pattern that does not stand alone could match.
        let matches = |half: &str, name: &str| {
            with_regex(format!("^(?:{half})"), true, |half| {
                half.is_none_or(|half| half.is_match(name))
            })
        };
        return names
            .iter()
            .any(|name| in_either_form(column_half, name, matches));
    }
    let halves = rule
        .pattern
        .match_indices('.')
        .map(|(at, _)| &rule.pattern[at + 1..]);
    halves
        .chain(std::iter::once(rule.pattern.as_str()))
        .any(|half| names.iter().any(|name| glob_match(half, name)))
}

/// Precedence: connection `exclude` > connection `include` > global patterns. `enabled == false` → never.
pub fn should_mask(
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
) -> bool {
    should_mask_in(Names::Other, global, overrides, column, table)
}

/// [`should_mask`] where it is known what the names are.
pub fn should_mask_in(
    names: Names,
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
) -> bool {
    masks(names, global, overrides, column, table, |rule| {
        rule_matches(rule, column, table)
    })
}

/// [`should_mask`] for a result column. Without a known table (a join, a
/// restored result), a `table.column` rule for that column name applies:
/// hiding a harmless value is better than showing a secret one. For the same
/// reason the schema in a rule is not compared with that of a known table.
/// `words` are the [`identifiers`] of the statement, `None` when it is not known.
pub fn should_mask_result(
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    should_mask_result_in(Names::Other, global, overrides, column, table, words)
}

/// [`should_mask_result`] where it is known what the names are.
pub fn should_mask_result_in(
    names: Names,
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    masks(names, global, overrides, column, table, |rule| {
        rule_matches(rule, column, table)
            || match table {
                Some(_) => matches_without_schema(rule, column, table),
                None => could_apply(rule, column, words),
            }
    })
}

/// [`should_mask_result`] for a column of a document store, whose name is a
/// path (`ssn.number`, `logins[].ssn`): a rule for a field hides all in it.
/// Only an exemption for that field, or for this very path, shows it, and it
/// has to be written as the field is: `SSN` and `ssn` are two fields.
pub fn should_mask_field(
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    path: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    let hides =
        |name: &str| should_mask_result_in(Names::Field, global, overrides, name, table, words);
    hides(path) || inside_masked_field(overrides, path, hides)
}

/// [`should_mask_field`] or [`should_mask_result`], as `engine` names its
/// columns. When the engine is not known, the one that hides more.
pub fn should_mask_column_of(
    engine: Option<DatabaseType>,
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    should_mask_column_in(
        engine,
        Names::Other,
        global,
        overrides,
        column,
        table,
        words,
    )
}

/// [`should_mask_column_of`] where [`Names::in_result`] says what the names
/// are. What is certain to be DAX did not come from a document store.
pub fn should_mask_column_in(
    engine: Option<DatabaseType>,
    names: Names,
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    if names != Names::Model && engine.is_none_or(DatabaseType::is_document_store) {
        should_mask_field(global, overrides, column, table, words)
    } else {
        should_mask_result_in(names, global, overrides, column, table, words)
    }
}

/// [`should_mask_field`] by the names in `path` alone, without what a rule for
/// a table might cover.
pub fn is_masked_field(global: &MaskingRules, overrides: &MaskingOverrides, path: &str) -> bool {
    let hides = |name: &str| {
        masks(Names::Field, global, overrides, name, None, |rule| {
            rule_matches(rule, name, None)
        })
    };
    hides(path) || inside_masked_field(overrides, path, hides)
}

/// Whether `hides` holds for a field that `path` is in. Each of them is asked
/// about as a name of its own, so that an exemption for `number` does not show
/// the `number` of a masked `ssn`.
fn inside_masked_field(
    overrides: &MaskingOverrides,
    path: &str,
    hides: impl Fn(&str) -> bool,
) -> bool {
    // "Never mask" in a grid names the whole path.
    let shown = overrides
        .exclude
        .iter()
        .any(|rule| rule.scope == RuleScope::ColumnName && rule.pattern == path);
    !shown && enclosing_fields(path).any(hides)
}

/// The fields that `path` is in, from the outside: `a` and `a[].b` for
/// `a[].b.c`.
pub fn enclosing_fields(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('.')
        .map(|(at, _)| &path[..at])
        .chain([path])
        .map(|field| field.trim_end_matches("[]"))
        .filter(move |field| !field.is_empty() && *field != path)
}

fn masks(
    names: Names,
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    hides: impl Fn(&MaskRule) -> bool,
) -> bool {
    global.enabled
        && !overrides
            .exclude
            .iter()
            .any(|rule| exemption_matches(rule, column, table, names))
        && overrides.include.iter().chain(&global.patterns).any(hides)
}

/// [`rule_matches`] for a rule that names the schema of a table, which is not
/// known here.
fn matches_without_schema(rule: &MaskRule, column: &str, table: Option<&str>) -> bool {
    let scope = rule.scope;
    scope == RuleScope::TableDotColumn
        && without_schema(&rule.pattern)
            .into_iter()
            .any(|pattern| rule_matches(&MaskRule { pattern, scope }, column, table))
}

/// `public.users.email` as `users.email`, for a table whose schema is not
/// known. `public.*.*` is left out: without its schema it would cover every
/// column of every table.
fn without_schema(pattern: &str) -> Vec<String> {
    let Some(inner) = regex_inner(pattern) else {
        let rests = pattern.match_indices('.').map(|(at, _)| &pattern[at + 1..]);
        return rests
            .filter(|rest| rest.contains('.'))
            .filter(|rest| !rest.chars().all(|c| matches!(c, '*' | '?' | '.')))
            .map(str::to_string)
            .collect();
    };
    // A half that does not stand alone could match anything.
    let half = |half: &str| match with_regex(half.to_string(), false, |half| half.is_some()) {
        true => format!("(?:{half})"),
        false => "(?:.*)".to_string(),
    };
    let covers_all = |half: &str| {
        with_regex(format!("^{half}"), false, |half| {
            half.is_some_and(|half| half.is_match("zq7") && half.is_match("no_such_name"))
        })
    };
    let one = |inner: &str| {
        let mut halves = inner.rsplitn(3, "\\.");
        let (own, table, _) = (halves.next()?, halves.next()?, halves.next()?);
        let (own, table) = (half(own), half(table));
        let every_column = covers_all(&own) && covers_all(&format!("{table}$"));
        (!every_column).then(|| format!("/^{table}\\.{own}/"))
    };
    // `^a$|^b$` is two patterns.
    inner.split("|^").filter_map(one).collect()
}

/// Whether any of `words` names a masked column. A `table.column` rule counts
/// when both of its names appear, wherever they are. With more words than can
/// be paired in good time, it counts in any case.
fn mentions_masked_column(
    names: Names,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    words: &[String],
) -> bool {
    if !rules.enabled {
        return false;
    }
    if words
        .iter()
        .any(|name| should_mask_in(names, rules, overrides, name, None))
    {
        return true;
    }
    if !has_table_rule(rules, overrides) {
        return false;
    }
    let table_rules: Vec<MaskRule> = overrides
        .include
        .iter()
        .chain(&rules.patterns)
        .flat_map(|rule| {
            let mut all = model_rules(rule);
            all.push(rule.clone());
            all
        })
        .filter(|rule| rule.scope == RuleScope::TableDotColumn)
        .flat_map(|rule| {
            let scope = rule.scope;
            let rests = without_schema(&rule.pattern).into_iter();
            let rests = rests.map(move |pattern| MaskRule { pattern, scope });
            std::iter::once(rule).chain(rests)
        })
        .collect();
    let words: std::collections::BTreeSet<&String> = words.iter().collect();
    if words.len() > MAX_PAIRED_WORDS {
        return true;
    }
    let patterns: Vec<Pattern> = table_rules
        .iter()
        .filter_map(|rule| Pattern::new(&rule.pattern))
        .collect();
    let mut texts = table_rules.iter().map(|rule| &rule.pattern);
    let composed_patterns: Vec<Pattern> =
        if texts.all(|text| is_composed(text)) && words.iter().all(|word| is_composed(word)) {
            Vec::new()
        } else {
            let all = table_rules.iter();
            all.filter_map(|rule| Pattern::composed(&rule.pattern))
                .collect()
        };
    // Each word is prepared once, not again for each of its pairs.
    let named_by = |patterns: &[Pattern], form: fn(&str) -> Form| {
        let words: Vec<(&str, Form, [Form; 2])> = words
            .iter()
            .map(|word| (word.as_str(), form(word), readings(word).map(form)))
            .collect();
        let mut full = Form::default();
        words.iter().any(|(name, _, columns)| {
            words.iter().any(|(table, own, _)| {
                columns.iter().any(|column| {
                    full.join(own, column);
                    patterns.iter().any(|pattern| pattern.matches(&full))
                }) && should_mask_result_in(names, rules, overrides, name, Some(table), None)
            })
        })
    };
    named_by(&patterns, Form::written)
        || !composed_patterns.is_empty() && named_by(&composed_patterns, Form::composed)
}

/// A name, ready to be matched many times.
#[derive(Default)]
struct Form {
    text: String,
    /// In lower case.
    letters: Vec<char>,
}

impl Form {
    fn written(text: &str) -> Self {
        Self {
            text: text.to_string(),
            letters: lower(text).collect(),
        }
    }

    fn composed(text: &str) -> Self {
        Self {
            text: composed(text),
            letters: composed_lower(text),
        }
    }

    /// Become `table.column`. No accent joins a dot, so the two halves of a
    /// composed name are composed, too.
    fn join(&mut self, table: &Self, column: &Self) {
        self.text.clear();
        self.text.extend([table.text.as_str(), ".", &column.text]);
        self.letters.clear();
        self.letters.extend_from_slice(&table.letters);
        self.letters.push('.');
        self.letters.extend_from_slice(&column.letters);
    }
}

/// Whether `sql` names a masked column. A `*` names none.
pub fn names_masked_column(rules: &MaskingRules, overrides: &MaskingOverrides, sql: &str) -> bool {
    mentions_masked_column(Names::Other, rules, overrides, &identifiers(sql))
}

/// A rule's pattern, ready to be matched many times.
enum Pattern {
    Regex(regex::Regex),
    Glob(Vec<char>),
}

impl Pattern {
    /// `None` when it is not valid and so matches nothing.
    fn new(pattern: &str) -> Option<Self> {
        match regex_inner(pattern) {
            Some(inner) => with_regex(inner.to_string(), true, |regex| {
                regex.cloned().map(Self::Regex)
            }),
            None => Some(Self::Glob(lower(pattern).collect())),
        }
    }

    /// [`Self::new`] for names that are [`composed`].
    fn composed(pattern: &str) -> Option<Self> {
        match regex_inner(pattern) {
            Some(_) => Self::new(&composed(pattern)),
            None => Some(Self::Glob(composed_lower(pattern))),
        }
    }

    fn matches(&self, name: &Form) -> bool {
        match self {
            Self::Regex(regex) => regex.is_match(&name.text),
            Self::Glob(glob) => glob_match_chars(glob, &name.letters),
        }
    }
}

fn has_table_rule(rules: &MaskingRules, overrides: &MaskingOverrides) -> bool {
    let mut all = overrides.include.iter().chain(&rules.patterns);
    let of_a_table = |rule: &MaskRule| {
        let of_a_table = |rule: &MaskRule| rule.scope == RuleScope::TableDotColumn;
        of_a_table(rule) || model_rules(rule).iter().any(of_a_table)
    };
    rules.enabled && all.any(of_a_table)
}

/// Why every column of `sql`'s result is masked, in the words for an AI tool.
/// `None` when that is not so.
pub fn why_all_is_masked(
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
) -> Option<&'static str> {
    // Without rules, `what_it_reads` does not answer `Unknown`.
    let followed_by_name = engine.is_kql() || engine.is_dax();
    let unknown =
        followed_by_name && what_it_reads(engine, rules, overrides, sql) == Reads::Unknown;
    unknown.then_some(
        "SQLly could not follow this query, so it masked every column of the result. \
         A simpler query may show more: plain names, common operators and built-in functions.",
    )
}

/// `message` without the stored values a database quotes in its errors
/// (`Conversion failed when converting the varchar value 'ann@x.org'`), for a
/// statement that reads a masked column or `*`, and for a message that quotes
/// a row or a key, whatever the statement was. What `sql` itself says stays:
/// whoever gets the message already has it.
pub fn mask_error_values(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    message: &str,
) -> String {
    mask_error_values_from(None, rules, overrides, sql, sql, message)
}

/// [`mask_error_values`] where the engine is known, so that a statement that
/// can read more than it names counts as one that reads `*`.
pub fn mask_error_values_on(
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    message: &str,
) -> String {
    let named = what_it_reads(engine, rules, overrides, sql) == Reads::Named;
    let reads = if named { sql } else { "*" };
    mask_error_values_from(Some(engine), rules, overrides, reads, sql, message)
}

/// [`mask_error_values_on`] for a text that is no error, such as a plan: only
/// what the statement reads counts, since a plan has keys and comparisons
/// that look like those of an error. Without the engine, that is not known.
pub fn mask_quoted_values(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    text: &str,
) -> String {
    let has_rules = !rules.patterns.is_empty() || !overrides.include.is_empty();
    let reads_only_what_it_names =
        || engine.is_some_and(|own| what_it_reads(own, rules, overrides, sql) == Reads::Named);
    let may_quote =
        may_read_masked(rules, overrides, sql) || has_rules && !reads_only_what_it_names();
    if !rules.enabled || !may_quote {
        return text.to_string();
    }
    if text.len() > MAX_ERROR_BYTES {
        return ERROR_TOO_LONG.to_string();
    }
    without_quoted_values(sql, text)
}

/// `message` of a catalog query of SQLly's own, without any value it quotes,
/// whatever the rules say: for logs and for a reason shown beside a refusal.
pub fn catalog_error(sql: &str, message: &str) -> String {
    if message.len() > MAX_ERROR_BYTES {
        return ERROR_TOO_LONG.to_string();
    }
    without_quoted_values(sql, message)
}

/// [`mask_error_values_on`], but every value goes when the engine is not known:
/// it may be a document store, which reads whole documents without naming a
/// field.
pub fn mask_error_values_of(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    message: &str,
) -> String {
    match engine {
        Some(engine) => mask_error_values_on(engine, rules, overrides, sql, message),
        None => mask_error_values_from(None, rules, overrides, "*", sql, message),
    }
}

/// The longest error that is searched for values to mask, because some of
/// the patterns look at the rest of the text again and again. Nothing of a longer one is shown: in a
/// text cut short, a value may lack the words after it that give it away.
const MAX_ERROR_BYTES: usize = 16 * 1024;
const ERROR_TOO_LONG: &str =
    "The error text is left out: it is too long to be checked for masked values.";

/// [`mask_error_values`] for a statement that reads the results of others:
/// `reads` is all of their text, `sql` its own. `engine` is the one that sent
/// the message, if that is known. Every error text for AI comes through here.
pub fn mask_error_values_from(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    reads: &str,
    sql: &str,
    message: &str,
) -> String {
    let has_rules = rules.enabled && (!rules.patterns.is_empty() || !overrides.include.is_empty());
    // DuckDB repeats the whole line of a file, and a text in it can go on in
    // the next lines. Also a view reads files.
    let line = "Original Line:";
    let before = engine
        .is_none_or(trace::is_duckdb)
        .then(|| message.split_once(line));
    let before = before
        .flatten()
        .filter(|_| has_rules)
        .map(|(before, _)| before);
    let reads = if before.is_some() || has_rules && reads_a_file(engine, sql) {
        "*"
    } else {
        reads
    };
    let cut = before.map(|before| format!("{before}{line} {MASKED}"));
    let message = cut.as_deref().unwrap_or(message);
    mask_error_values_for_people(engine, rules, overrides, reads, sql, message)
}

/// [`mask_error_values_from`] for a person, who may read the files that their
/// own statement names.
pub fn mask_error_values_for_people(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    reads: &str,
    sql: &str,
    message: &str,
) -> String {
    let has_rules = !rules.patterns.is_empty() || !overrides.include.is_empty();
    // A trigger can say what no part of the statement names.
    let may_quote = may_read_masked(rules, overrides, reads)
        || has_rules
            && (quotes_a_row(message)
                || MYSQL_ERROR.is_match(message)
                || OWN_NUMBER.is_match(message));
    if !rules.enabled || !may_quote {
        return message.to_string();
    }
    if message.len() > MAX_ERROR_BYTES {
        return ERROR_TOO_LONG.to_string();
    }
    let masked = without_quoted_values(sql, message);
    if masked == message {
        return masked;
    }
    // Elsewhere a trigger could write a text that looks the same.
    let names = engine
        .filter(|engine| engine.connection_kind() == ConnectionKind::Tds)
        .and_then(|_| names_only(message));
    names.unwrap_or(masked)
}

/// Whether DuckDB may read a file for `sql`: no rule knows what is in it. An
/// engine that is not known may be DuckDB.
pub fn reads_a_file(engine: Option<DatabaseType>, sql: &str) -> bool {
    engine.is_none_or(trace::is_duckdb)
        && (sql.len() > trace::MAX_BYTES || duckdb_file_reads(sql).any())
}

/// Whether what `reads` says can have a masked column in it.
fn may_read_masked(rules: &MaskingRules, overrides: &MaskingOverrides, reads: &str) -> bool {
    // DAX and KQL read whole tables without a `*`.
    reads.contains('*')
        || trace::may_be_kql(reads)
        || dax::Dax::read(reads).is_some()
        || mentions_masked_column(Names::Other, rules, overrides, &identifiers(reads))
}

/// Whether `message` is one of those that quote a row or a key. The columns in
/// it are those of the table or the index, not those of the statement: they
/// come from a trigger, a default or a check at the end of a transaction, too.
fn quotes_a_row(message: &str) -> bool {
    static QUOTES_A_ROW: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)row contains \(|\)=\(|duplicate entry '|duplicate key value is \(",
            r"|truncated value: '|\berror 1062 \(",
            // A key, a text that is too long, and conversions.
            r"|(?:\(code: |\bmsg )(?:1505|2601|2627|2628|220|232|244|245|248),",
        ))
        .expect("a valid pattern")
    });
    QUOTES_A_ROW.is_match(message)
}

/// `message` without the values it quotes, except those that `sql` says.
fn without_quoted_values(sql: &str, message: &str) -> String {
    if let Some(shown) = without_mysql_values(sql, message) {
        return shown;
    }
    if let Some(shown) = without_own_texts(message) {
        return shown;
    }
    let known = sql.to_lowercase();
    // Both look at the message as it came: a mask put in by one could mislead
    // the other about where a value ends.
    let mut hidden = engine_values(&known, message);
    hidden.extend(quoted_values(&known, message));
    hidden.extend(translated_text(message));
    with_masks(message, hidden)
}

/// A SQL Server error with a number that `RAISERROR` and `THROW` can use, too:
/// under those the text need not be the server's own.
static OWN_NUMBER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)\(code: (?:1[3-9]\d{3}|[2-9]\d{4}|\d{6,})\b",
        r"|\bmsg (?:1[3-9]\d{3}|[2-9]\d{4}|\d{6,}), level \d+, state \d+[^\n]*",
    ))
    .expect("a valid pattern")
});

/// Such an error with its number and without its text. `None` for any other.
fn without_own_texts(message: &str) -> Option<String> {
    static DRIVER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:[A-Za-z ]+ error: )?Token error: '|^[A-Za-z ]+ error: ")
            .expect("a valid pattern")
    });
    let found = OWN_NUMBER.find(message)?;
    // As under Messages the text follows the number, and nothing after it is
    // sure to be another error.
    if !found.as_str().starts_with('(') && !message.contains("Token error: '") {
        let text = message[found.end()..].trim_end_matches(['\r', '\n']);
        let mask = if text.is_empty() { "" } else { MASKED };
        let line = if text.is_empty() { "" } else { "\n" };
        return Some(format!("{}{line}{mask}", message[..found.end()].trim_end()));
    }
    // The driver puts the number behind the text. What counts is the last one,
    // since the text can hold the same words.
    let start = DRIVER.find(message).map_or(0, |driver| driver.end());
    let end = message
        .rfind("' on server ")
        .or_else(|| message.rfind(" (code: "))
        .filter(|end| *end >= start)
        .unwrap_or(message.len());
    let mask = if start == end { "" } else { MASKED };
    Some(format!("{}{mask}{}", &message[..start], &message[end..]))
}

/// A name in the messages of MySQL and MariaDB: letters, digits and dots, with
/// a letter in it.
const MYSQL_NAME: &str = r"[\w$.]*[^\W\d][\w$.]*";

/// How an error starts that MySQL or MariaDB sent, with or without the words
/// of the driver.
static MYSQL_ERROR: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"Server error: `ERROR \w+ \(\w*\): ",
        r"|^(?:Query execution error: )?ERROR \w+ \(\w*\): ",
    ))
    .expect("a valid pattern")
});

/// An error of MySQL or MariaDB without the stored values in it. `None` for
/// any other text.
///
/// Only a text that is the server's own from start to end is shown. Triggers
/// and procedures can say a value in any way and under any number, so of
/// everything else only the number stays.
fn without_mysql_values(sql: &str, message: &str) -> Option<String> {
    let start = MYSQL_ERROR.find(message)?;
    if let Some(shown) = known_mysql_error(sql, message) {
        return Some(shown);
    }
    if let Some(user) = users_of_a_mysql_error(message) {
        return Some(with_masks(message, user));
    }
    let (before, own) = message.split_at(start.start());
    let before = without_quoted_values(sql, before);
    let head = start.as_str();
    let text = &own[head.len()..];
    let close = if head.contains('`') && text.ends_with('\'') {
        "'"
    } else {
        ""
    };
    let mask = if text.len() > close.len() { MASKED } else { "" };
    Some(format!("{before}{head}{mask}{close}"))
}

/// One of the messages of the server that are known word for word, as the
/// driver writes it, with a mask in place of the value.
/// [`users_of_a_mysql_error`] knows those about foreign keys and rights.
fn known_mysql_error(sql: &str, message: &str) -> Option<String> {
    static KNOWN: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        const NAME: &str = MYSQL_NAME;
        const TYPE: &str =
            "(?i:integer|decimal|double|float|string|date|datetime|time|timestamp|year|bit)";
        const PLACE: &str = "(?i:(?:field|select) list|(?:where|on|order|order by|having|group by|from) clause|group statement)";
        let column = format!(r"(?:'{NAME}'|(?:`{NAME}`\.){{0,2}}`{NAME}`) at row \d+");
        [
            concat!(
                r"1045 \(28000\): Access denied for user '(?P<value>[^']*'@'[^']*)' ",
                r"\(using password: (?:YES|NO)\)",
            )
            .to_string(),
            format!(r"1048 \(23000\): Column '{NAME}' cannot be null"),
            format!(r"1049 \(42000\): Unknown database '{NAME}'"),
            format!(r"1052 \(23000\): Column '{NAME}' in {PLACE} is ambiguous"),
            format!(r"1054 \(42S22\): Unknown column '{NAME}' in '{PLACE}'"),
            format!(
                r"1055 \(42000\): Expression #\d+ of {PLACE} is not in GROUP BY clause and contains nonaggregated column '{NAME}' which is not functionally dependent on columns in GROUP BY clause; this is incompatible with sql_mode=only_full_group_by"
            ),
            format!(r"1055 \(42000\): '{NAME}' isn't in GROUP BY"),
            format!(r"1062 \(23000\): Duplicate entry '(?P<value>.*)' for key '{NAME}'"),
            concat!(
                r"1064 \(42000\): You have an error in your SQL syntax; check the manual that ",
                r"corresponds to your (?:MySQL|MariaDB) server version for the right syntax to ",
                r"use near '(?P<near>.*)' at line \d+",
            )
            .to_string(),
            r"1136 \(21S01\): Column count doesn't match value count at row \d+".to_string(),
            format!(r"1146 \(42S02\): Table '{NAME}' doesn't exist"),
            r"1205 \(HY000\): Lock wait timeout exceeded; try restarting transaction".to_string(),
            concat!(
                r"1213 \(40001\): Deadlock found when trying to get lock; ",
                r"try restarting transaction",
            )
            .to_string(),
            format!(r"1264 \(22003\): Out of range value for column {column}"),
            format!(
                r"1292 \(22007\): (?:Truncated i|I)ncorrect {TYPE} value: '(?P<value>.*)'(?: for column {column})?"
            ),
            format!(r"1305 \(42000\): (?:FUNCTION|PROCEDURE|SAVEPOINT) {NAME} does not exist"),
            format!(r"1364 \(HY000\): Field '{NAME}' doesn't have a default value"),
            format!(
                r"1366 \((?:HY000|22007)\): Incorrect {TYPE} value: '(?P<value>.*)' for column {column}"
            ),
            format!(r"1406 \(22001\): Data too long for column {column}"),
            r"2013 \(HY000\): Lost connection to (?:MySQL|MariaDB) server during query".to_string(),
            // Its words are what tells a refused write on a read-only connection.
            r"1792 \(25006\): Cannot execute statement in a READ ONLY transaction\.?".to_string(),
        ]
        .map(|text| {
            // With or without the words of the driver.
            let whole = format!(
                r"(?s)^(?:(?:Query execution|Connection) error: )?(?:Server error: `)?ERROR {text}'?$"
            );
            regex::Regex::new(&whole).expect("a valid pattern")
        })
        .to_vec()
    });
    let found = KNOWN.iter().find_map(|known| known.captures(message))?;
    // What the statement says itself stays: a value as the whole of a text in
    // it, and the place of a syntax error word for word.
    let value = found.name("value").filter(|value| {
        let quoted = format!("'{}'", value.as_str().to_lowercase());
        !sql.to_lowercase().contains(&quoted)
    });
    let near = found
        .name("near")
        .filter(|near| !sql.contains(near.as_str()));
    let mut shown = message.to_string();
    if let Some(hidden) = value.or(near).filter(|hidden| !hidden.is_empty()) {
        shown.replace_range(hidden.range(), MASKED);
    }
    Some(shown)
}

/// How SQL Server's messages about a key that is taken start in English. The
/// names come first then, and the value stands in parentheses.
const KEY_IS_TAKEN: [&str; 2] = [
    "Violation of ",
    "Cannot insert duplicate key row in object ",
];

/// The text of a SQL Server or MySQL error that quotes a key or a value, when it
/// is not in English: the value may stand anywhere in it, in any quotes or in
/// none, and where it ends is not known.
fn translated_text(message: &str) -> Option<Range<usize>> {
    static STARTS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\bMsg (?:1505|2601|2627|2628|220|232|244|245|248), Level \d+, State \d+, Line \d+\s*",
            r"|\bERROR 1062 \(\w*\): ",
        ))
        .expect("a valid pattern")
    });
    const INDEX_NOT_MADE: &str =
        "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for ";
    let all = STARTS.find_iter(message);
    let mut texts = all.map(|own| own.end()).filter(|start| {
        let text = &message[*start..];
        let mut known = KEY_IS_TAKEN.iter().chain([&INDEX_NOT_MADE]);
        let known = known.any(|own| text.starts_with(own)) && text.contains('(');
        !known
            && !text.starts_with("String or binary data would be truncated")
            && !text.starts_with("Duplicate entry '")
            && !text.starts_with("Conversion failed when converting the ")
            && !text.starts_with("The conversion of the ")
            && !text.starts_with("Arithmetic overflow error for ")
    });
    let start = texts.next()?;
    (start < message.len()).then_some(start..message.len())
}

/// SQL Server's message about a value that did not fit a type, with a mask in
/// place of the value. `None` if it is not in English.
fn without_converted_value(message: &str) -> Option<String> {
    static CONVERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?s)^(?:(?:Conversion failed when converting|The conversion of) the \w+ value '(.*)'",
            r"(?: to data type \w+| overflowed an? \w+ column)\.(?: Use a larger integer column\.)?",
            r"|Arithmetic overflow error for (?:data )?type \w+, value = (.*)\.)$",
        ))
        .expect("a valid pattern")
    });
    let found = CONVERSION.captures(message)?;
    let value = found.get(1).or_else(|| found.get(2))?;
    Some(with_masks(message, vec![value.range()]))
}

/// SQL Server's message, where it holds nothing but names. The driver quotes
/// the whole of it, so it would be lost with the values. A message with a
/// value outside of these, or from a trigger, is not told apart. Of several
/// errors in one text, only one would be checked, so there it is `None`.
fn names_only(detail: &str) -> Option<String> {
    static ERROR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\bMsg \d+, Level|\bToken error: '").expect("a valid pattern")
    });
    if ERROR.find_iter(detail).nth(1).is_some() {
        return None;
    }
    let detail = detail
        .strip_prefix("Query execution error: ")
        .unwrap_or(detail);
    // As the driver says it, or as it stands under Messages.
    let (head, message, code) = if let Some(rest) = detail.strip_prefix("Token error: '") {
        let (message, after) = rest.split_once("' on server ")?;
        let (_, code) = after.rsplit_once("(code: ")?;
        (None, message, code)
    } else {
        let (head, message) = detail.split_once('\n')?;
        (Some(head), message, head.strip_prefix("Msg ")?)
    };
    let code: u32 = code.split_once(',')?.0.parse().ok()?;
    let message = match code {
        // Rights, NULL, foreign keys and checks, deadlock, lock wait, a
        // transaction that ended in a trigger.
        229 | 515 | 547 | 1205 | 1222 | 3609 => message,
        2601 | 2627 if KEY_IS_TAKEN.iter().any(|own| message.starts_with(own)) => {
            &format!("{}{MASKED}", message.split_once('(')?.0)
        }
        220 | 232 | 244 | 245 | 248 => &without_converted_value(message)?,
        _ => return None,
    };
    Some(match head {
        Some(head) => format!("{head}\n{message}"),
        None => format!("{message} (code: {code})"),
    })
}

/// `message` with a mask for each of the `hidden` ranges, one for those that
/// overlap.
fn with_masks(message: &str, mut hidden: Vec<Range<usize>>) -> String {
    hidden.sort_by_key(|range| range.start);
    let mut out = String::with_capacity(message.len());
    let mut shown = 0;
    for range in hidden {
        if range.start >= shown {
            out.push_str(&message[shown..range.start]);
            out.push_str(MASKED);
        }
        shown = shown.max(range.end);
    }
    out.push_str(&message[shown..]);
    out
}

/// Messages that say after a quoted value what it was meant to be, so that
/// quotes and line breaks inside it do not end it (Arrow and DataFusion).
static QUOTED_TO_THE_END: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    patterns(&[
        r"\bcast (?:string|value) '(.*)' to value of ",
        r"\berror parsing \w+ from '(.*)': (?:error (?:parsing|computing)|invalid|timestamp must) ",
        r#"(?:^|\W)"((?:[^"\\]|\\.)*)" does not fit in "#,
    ])
});

fn patterns(all: &[&str]) -> Vec<regex::Regex> {
    all.iter()
        .map(|one| regex::Regex::new(&format!("(?is){one}")).expect("a valid pattern"))
        .collect()
}

/// The values that `message` says in the words of an engine that puts them in
/// no quotes, or in quotes that do not tell where the value ends.
fn engine_values(known: &str, message: &str) -> Vec<Range<usize>> {
    static ENGINES: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        patterns(&[
            r"\berror parsing \w+ from '(.*)': ",
            r#"\binvalid decimal format: "((?:[^"\\]|\\.)*\\?)(?:"|$)"#,
            // Arrow escapes quotes here, PostgreSQL does not.
            r#"\binvalid input syntax for type interval: "(.*)"#,
            // Engines write numbers and dates without quotes.
            r"\bcan(?:not|'t) cast (?:date64 )?value (-?(?:\d|nan|inf)[^\n]*?) to ",
            r"\bcan(?:not| ?'t) (?:cast|convert) (-?\d[^\n]*?|interval\w* ?\{[^\n]*?\}) to ",
            r"\bfailed to convert (-?\d[^\n]*?) to ",
            r"\boverflow happened on: ([^\n]+)",
            r"\boverflowing on ([^\n]+)",
            r"\boverflow converting ([^\n]+?) to ",
            r"(-?\d[\d.e+-]*) is too (?:large|small) to store in ",
            r"\bvalue of (-?(?:\d|nan|inf)[^\n]*?) is out of range",
            r"\btimestamp (-?\d[^\n]*?) out of range",
            r"\bwith value ([^\n]+?) can't be cast",
            r", value = (-?\d[\d.e+-]*\d|\d)",
            r"\bcan't parse the string value (.+) to decimal",
            r"\bparse decimal overflow \(([^\n]*)\)",
            r"\bcannot parse decimal format: (.+)",
            r"\bfailed to parse (.+) as interval",
            r"\bunable to parse (?:date|time) from ([^\n]+)",
            r"\bcannot convert \S+ (-?\d+) to datetime",
            r"\bnaive (?:date|time|datetime) with \S+ (-?\d+)",
            r"\boverflow (?:happened )?(?:on|in) \w+\((-?\d[^\n]*)\)",
            r"\boverflow in \w+ of \w+(?:\([\d, ]*\))? \(([^\n]*)\)",
            r"\b(?:date arithmetic|int64) overflow: ([^\n]+?)(?: at \[\d|\n|$)",
            r"\bdivision by zero: ([^\n]+?)(?: at \[\d|\n|$)",
            r", value (-?\d[\d.e+-]*)",
            r#"\bcast variant value ([^\s'"`].*?) to "#,
            r"\bwith column values \((.*)\) already",
        ])
    });
    let mut hidden = Vec::new();
    // Each on its own, so that no match of one can keep another from its value.
    for pattern in QUOTED_TO_THE_END.iter().chain(ENGINES.iter()) {
        let mut at = 0;
        while let Some(found) = pattern.captures_at(message, at) {
            let (whole, value) = (found.get_match(), found.get(1).expect("the value"));
            at = if value.is_empty() {
                whole.end()
            } else {
                value.end()
            };
            if !value.is_empty() && !contains_term(known, &value.as_str().to_lowercase()) {
                hidden.push(value.range());
            }
        }
    }
    hidden
}

/// What `message` quotes, unless `known` says it. A stored value may
/// hold quotes and parentheses itself, so where it ends is only believed when
/// nothing after it could still belong to it; otherwise the rest goes too.
fn quoted_values(known: &str, message: &str) -> Vec<Range<usize>> {
    // An apostrophe inside a word opens nothing.
    static OPENS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)(?:^|\W)(?P<quote>['"])|(?P<tick>`)|(?:=\s*|\bvalues? is |\bcontains )(?P<paren>\()|\bvalues?:\s*(?P<bare>[^\s'"`(])"#,
        )
        .expect("a valid pattern")
    });
    // What is quoted after these words is a name when it looks like one. Only
    // phrases of messages that say a name there: `relation "…" does not exist`,
    // for one, can be about any text that a query looks up.
    static NAMED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?i)(?:\bconstraint|\btrigger|\bunique index"#,
            r#"|\b(?:(?:key|row) in|on the) object"#,
            r#"|(?:\b(?:for|in|into)|,) column|(?:\b(?:for|from|in|on)|,) table"#,
            r#"|\b(?:for|of) relation|(?:\b(?:for|in)|,) database|, schema)\s+$"#,
        ))
        .expect("a valid pattern")
    });
    static VALUE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:\bentry|\bvalues?:?|\bstring|\btype [\w ]+:|\benum [\w.]+:)\s*$")
            .expect("a valid pattern")
    });
    // What the databases say after a quoted value, to the end.
    static AFTER_QUOTE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?i)^(?: for column [^\s]+(?: at row \d+)?"#,
            r#"| for function [\w.]+"#,
            r#"| to data type \w+(?: ?\([\d, ]*\))?"#,
            r#"| to (?:a |an )?\w+)?[\s.;,:)]*(?:The statement has been terminated\.\s*)?$"#,
        ))
        .expect("a valid pattern")
    });
    // MySQL names the key after a value that is taken, and only there.
    static DUPLICATE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\bduplicate entry\s*$").expect("a valid pattern"));
    static AFTER_DUPLICATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)^ for key ['"][^'"\s]*['"][\s.;,:)]*(?:The statement has been terminated\.\s*)?$"#,
        )
        .expect("a valid pattern")
    });
    static AFTER_PAREN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?i)^(?: already exists| is duplicated"#,
            r#"| is (?:not present in|still referenced from) table "[^"\s]*")?"#,
            r#"[\s.;,]*(?:The statement has been terminated\.\s*)?$"#,
        ))
        .expect("a valid pattern")
    });
    // Where a value ends for certain, by where it starts.
    let ends: Vec<(usize, usize)> = QUOTED_TO_THE_END
        .iter()
        .filter_map(|pattern| pattern.captures(message)?.get(1))
        .map(|value| (value.start(), value.end()))
        .collect();
    let mut hidden = Vec::new();
    // Where the name of the key starts that a duplicate entry is told with.
    let mut key = None;
    let mut at = 0;
    while let Some(open) = OPENS.captures_at(message, at) {
        // The value as it starts, and where it ends if that is certain.
        let (start, end) = if let Some(bare) = open.name("bare") {
            (bare.start(), None)
        } else if let Some(paren) = open.name("paren") {
            let start = paren.end();
            let close = message[start..]
                .rmatch_indices(')')
                .map(|(i, _)| start + i)
                .find(|i| AFTER_PAREN.is_match(&message[i + 1..]));
            (start, close)
        } else {
            let mark = open
                .name("quote")
                .or(open.name("tick"))
                .expect("one of them");
            let (start, quote) = (mark.end(), mark.as_str());
            let before = last_words(&message[..mark.start()]);
            let first = first_close(message, start, quote);
            let rest = |i: usize| &message[i + quote.len()..];
            let is_value = VALUE.is_match(before);
            if let Some(first) = first.filter(|_| !is_value) {
                let text = &message[start..first];
                let is_name = (key == Some(start) || NAMED.is_match(before))
                    && text
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_.$-".contains(c));
                if text.is_empty() || is_name || contains_term(known, &text.to_lowercase()) {
                    at = first + quote.len();
                    continue;
                }
            }
            let is_duplicate = DUPLICATE.is_match(before);
            let certain = ends
                .iter()
                .find(|(from, to)| *from == start && !rest(*to).contains(['\'', '"', '`']));
            let end = match first {
                _ if certain.is_some() => certain.map(|(_, to)| *to),
                Some(first) if !rest(first).contains(quote) => Some(first),
                _ => {
                    let is_end = |i: usize| {
                        AFTER_QUOTE.is_match(rest(i))
                            || is_duplicate && AFTER_DUPLICATE.is_match(rest(i))
                    };
                    let ends = |says_more: bool| {
                        message[start..]
                            .rmatch_indices(quote)
                            .map(|(i, _)| start + i)
                            .filter(|i| is_end(*i))
                            .find(|i| !says_more || rest(*i).contains(char::is_alphabetic))
                    };
                    // `'…' for key 'name'` ends in a quote that is not the value's.
                    ends(true).or_else(|| ends(false))
                }
            };
            if let Some(end) =
                end.filter(|end| is_duplicate && AFTER_DUPLICATE.is_match(rest(*end)))
            {
                key = Some(end + quote.len() + " for key '".len());
            }
            (start, end)
        };
        let value = &message[start..end.unwrap_or(message.len())];
        let said = value.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
        if end.is_some() && (value.is_empty() || contains_term(known, &said.to_lowercase())) {
            at = end.map_or(message.len(), |end| end + 1);
            continue;
        }
        hidden.push(start..end.unwrap_or(message.len()));
        at = end.map_or(message.len(), |end| end + 1);
        if at >= message.len() {
            break;
        }
    }
    hidden
}

/// The end of `text` back to the last mark that cannot be part of the words
/// before a value, so that a long text is not read again for every quote.
fn last_words(text: &str) -> &str {
    let mark = |c: char| c.is_ascii_punctuation() && !"_.:".contains(c);
    &text[text.rfind(mark).unwrap_or(0)..]
}

/// The user and host in the two messages of MySQL and MariaDB that quote names
/// and no stored value. Only when nothing else is in the message: a
/// trigger of the user's own may say anything, under its own number.
fn users_of_a_mysql_error(message: &str) -> Option<Vec<Range<usize>>> {
    const NAME: &str = MYSQL_NAME;
    static FOREIGN_KEY: LazyLock<regex::Regex> = LazyLock::new(|| {
        let table = format!(r"`{NAME}`(?:\.`{NAME}`)?");
        let columns = format!(r"\(`{NAME}`(?:, `{NAME}`)*\)");
        regex::Regex::new(&format!(
            concat!(
                r"^[\w :]*`?ERROR 14(?:51|52) \(23000\): ",
                r"Cannot (?:add or update a child|delete or update a parent) row: ",
                r"a foreign key constraint fails \({table}, CONSTRAINT `{NAME}` ",
                r"FOREIGN KEY {columns} REFERENCES {table} {columns}",
                r"(?: ON (?:DELETE|UPDATE) (?:CASCADE|RESTRICT|NO ACTION|SET NULL|SET DEFAULT))*",
                r"\)[`'.\s]*$",
            ),
            table = table,
            columns = columns,
            NAME = NAME,
        ))
        .expect("a valid pattern")
    });
    static DENIED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(&format!(
            concat!(
                r"^([\w :]*`?ERROR 114[23] \(42000\): [A-Z]+(?: [A-Z]+)?(?:, ?[A-Z]+)* ",
                r"command denied to user )'([^']*'@'[^']*)'",
                r"( for (?:column '{NAME}' in )?table (?:'{NAME}'|`{NAME}`(?:\.`{NAME}`)?)[`'.\s]*)$",
            ),
            NAME = NAME,
        ))
        .expect("a valid pattern")
    });
    if FOREIGN_KEY.is_match(message) {
        return Some(Vec::new());
    }
    let user = DENIED.captures(message)?.get(2)?;
    Some(vec![user.range()])
}

/// The first `quote` from `start` that is neither doubled nor followed by a
/// letter, as the one in `O'Brien`.
fn first_close(message: &str, start: usize, quote: &str) -> Option<usize> {
    let mut at = start;
    while let Some(found) = message[at..].find(quote).map(|i| at + i) {
        let after = &message[found + quote.len()..];
        if after.starts_with(quote) && quote != "`" {
            at = found + 2 * quote.len();
        } else if after.starts_with(|c: char| c.is_alphanumeric() || c == '_') && quote != "`" {
            at = found + quote.len();
        } else {
            return Some(found);
        }
    }
    None
}

/// `text` without the `values`, wherever it says one as a term of its own.
pub fn without_values(text: &str, values: &[&str]) -> String {
    // The longest first: `ann` must not leave the rest of `ann smith`.
    let mut values: Vec<&str> = values.iter().copied().filter(|v| !v.is_empty()).collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let found = values
            .iter()
            .find(|value| text[at..].starts_with(**value) && is_term(text, at, at + value.len()));
        match found {
            Some(value) => {
                out.push_str(MASKED);
                at += value.len();
            }
            None => {
                out.push(c);
                at += c.len_utf8();
            }
        }
    }
    out
}

/// Whether `text[at..end]` is a term of its own, not part of a longer one.
fn is_term(text: &str, at: usize, end: usize) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    !text[..at].chars().next_back().is_some_and(is_word)
        && !text[end..].chars().next().is_some_and(is_word)
}

/// Whether `text` says `term` as a term of its own, not inside a longer one.
fn contains_term(text: &str, term: &str) -> bool {
    text.match_indices(term)
        .any(|(at, _)| is_term(text, at, at + term.len()))
}

/// Different words of a text that are paired to look for a `table.column`.
const MAX_PAIRED_WORDS: usize = 400;

/// A part of a statement: a name (and whether it was quoted) or one other
/// character. Strings count as `'`, numbers and comments are left out.
#[derive(Debug, Clone, PartialEq)]
enum Lexeme {
    Name(String, bool),
    Mark(char),
}

impl Lexeme {
    fn is(&self, keyword: &str) -> bool {
        matches!(self, Lexeme::Name(word, false) if word.eq_ignore_ascii_case(keyword))
    }
}

/// How an engine tells comments and strings from code, where they differ.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Reading {
    /// `5--1` is a sum: `--` is a comment only before a space (MySQL).
    dash_needs_space: bool,
    /// `#` starts a comment (MySQL, BigQuery).
    hash_comments: bool,
    /// `\'` and `\"` do not end a string (MySQL, ClickHouse, BigQuery).
    backslash: bool,
    /// `\'` does not end `E'…'`, whatever other strings do (PostgreSQL).
    escape_strings: bool,
    /// `$q$…$q$` is a string (PostgreSQL).
    tagged_dollars: bool,
    /// `/* /* */ */` is one comment (PostgreSQL, SQL Server).
    nested_comments: bool,
    /// `'''…'''` and `"""…"""` are strings (BigQuery).
    triple_quotes: bool,
    /// What is in `/*! … */` runs (MySQL).
    runs_comments: bool,
    /// `[` starts an array or an index, not a name (all but SQL Server and
    /// SQLite). It matters where the two end differently.
    arrays: bool,
    /// `//` starts a comment (Snowflake). Not among [`Reading::all`].
    slash_comments: bool,
}

impl Reading {
    /// The ways in which engines could read `sql`, the plain one first. Each
    /// is there only when `sql` has something it reads differently.
    /// `arrays`: whether a `[` could start an array.
    fn all(sql: &str, arrays: bool) -> Vec<Self> {
        let both = |differs: bool| {
            if differs {
                &[false, true][..]
            } else {
                &[false]
            }
        };
        let mut all = Vec::new();
        for &dash_needs_space in both(sql.contains("--")) {
            for &hash_comments in both(sql.contains('#')) {
                for &backslash in both(sql.contains("\\'") || sql.contains("\\\"")) {
                    for &arrays in both(arrays) {
                        all.push(Self {
                            dash_needs_space,
                            hash_comments,
                            backslash,
                            arrays,
                            ..Self::default()
                        });
                    }
                }
            }
        }
        // One reading for each engine from here on: every mix of these with
        // the ones above would be too many.
        let nested_comments = sql.matches("/*").nth(1).is_some();
        let escape_strings = sql.contains("E'") || sql.contains("e'");
        if nested_comments || escape_strings && sql.contains('\\') || has_tagged_dollar(sql) {
            all.push(Self {
                escape_strings: true,
                tagged_dollars: true,
                nested_comments: true,
                arrays,
                ..Self::default()
            });
        }
        // SQL Server, where `$q$` and `E'\'` are nothing special.
        if nested_comments {
            all.push(Self {
                nested_comments,
                ..Self::default()
            });
        }
        if sql.contains("'''") || sql.contains("\"\"\"") {
            all.push(Self {
                hash_comments: true,
                backslash: true,
                triple_quotes: true,
                arrays,
                ..Self::default()
            });
        }
        if runs_comments(sql) {
            all.push(Self {
                dash_needs_space: true,
                hash_comments: true,
                backslash: true,
                runs_comments: true,
                arrays,
                ..Self::default()
            });
        }
        all
    }
}

/// Whether MySQL, MariaDB or TiDB runs a comment of `sql`.
fn runs_comments(sql: &str) -> bool {
    sql.match_indices("/*")
        .any(|(at, _)| code_marker(&sql[at + 2..]).is_some())
}

/// How long the `!50100` is that makes MySQL, MariaDB or TiDB run the comment
/// whose text this is.
fn code_marker(comment: &str) -> Option<usize> {
    let marker = ["!", "m!", "M!", "t!", "T!"]
        .iter()
        .find(|marker| comment.starts_with(**marker))?;
    let version = comment[marker.len()..].bytes();
    Some(marker.len() + version.take_while(u8::is_ascii_digit).count())
}

/// Whether `sql` has a `$q$`. `$1` is a parameter, and `$$` is a string in
/// every reading.
fn has_tagged_dollar(sql: &str) -> bool {
    let mut parts = sql.split('$').skip(1).peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() && is_dollar_tag(part.chars()) {
            return true;
        }
    }
    false
}

fn is_dollar_tag(tag: impl Iterator<Item = char>) -> bool {
    let mut tag = tag.peekable();
    tag.peek().is_some_and(|c| c.is_alphabetic() || *c == '_') && tag.all(is_tag)
}

fn is_tag(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || is_combining_mark(c)
}

/// What follows each `[` of `sql`, up to the next bracket.
fn in_brackets(sql: &str) -> impl Iterator<Item = &str> {
    let parts = sql.split('[').skip(1);
    parts.map(|part| part.split_once(']').map_or(part, |(own, _)| own))
}

/// Whether a `[` is likely to end elsewhere as a name than as an array: at a
/// `]]`, or at a `]` in a string or a comment.
fn brackets_differ(sql: &str) -> bool {
    let opens = |own: &str| {
        let quotes = ['\'', '"', '`'];
        let odd = |quote| own.matches(quote).count() % 2 == 1;
        let mut open = None;
        for c in own.chars().filter(|c| quotes.contains(c)) {
            match open {
                None => open = Some(c),
                Some(quote) if quote == c => open = None,
                Some(_) => {}
            }
        }
        open.is_some()
            || quotes.into_iter().any(odd)
            || ["\\", "--", "/*", "//", "#", "$"]
                .iter()
                .any(|open| own.contains(open))
    };
    sql.contains("]]") || in_brackets(sql).any(opens)
}

/// The names in `sql`, as [`names_in_sql`] finds them, and those that a KQL
/// query has in quotes. In a DAX query, which has one reading, `'Sales Orders'`
/// is a table and `"a"` a string.
pub fn identifiers(sql: &str) -> Vec<String> {
    identifiers_on(None, sql)
}

/// As [`identifiers`], for a query that ran on `engine`, if that is known.
pub fn identifiers_on(engine: Option<DatabaseType>, sql: &str) -> Vec<String> {
    let dax = match engine {
        Some(engine) if !engine.is_dax() => None,
        _ => dax::Dax::read(sql),
    };
    let certain = dax.as_ref().is_some_and(|dax| dax.certain);
    let mut words = dax.map(|dax| dax.names).unwrap_or_default();
    if certain {
        return words;
    }
    words.extend(names_in_sql(sql));
    let mut seen: std::collections::HashSet<String> = words.iter().cloned().collect();
    for name in trace::quoted_kql_names(engine.map(|own| own.is_kql()), sql) {
        if seen.insert(name.clone()) {
            words.push(name);
        }
    }
    words
}

/// Identifier-shaped words in `sql`, string literals and comments left out.
/// The engine is not known here, so where engines disagree about what is a
/// comment or a string, the words under every reading count: a word too many
/// can only hide more.
fn names_in_sql(sql: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // `[u.email]` is one name to SQL Server and has two in an array.
    for reading in Reading::all(sql, sql.contains('[')) {
        for token in lexemes_as(sql, reading) {
            if let Lexeme::Name(name, _) = token
                && (seen.insert(name.clone()) || reading == Reading::default())
            {
                words.push(name);
            }
        }
    }
    words
}

/// The `$q$` that `chars` start with.
fn dollar_tag(chars: &[char]) -> Option<&[char]> {
    let length = chars
        .iter()
        .skip(1)
        .position(|c| *c == '$' || !is_tag(*c))?;
    let tag = &chars[..length + 2];
    (tag.ends_with(&['$']) && is_dollar_tag(tag[1..=length].iter().copied())).then_some(tag)
}

fn lexemes(sql: &str) -> Vec<Lexeme> {
    lexemes_as(sql, Reading::default())
}

fn lexemes_as(sql: &str, reading: Reading) -> Vec<Lexeme> {
    let chars: Vec<char> = sql.chars().collect();
    let starts = |at: usize, text: &[char]| chars[at..].starts_with(text);
    // An accent can be a character of its own.
    let goes_on = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$') || is_combining_mark(c);
    let mut runs = false;
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if reading.triple_quotes && matches!(c, '\'' | '"') && starts(i, &[c; 3]) {
            i += 3;
            while i < chars.len() && !starts(i, &[c; 3]) {
                i += if chars[i] == '\\' { 2 } else { 1 };
            }
            i += 3;
            out.push(Lexeme::Mark('\''));
        } else if c == '\'' {
            let escapes = reading.escape_strings
                && i > 0
                && matches!(chars[i - 1], 'e' | 'E')
                && (i < 2 || !goes_on(chars[i - 2]));
            i += 1;
            while i < chars.len() {
                if (reading.backslash || escapes) && chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            out.push(Lexeme::Mark('\''));
        } else if (c == '-'
            && chars.get(i + 1) == Some(&'-')
            && !(reading.dash_needs_space
                && chars.get(i + 2).is_some_and(|&c| c > ' ' && c != '\x7f')))
            || (c == '#' && reading.hash_comments)
            || (reading.slash_comments && starts(i, &['/', '/']))
        {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if runs && starts(i, &['*', '/']) {
            runs = false;
            i += 2;
        } else if starts(i, &['/', '*']) {
            i += 2;
            if reading.runs_comments {
                let marker: String = chars[i..].iter().take(2).collect();
                if let Some(length) = code_marker(&marker) {
                    runs = true;
                    i += length;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    continue;
                }
            }
            let mut open = 1;
            while i < chars.len() && open > 0 {
                if starts(i, &['*', '/']) {
                    open -= 1;
                    i += 2;
                } else if reading.nested_comments && starts(i, &['/', '*']) {
                    open += 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == '$' && chars.get(i + 1) == Some(&'$') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '$' && chars.get(i + 1) == Some(&'$') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if let Some(tag) = (reading.tagged_dollars && c == '$')
            .then(|| dollar_tag(&chars[i..]))
            .flatten()
        {
            i += tag.len();
            while i < chars.len() && !starts(i, tag) {
                i += 1;
            }
            i += tag.len();
            out.push(Lexeme::Mark('\''));
        } else if let Some(close) = match c {
            '[' if !reading.arrays => Some(']'),
            '"' => Some('"'),
            '`' => Some('`'),
            _ => None,
        } {
            i += 1;
            let mut name = String::new();
            while i < chars.len() {
                if reading.backslash && close == '"' && chars[i] == '\\' {
                    i += 1;
                    name.extend(chars.get(i));
                    i += 1;
                    continue;
                }
                if chars[i] == close {
                    // A doubled closing quote is one character of the name.
                    if chars.get(i + 1) != Some(&close) {
                        break;
                    }
                    i += 1;
                }
                name.push(chars[i]);
                i += 1;
            }
            out.push(Lexeme::Name(name, true));
            i += 1;
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && goes_on(chars[i]) {
                i += 1;
            }
            out.push(Lexeme::Name(chars[start..i].iter().collect(), false));
        } else {
            if !c.is_whitespace() {
                out.push(Lexeme::Mark(c));
            }
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_matches_in_any_case_in_any_script() {
        for (pattern, name) in [
            ("contraseña", "CONTRASEÑA"),
            ("CONTRASEÑA", "contraseña"),
            ("*contraseña*", "HASH_CONTRASEÑA_2"),
            ("пароль", "Пароль"),
            ("πελάτης", "ΠΕΛΆΤΗΣ"),
            ("ΠΕΛΆΤΗΣ", "πελάτης"),
            ("πελάτησ", "πελάτης"),
            ("isim", "İSİM"),
            ("İsim", "İSIM"),
            ("ısı", "ISI"),
            ("straße", "STRAẞE"),
            // One character of the name for each `?`.
            ("?sim", "İSIM"),
            ("stra?e", "STRAßE"),
        ] {
            assert!(glob_match(pattern, name), "{pattern} {name}");
        }
        assert!(!glob_match("contrasena", "contraseña"));
        // Whatever matched when only `A` to `Z` counted still does.
        let names = [
            "İ", "ı", "ß", "ẞ", "ς", "σ", "Σ", "ŉ", "ﬁ", "K", "Å", "ſ", "ǅ", "ñ", "Я", "*", "?",
        ];
        for a in names {
            for b in names {
                for (pattern, name) in [
                    (a.to_string(), b.to_string()),
                    (format!("?{a}"), format!("X{b}")),
                ] {
                    let before = pattern_matches_ascii_case(&pattern, &name);
                    assert!(!before || glob_match(&pattern, &name), "{pattern} {name}");
                }
            }
        }
    }

    /// Whichever engine it is, a rule for a whole table sees the table.
    #[test]
    fn the_names_of_a_statement_do_not_depend_on_the_engine() {
        for sql in [
            "SELECT 5--1 AS n, email FROM users",
            "SELECT 5 # don't\n, email FROM users",
            r"SELECT 'it\'s' AS n, email FROM users",
            r"SELECT 'it\'s' AS n, 5--1, email # don't
              FROM users",
            "SELECT 5 --don't\n, email FROM users",
            r"SELECT 'C:\' AS n, email FROM users",
            r#"SELECT "6\" pipe" AS n, email FROM users"#,
            r#"SELECT "it's", "6\"", email FROM users"#,
            "SELECT ARRAY[[1,2],[3,4]] AS n, email FROM users",
            "SELECT m[keys[1]] AS n, email FROM users",
            "SELECT [a]]b] AS n, email FROM [users]",
            "SELECT ARRAY['a]', 'x'] AS n, email FROM users",
            "SELECT m['a]'] AS n, email FROM users",
            r"SELECT ['a\'b]', 'x'] AS n, email FROM users",
            r#"SELECT ["a]", "x"] AS n, email FROM users"#,
            "SELECT ARRAY[1, -- ] it's\n 2] AS n, email FROM users",
            "SELECT ARRAY[u.email] AS n FROM users u",
            r#"SELECT ["a'b" || 'c]'] AS n, email FROM users"#,
            "SELECT ARRAY[(SELECT max(email) FROM users)] AS n",
        ] {
            let words = identifiers(sql);
            for word in ["SELECT", "email", "users"] {
                assert!(words.iter().any(|w| w == word), "{word}: {sql}: {words:?}");
            }
            let own = MaskingOverrides {
                include: vec![MaskRule {
                    pattern: "users.*".into(),
                    scope: RuleScope::TableDotColumn,
                }],
                exclude: vec![],
            };
            let rules = MaskingRules::default();
            assert!(
                should_mask_result(&rules, &own, "email", None, Some(&words)),
                "{sql}"
            );
            let error = "Incorrect integer value: 'planted' for column 'n' at row 1";
            let none = MaskingOverrides::default();
            let whole = mask_error_values(&rules, &none, sql, error);
            assert!(whole.contains("planted"), "{sql}: {whole}");
            let own = MaskingOverrides {
                include: vec![col("email")],
                exclude: vec![],
            };
            let shown = mask_error_values(&rules, &own, sql, error);
            assert!(!shown.contains("planted"), "{sql}: {shown}");
        }
        assert_eq!(
            identifiers("SELECT a FROM t -- b"),
            ["SELECT", "a", "FROM", "t"]
        );
        // A long script with every kind of comment is still read in one pass each.
        let long: String = (0..60_000)
            .map(|n| format!("INSERT INTO t{n} VALUES ('it\\'s', a[b[1]]) # don't\n--x{n}\n"))
            .collect();
        let start = std::time::Instant::now();
        assert!(identifiers(&long).iter().any(|word| word == "t59999"));
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
        // Nor does a comment or a string without an end take a pass of its own.
        let many = |open: &dyn Fn(usize) -> String| (0..60_000).map(open).collect::<String>();
        let long_tag = format!("${}$ ", "a".repeat(30_000));
        for open in [
            many(&|_| "/* ".into()),
            many(&|_| "/*! ".into()),
            many(&|_| "$a$ $b$ ".into()),
            many(&|n| format!("$a{n}$ ")),
            many(&|_| "$a".into()),
            many(&|_| "\"\"\" ".into()),
            many(&|_| "''' ".into()),
            many(&|_| "''' \"\"\" $a$ /* /*! E'\\' ".into()),
            format!("{long_tag}{}", "$aaaa ".repeat(60_000)),
            format!("{long_tag}{}", "a".repeat(300_000)),
        ] {
            let sql = format!("SELECT email FROM users {open}");
            let start = std::time::Instant::now();
            assert!(identifiers(&sql).iter().any(|word| word == "users"));
            let opener: String = open.chars().take(12).collect();
            let took = start.elapsed();
            assert!(took.as_secs() < 20, "{opener}: {took:?}");
        }
    }

    #[test]
    fn the_names_after_a_string_or_comment_of_one_engine_are_found() {
        for sql in [
            // PostgreSQL.
            "SELECT $q$it's$q$ AS n, email FROM users",
            "SELECT $q$ $r$ it's $q$ AS n, email FROM users",
            r"SELECT E'it\'s', 'C:\' AS n, email FROM users",
            r"SELECT e'\\', E'it\'s', 'C:\' AS n, email FROM users",
            "SELECT 1 /* /* */ don't */, email FROM users",
            "SELECT $q$/*$q$, E'\\'' /* /* */ don't */, email FROM users",
            // SQL Server.
            "SELECT $q$ /* /* */ don't */, email FROM users",
            // BigQuery.
            "SELECT '''it's''' AS n, email FROM users",
            "SELECT \"\"\"6\" it's\"\"\" AS n, email FROM users",
            r"SELECT '''\'''it's''' AS n, email FROM users",
            // MySQL, MariaDB and TiDB.
            "SELECT email FROM /*! users */",
            "SELECT email FROM /*!50100 users*/ WHERE 1",
            "SELECT /*M!100100 5--1, */ email /*! FROM */ /*!users*/",
            "SELECT email /*T! FROM users */",
            "SELECT email /*! AS n */* 2 FROM /*! users */",
        ] {
            let words = identifiers(sql);
            for word in ["SELECT", "email", "users"] {
                assert!(words.iter().any(|w| w == word), "{word}: {sql}: {words:?}");
            }
        }
    }

    #[test]
    fn another_reading_only_adds_names() {
        for sql in [
            "SELECT a, $q$b$q$, c /* /* d */ e */ FROM t",
            "SELECT '''a''' AS b, 'it''s', \"c\" /*! , d */ FROM t",
            r"SELECT E'a\' AS b, c FROM t WHERE d = 'x'",
        ] {
            let plain: Vec<String> = lexemes(sql)
                .into_iter()
                .filter_map(|token| match token {
                    Lexeme::Name(name, _) => Some(name),
                    Lexeme::Mark(_) => None,
                })
                .collect();
            let words = identifiers(sql);
            assert!(words.starts_with(&plain), "{sql}: {words:?}");
            let more = &words[plain.len()..];
            let once: std::collections::BTreeSet<&String> = more.iter().collect();
            assert_eq!(once.len(), more.len(), "{sql}: {words:?}");
            assert!(!more.iter().any(|word| plain.contains(word)), "{sql}");
        }
        // Nothing in these is read in another way.
        for sql in [
            "SELECT $1, $2 FROM t /* a */",
            "SELECT $$a b$$, a$b FROM t",
            "SELECT 'it''s', E'a' FROM t",
        ] {
            assert_eq!(Reading::all(sql, false), [Reading::default()], "{sql}");
        }
    }

    #[test]
    fn a_name_with_an_accent_is_whole_in_every_reading_but_dax_has_one() {
        let name = "contrasen\u{303}a";
        for start in ["5--1 AS n", r"'it\'s' AS n", "5 # don't\n"] {
            let words = identifiers(&format!("SELECT {start}, {name} FROM users"));
            assert!(words.iter().any(|word| word == name), "{start}: {words:?}");
        }
        let sql = "EVALUATE FILTER(Sales, Sales[City] = \"it\\'s #1\") --Email";
        assert_eq!(identifiers(sql), ["Sales", "Sales", "City"]);
    }

    /// The plain definition of a glob.
    fn glob_by_definition(pat: &[char], txt: &[char]) -> bool {
        match (pat.first(), txt.first()) {
            (None, first) => first.is_none(),
            (Some('*'), first) => {
                glob_by_definition(&pat[1..], txt)
                    || first.is_some() && glob_by_definition(pat, &txt[1..])
            }
            (Some(own), Some(c)) => {
                (*own == '?' || own == c) && glob_by_definition(&pat[1..], &txt[1..])
            }
            (Some(_), None) => false,
        }
    }

    #[test]
    fn a_glob_matches_what_it_means_and_a_long_text() {
        let every = |letters: &[char], longest: usize| {
            let mut all = vec![Vec::new()];
            let mut last = all.clone();
            for _ in 0..longest {
                last = last
                    .iter()
                    .flat_map(|text: &Vec<char>| {
                        letters.iter().map(|c| [text.as_slice(), &[*c]].concat())
                    })
                    .collect();
                all.extend(last.clone());
            }
            all
        };
        let texts = every(&['a', 'b', '*'], 5);
        for pat in every(&['a', 'b', '*', '?'], 5) {
            for txt in &texts {
                let expected = glob_by_definition(&pat, txt);
                assert_eq!(glob_match_chars(&pat, txt), expected, "{pat:?} {txt:?}");
            }
        }
        let long = "z".repeat(1_000_000);
        assert!(!glob_match("*email*", &long));
        assert!(glob_match("*z?z*", &long));
    }

    /// `Ñ` and `ñ` can be two columns, so nothing hidden is shown for it.
    #[test]
    fn an_exemption_does_not_match_more_than_it_did() {
        let own = |exclude: &str| MaskingOverrides {
            include: vec![col("*contrase*")],
            exclude: vec![col(exclude)],
        };
        let masked = |exclude: &str, name: &str| {
            should_mask(&MaskingRules::default(), &own(exclude), name, None)
        };
        assert!(masked("contraseña", "CONTRASEÑA"));
        assert!(!masked("contraseña", "Contraseña"));
        assert!(!masked("CONTRASEÑA", "CONTRASEÑA"));
        assert!(!masked("contrasena", "CONTRASENA"));
        assert!(!masked("/contraseña/", "CONTRASEÑA"));
    }

    /// `ñ` can be stored as an `n` and an accent.
    #[test]
    fn a_rule_covers_an_accent_that_is_a_character_of_its_own() {
        let rules = MaskingRules::default();
        let include = |rule: MaskRule| MaskingOverrides {
            include: vec![rule],
            exclude: vec![],
        };
        for (one, other) in [
            ("contraseña", "contrasen\u{303}a"),
            ("contraseña", "CONTRASEN\u{303}A"),
            ("πελάτης", "ΠΕΛΑ\u{301}ΤΗΣ"),
            ("ǰ", "J\u{30c}"),
        ] {
            for (rule, name) in [(one, other), (other, one)] {
                assert!(same_name(rule, name), "{rule} {name}");
                let column = format!("Sales[{name}]");
                assert!(names_model_column(rule, &column), "{rule} {name}");
                let hash = format!("{name}_hash");
                for (rule, name) in [
                    (rule.to_string(), name),
                    (format!("*{rule}*"), hash.as_str()),
                    (rule.to_string(), column.as_str()),
                    (format!("sales[{rule}]"), column.as_str()),
                ] {
                    let own = include(col(&rule));
                    assert!(should_mask(&rules, &own, name, None), "{rule} {name}");
                }
                for schema in ["", "dbo."] {
                    let own = include(table_rule(&format!("{schema}users.{rule}")));
                    let masked = table_column_is_masked(&rules, &own, None, "users", name);
                    assert!(masked, "{schema} {rule} {name}");
                }
            }
        }
        let (one, other) = ("contraseña", "contrasen\u{303}a");
        for (rule, name) in [(one, other), (other, one)] {
            for own in [
                include(col(&format!("/^{rule}$/"))),
                include(table_rule(&format!("/^users\\.{rule}$/"))),
                include(table_rule(&format!("/^dbo\\.users\\.{rule}$/"))),
            ] {
                let masked = table_column_is_masked(&rules, &own, None, "users", name);
                assert!(masked, "{own:?} {name}");
                assert!(should_mask_result(&rules, &own, name, None, Some(&[])));
            }
            // Each of the two is looked for on its own.
            for pattern in [
                format!("users.{rule}"),
                format!("/^users\\.{rule}$/"),
                format!("Users[{rule}]"),
            ] {
                let own = include(table_rule(&pattern));
                for sql in [
                    format!("users | project x = {name}"),
                    format!("SELECT {name} + 1 FROM users"),
                ] {
                    let words = identifiers(&sql);
                    let found = mentions_masked_column(Names::Other, &rules, &own, &words);
                    assert!(found, "{pattern}: {sql}");
                }
            }
        }
        // What matched as it is written still does.
        for pattern in ["contrasen?a", "/^contrasen.a$/", "contrasen*"] {
            assert!(should_mask(&rules, &include(col(pattern)), other, None));
        }
        assert!(!same_name("contrasena", other));
        assert!(!should_mask(&rules, &include(col("contrasena")), one, None));
    }

    #[test]
    fn an_exemption_is_for_accents_as_they_are_written() {
        let masked = |exclude: MaskRule, name: &str| {
            let own = MaskingOverrides {
                include: vec![col("*")],
                exclude: vec![exclude],
            };
            should_mask(&MaskingRules::default(), &own, name, Some("t"))
        };
        for (one, other) in [("año", "an\u{303}o"), ("an\u{303}o", "año")] {
            for exclude in [
                col(one),
                col(&format!("/^{one}$/")),
                table_rule(&format!("t.{one}")),
            ] {
                assert!(!masked(exclude.clone(), one), "{exclude:?}");
                assert!(masked(exclude.clone(), other), "{exclude:?}");
            }
            let exclude = col(&format!("Sales[{one}]"));
            assert!(!masked(exclude.clone(), &format!("Sales[{one}]")));
            assert!(masked(exclude, &format!("Sales[{other}]")));
        }
    }

    /// The grid asks this for every column of a result.
    #[test]
    fn a_pattern_is_compiled_once() {
        let rules = MaskingRules::default();
        let overrides = MaskingOverrides {
            include: (0..5)
                .map(|n| table_rule(&format!(r"/^table{n}\.(email|phone{n})$/")))
                .collect(),
            exclude: vec![],
        };
        let words: Vec<String> = (0..150).map(|n| format!("word{n}")).collect();
        let check = |columns: std::ops::Range<usize>| {
            for n in columns {
                let name = format!("column{n}");
                let words = Some(words.as_slice());
                assert!(!should_mask_result(&rules, &overrides, &name, None, words));
            }
            assert!(should_mask_result(
                &rules,
                &overrides,
                "email",
                None,
                Some(&words)
            ));
            assert!(!mentions_masked_column(
                Names::Other,
                &rules,
                &overrides,
                &words
            ));
            COMPILED.get()
        };
        let once = check(0..1);
        // Each rule as a whole, and its half for the column in two ways.
        assert!(once <= 3 * 5 + rules.patterns.len(), "{once}");
        assert_eq!(check(1..50), once);
    }

    fn col(pattern: &str) -> MaskRule {
        MaskRule {
            pattern: pattern.to_string(),
            scope: RuleScope::ColumnName,
        }
    }

    fn table_rule(pattern: &str) -> MaskRule {
        MaskRule {
            pattern: pattern.to_string(),
            scope: RuleScope::TableDotColumn,
        }
    }

    #[test]
    fn glob_star_is_case_insensitive() {
        assert!(rule_matches(&col("*Password*"), "user_PASSWORD_hash", None));
        assert!(rule_matches(&col("*password*"), "users.password", None));
    }

    #[test]
    fn glob_question_mark() {
        assert!(rule_matches(&col("s?n"), "ssn", None));
        assert!(rule_matches(&col("s?n"), "san", None));
        assert!(!rule_matches(&col("s?n"), "sssn", None));
        assert!(!rule_matches(&col("s?n"), "sn", None));
    }

    #[test]
    fn exact_pattern_does_not_match_superstring() {
        assert!(rule_matches(&col("ssn"), "ssn", None));
        assert!(!rule_matches(&col("ssn"), "lessons", None));
        assert!(!rule_matches(&col("ssn"), "session", None));
    }

    #[test]
    fn star_ssn_does_not_match_lessons_or_session() {
        // `*ssn*` is a consecutive substring glob, not a subsequence. "lessons"
        // and "session" do not contain "ssn", so they are not masked by it.
        assert!(!rule_matches(&col("*ssn*"), "lessons", None));
        assert!(!rule_matches(&col("*ssn*"), "session", None));
        assert!(rule_matches(&col("*ssn*"), "user_ssn", None));
        assert!(rule_matches(&col("*ssn*"), "ssn_value", None));
        assert!(rule_matches(&col("*ssn*"), "fooSSNbar", None));
    }

    #[test]
    fn table_scope_requires_table() {
        assert!(!rule_matches(
            &table_rule("users.password"),
            "password",
            None
        ));
    }

    #[test]
    fn table_scope_matches_qualified() {
        assert!(rule_matches(
            &table_rule("users.password"),
            "password",
            Some("users")
        ));
        assert!(!rule_matches(
            &table_rule("users.password"),
            "password",
            Some("accounts")
        ));
    }

    #[test]
    fn exclude_beats_include_beats_global() {
        let global = MaskingRules::default();
        let mut overrides = MaskingOverrides::default();
        assert!(should_mask(&global, &overrides, "password_hash", None));

        overrides.include.push(col("display_name"));
        assert!(should_mask(&global, &overrides, "display_name", None));

        overrides.exclude.push(col("password_hash"));
        assert!(!should_mask(&global, &overrides, "password_hash", None));
        assert!(should_mask(&global, &overrides, "display_name", None));
    }

    #[test]
    fn disabled_masks_nothing() {
        let global = MaskingRules {
            enabled: false,
            ..MaskingRules::default()
        };
        let mut overrides = MaskingOverrides::default();
        overrides.include.push(col("anything"));
        assert!(!should_mask(&global, &overrides, "password_hash", None));
        assert!(!should_mask(&global, &overrides, "anything", None));
    }

    #[test]
    fn default_set_round_trips_json() {
        let original = MaskingRules::default();
        let json = serde_json::to_string(&original).expect("serialize");
        let back: MaskingRules = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, original);
        let empty = MaskingOverrides::default();
        assert!(should_mask(&back, &empty, "password_hash", None));
        assert!(should_mask(&back, &empty, "ssn", None));
        assert!(should_mask(&back, &empty, "user_ssn", None));
        assert!(!should_mask(&back, &empty, "lessons", None));
        assert!(!should_mask(&back, &empty, "session", None));
        assert!(!should_mask(&back, &empty, "email", None));
    }

    #[test]
    fn semantic_model_columns_are_masked_by_column_and_by_table() {
        let rule = |pattern: &str, scope| MaskRule {
            pattern: pattern.into(),
            scope,
        };
        let by_name = rule("ssn", RuleScope::ColumnName);
        let by_table = rule("customer.ssn", RuleScope::TableDotColumn);
        for column in [
            "Customer[SSN]",
            "'Customer'[SSN]",
            "[Customer].[SSN].[SSN].[MEMBER_CAPTION]",
            "[Customer].[SSN].&[123]",
        ] {
            assert!(rule_matches(&by_name, column, None), "{column}");
            assert!(rule_matches(&by_table, column, None), "{column}");
        }
        assert!(rule_matches(&by_name, "[SSN]", None));
        assert!(!rule_matches(&by_table, "Vendor[SSN]", None));
        assert!(!rule_matches(&by_name, "Customer[Name]", None));
        // Doubled quotes and brackets are one character of the name.
        for (written, table, name) in [
            ("'Ann''s list'[a]]b]", "Ann's list", "a]b"),
            ("Sales Orders[Price [USD]]]", "Sales Orders", "Price [USD]"),
        ] {
            let parts = dax_column_parts(written);
            assert_eq!(parts, Some((table.into(), name.into())), "{written}");
        }
        for other in ["Price [USD]", "[a].[b]", "email", "users.email"] {
            assert_eq!(dax_column_parts(other), None, "{other}");
        }
    }

    /// "Always mask" saves the name the grid shows.
    #[test]
    fn a_rule_named_after_a_model_column_covers_it_wherever_it_is_read() {
        let global = MaskingRules::default();
        for pattern in [
            "Sales[Email]",
            "'Sales'[Email]",
            "sales[e*]",
            "[Sales].[Email].[Email].[MEMBER_CAPTION]",
            r"/^Sales\[Email\]$/",
        ] {
            let own = MaskingOverrides {
                include: vec![col(pattern)],
                exclude: vec![],
            };
            let masked = |name, table| should_mask(&global, &own, name, table);
            assert!(masked("Email", Some("Sales")), "{pattern}");
            assert!(!masked("Email", Some("Vendor")), "{pattern}");
            assert!(!masked("City", Some("Sales")), "{pattern}");
        }
        let own = MaskingOverrides {
            include: vec![col("Sales[Email]"), col("[Top Buyer]")],
            exclude: vec![],
        };
        let words = |sql: &str| identifiers(sql);
        let shown = |name: &str, sql: &str| {
            !should_mask_result(&global, &own, name, None, Some(&words(sql)))
        };
        assert!(!shown("Sales[Email]", "EVALUATE Sales"));
        assert!(!shown("[Email]", "EVALUATE SELECTCOLUMNS(Sales, [Email])"));
        assert!(!shown("[Top Buyer]", "EVALUATE ROW(\"Top Buyer\", 1)"));
        assert!(shown("Vendor[Email]", "EVALUATE Vendor"));
        // The copy goes by its own name, so its source counts.
        assert!(!shown("t[Email]", "DEFINE TABLE t = 'Sales' EVALUATE t"));
    }

    #[test]
    fn unmasking_a_model_column_shows_that_column_only() {
        let global = MaskingRules {
            enabled: true,
            patterns: vec![col("*email*")],
        };
        let own = MaskingOverrides {
            include: vec![],
            exclude: vec![col("Sales[Email]"), col("[Email Count]")],
        };
        let masked = |name, table| should_mask_in(Names::Model, &global, &own, name, table);
        assert!(!masked("Sales[Email]", None));
        assert!(!masked("Email", Some("Sales")));
        assert!(!masked("[Email Count]", None));
        assert!(masked("Vendor[Email]", None));
        assert!(masked("Email", Some("Vendor")));
        assert!(masked("Email", None));
        assert!(masked("Email Count", Some("Sales")));
        let table = MaskingOverrides {
            include: vec![],
            exclude: vec![col("Sales*")],
        };
        let masked = |names| should_mask_in(names, &global, &table, "Sales[Email]", None);
        assert!(masked(Names::Model));
        // One name in another engine.
        assert!(!masked(Names::Other));
    }

    #[test]
    fn a_model_rule_covers_every_name_it_can_stand_for() {
        let rules = MaskingRules::default();
        let own = |pattern: &str, scope| MaskingOverrides {
            include: vec![MaskRule {
                pattern: pattern.into(),
                scope,
            }],
            exclude: vec![],
        };
        // Typed in Settings as a `table.column` rule.
        for (pattern, column) in [
            ("Sales[No. of kids]", "No. of kids"),
            ("dbo.Sales[Email]", "Email"),
        ] {
            let own = own(pattern, RuleScope::TableDotColumn);
            let masked =
                |table, column| table_column_is_masked(&rules, &own, Some("Model"), table, column);
            assert!(masked("Sales", column), "{pattern}");
            assert!(!masked("Vendor", column), "{pattern}");
            assert!(!masked("Sales", "City"), "{pattern}");
        }
        // The hierarchy `Geo` shows its level `City`.
        let level = own(
            "[Geography].[Geo].[City].[MEMBER_CAPTION]",
            RuleScope::ColumnName,
        );
        for column in ["Geography[Geo]", "Geography[City]"] {
            assert!(should_mask(&rules, &level, column, None), "{column}");
        }
        for column in ["Geography[Country]", "Store[City]"] {
            assert!(!should_mask(&rules, &level, column, None), "{column}");
        }
        let cyrillic = own("Клиенты[Имя]", RuleScope::ColumnName);
        assert!(should_mask(&rules, &cyrillic, "клиенты[ИМЯ]", None));
        assert!(should_mask(&rules, &cyrillic, "ИМЯ", Some("КЛИЕНТЫ")));
        for (pattern, column) in [
            // One character of the name for each `?`.
            ("?sim", "Kişi[İSIM]"),
            ("Kişi[?sim]", "KİŞİ[İSIM]"),
            ("πελάτησ", "Sales[ΠΕΛΆΤΗΣ]"),
            ("Sales[πελάτησ]", "Sales[πελάτης]"),
        ] {
            let own = own(pattern, RuleScope::ColumnName);
            assert!(should_mask(&rules, &own, column, None), "{pattern}");
        }
        for (written, column) in [
            ("[имя]", "Клиенты[ИМЯ]"),
            ("клиенты[имя]", "Клиенты[ИМЯ]"),
            ("isim", "Kişi[İSİM]"),
            ("πελάτησ", "Sales[πελάτης]"),
        ] {
            assert!(names_model_column(written, column), "{written}");
        }
    }

    /// `Имя` and `ИМЯ` can be two columns, in a model and in an array, too.
    #[test]
    fn an_exempt_model_column_does_not_show_one_in_another_case() {
        let masked_in = |names, exclude: MaskRule, column: &str, table| {
            let own = MaskingOverrides {
                include: vec![col("*")],
                exclude: vec![exclude],
            };
            should_mask_in(names, &MaskingRules::default(), &own, column, table)
        };
        let masked = |exclude, column, table| masked_in(Names::Model, exclude, column, table);
        for exclude in [
            col("Имя"),
            col("Клиенты[Имя]"),
            table_rule("Клиенты[Имя]"),
            table_rule("Клиенты.Имя"),
        ] {
            let masked = |column, table| masked(exclude.clone(), column, table);
            assert!(!masked("Клиенты[Имя]", None), "{exclude:?}");
            assert!(!masked("Имя", Some("Клиенты")), "{exclude:?}");
            assert!(masked("Клиенты[ИМЯ]", None), "{exclude:?}");
            assert!(masked("ИМЯ", Some("Клиенты")), "{exclude:?}");
        }
        assert!(masked(col("Клиенты[Имя]"), "КЛИЕНТЫ[Имя]", None));
        assert!(!masked(col("Sales[Email]"), "SALES[EMAIL]", None));
        let element = |column| masked_in(Names::Other, col("имена*"), column, None);
        assert!(!element("имена[0]"));
        assert!(element("ИМЕНА[0]"));
        let rule = table_rule("t.имена*");
        let element = |column| masked_in(Names::Other, rule.clone(), column, Some("t"));
        assert!(!element("имена[0]"));
        assert!(element("ИМЕНА[0]"));
    }

    /// DuckDB, Snowflake and Databricks name an array's element `emails[0]`.
    #[test]
    fn an_element_of_a_masked_array_is_masked() {
        let rules = MaskingRules::default();
        let table = |pattern: &str| MaskRule {
            pattern: pattern.into(),
            scope: RuleScope::TableDotColumn,
        };
        let sql = "SELECT u.emails[0], o.id FROM users u JOIN orders o ON o.uid = u.id";
        let words = identifiers(sql);
        for (pattern, column) in [
            ("users.email*", "emails[0]"),
            ("users.data*", "data['email']"),
            ("users.emails[0]", "emails[0]"),
        ] {
            let own = MaskingOverrides {
                include: vec![table(pattern)],
                exclude: vec![],
            };
            let masked = |table| should_mask_result(&rules, &own, column, table, Some(&words));
            assert!(masked(None), "{pattern}");
            assert!(masked(Some("users")), "{pattern}");
        }
        for (rule, table) in [
            (col("emails*"), None),
            (table("users.emails*"), Some("users")),
        ] {
            let own = MaskingOverrides {
                include: vec![col("*mail*")],
                exclude: vec![rule],
            };
            // Also a slice, and a key that Databricks writes without quotes.
            for column in ["emails[0]", "emails[1:3]", "emails[home]", "emails['a b']"] {
                assert!(!should_mask(&rules, &own, column, table), "{column}");
            }
            let in_model = should_mask_in(Names::Model, &rules, &own, "Emails[Email]", table);
            assert!(in_model);
        }
    }

    /// Databricks names `secrets['city']` so. That is no column `city`.
    #[test]
    fn an_exemption_does_not_show_an_entry_of_a_masked_map() {
        let rules = MaskingRules::default();
        for exclude in [col("city"), table_rule("secrets.city")] {
            let own = MaskingOverrides {
                include: vec![col("secret*")],
                exclude: vec![exclude],
            };
            let sql = "SELECT secrets['city'] FROM t";
            let words = identifiers(sql);
            for table in [None, Some("t")] {
                assert!(should_mask(&rules, &own, "secrets[city]", table));
                let words = Some(words.as_slice());
                let masked = should_mask_result(&rules, &own, "secrets[city]", table, words);
                assert!(masked);
            }
            // In a model it is the column `city` of the table `secrets`.
            assert!(!should_mask_in(
                Names::Model,
                &rules,
                &own,
                "secrets[city]",
                None
            ));
            assert_eq!(Names::in_result(None, sql), Names::Other);
        }
        let (model, server) = (DatabaseType::AnalysisServices, DatabaseType::SqlServer);
        for (engine, sql, names) in [
            (None, "EVALUATE secrets", Names::Model),
            (Some(model), "EVALUATE secrets", Names::Model),
            // It may call a procedure of that name.
            (Some(server), "EVALUATE secrets", Names::Other),
            (None, "DEFINE city = 10", Names::Other),
            (None, "", Names::Other),
        ] {
            assert_eq!(Names::in_result(engine, sql), names, "{engine:?} {sql}");
        }
    }

    /// The most words that are paired, each with an accent of its own. Prints
    /// the time: `cargo test -- --ignored --nocapture many_words`.
    #[test]
    #[ignore = "measures time"]
    fn many_words_with_accents_of_their_own_are_paired_in_good_time() {
        let words: Vec<String> = (0..MAX_PAIRED_WORDS)
            .map(|n| format!("an\u{303}o_{n}"))
            .collect();
        let own = MaskingOverrides {
            include: (0..5)
                .map(|n| table_rule(&format!("table{n}.*ñ{n}")))
                .collect(),
            exclude: vec![],
        };
        let start = std::time::Instant::now();
        let rules = MaskingRules::default();
        assert!(!mentions_masked_column(Names::Other, &rules, &own, &words));
        println!("{:?}", start.elapsed());
    }

    /// `DEFINE x = 10` is also a line of an Oracle script.
    #[test]
    fn an_oracle_script_is_not_read_as_dax() {
        let rules = MaskingRules::default();
        let own = MaskingOverrides {
            include: vec![MaskRule {
                pattern: "users.*".into(),
                scope: RuleScope::TableDotColumn,
            }],
            exclude: vec![],
        };
        for start in [
            "DEFINE d = 1",
            "DEFINE table = 1",
            "DEFINE table = evaluate",
        ] {
            let sql = format!(
                "{start}\nSELECT u.phone, o.id FROM \"USERS\" u JOIN orders o ON o.uid = u.id"
            );
            let words = identifiers(&sql);
            assert!(words.contains(&"USERS".to_string()), "{sql}");
            let masked = should_mask_result(&rules, &own, "phone", None, Some(&words));
            assert!(masked, "{sql}");
        }
        for sql in [
            "DEFINE d = 1\nUPDATE \"USERS\" SET a = 1 RETURNING phone",
            "DEFINE table = 1\nSELECT u.phone, evaluate FROM \"USERS\" u",
        ] {
            assert!(identifiers(sql).contains(&"USERS".to_string()), "{sql}");
        }
    }

    /// Only DAX has tables in single quotes and strings in double ones.
    #[test]
    fn the_names_in_a_dax_query() {
        let sql = "// a\n/* b */ ; EVALUATE FILTER('Sales Orders', [E]]mail] = \"Oslo\" && Region[City] <> \"\") -- c";
        assert_eq!(
            identifiers(sql),
            ["Sales Orders", "E]mail", "Region", "City"]
        );
        assert_eq!(
            identifiers("SELECT evaluate FROM \"t\" WHERE a = 'define'"),
            ["SELECT", "evaluate", "FROM", "t", "WHERE", "a"]
        );
    }

    #[test]
    fn a_model_does_not_quote_a_masked_value_in_an_error() {
        let rules = MaskingRules::default();
        let own = MaskingOverrides {
            include: vec![col("Sales[Email]")],
            exclude: vec![],
        };
        // Nothing here names the column.
        let sql = "EVALUATE FILTER(Sales, VALUE(SELECTEDVALUE(Sales[City])) > 1)";
        let message = "Cannot convert value 'ann@x.org' of type Text to type Number.";
        let out = mask_error_values(&rules, &own, sql, message);
        assert_eq!(
            out,
            "Cannot convert value '[masked]' of type Text to type Number."
        );
        let message = "Column 'City' in table 'Sales' cannot be found.";
        assert_eq!(mask_error_values(&rules, &own, sql, message), message);
    }

    #[test]
    fn a_name_with_a_dot_in_it_is_matched_whole() {
        for name in ["Customer No.", "Customer No. (email)", "No.of kids"] {
            assert!(rule_matches(&col(name), name, None), "{name}");
            let table = format!("Sales.{name}");
            assert!(rule_matches(&table_rule(&table), name, Some("Sales")));
        }
        assert!(rule_matches(&col("*customer*"), "Customer No.", None));
        assert!(rule_matches(&col("password"), "users.password", None));
        assert!(rule_matches(&col("password"), "my-users.password", None));
        assert!(rule_matches(
            &table_rule("users.email"),
            "users.email",
            None
        ));
        assert_eq!(bare_column_name("users.email"), "email");
        assert_eq!(bare_column_name("Customer No."), "Customer No.");
    }

    #[test]
    fn an_exemption_does_not_spread_over_a_dotted_name() {
        let global = MaskingRules::default();
        let exempt = |pattern: &str| MaskingOverrides {
            include: vec![],
            exclude: vec![col(pattern)],
        };
        assert!(should_mask(
            &global,
            &exempt("users*"),
            "users.password",
            None
        ));
        assert!(!should_mask(
            &global,
            &exempt("password"),
            "users.password",
            None
        ));
        assert!(!should_mask(
            &global,
            &exempt("Password No."),
            "password no.",
            None
        ));
    }

    #[test]
    fn a_table_rule_masks_a_result_column_of_an_unknown_table() {
        let global = MaskingRules::default();
        for pattern in ["users.email", "*.email", r"/^users\.email$/"] {
            let overrides = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            let masked = |name, table| should_mask_result(&global, &overrides, name, table, None);
            assert!(masked("email", None), "{pattern}");
            assert!(masked("email", Some("users")), "{pattern}");
            assert!(!masked("name", None), "{pattern}");
        }
        let overrides = MaskingOverrides {
            include: vec![table_rule("users.email")],
            exclude: vec![],
        };
        assert!(!should_mask_result(
            &global,
            &overrides,
            "email",
            Some("shops"),
            None,
        ));
        let join = "SELECT * FROM users u JOIN orders o ON o.user_id = u.id";
        let columns = ["id".to_string(), "email".to_string()];
        assert_eq!(
            columns_for_ai(&global, &overrides, join, &columns).hidden,
            [false, true]
        );
    }

    /// A document store names its columns by path: `ssn.number` is in `ssn`.
    #[test]
    fn the_engine_says_what_a_dot_in_a_name_means() {
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        let own = MaskingOverrides {
            include: vec![col("ssn")],
            exclude: vec![],
        };
        let masked = |engine, names| {
            should_mask_column_in(engine, names, &rules, &own, "ssn.number", None, None)
        };
        assert!(masked(Some(DatabaseType::MongoDb), Names::Other));
        assert!(masked(None, Names::Other), "it may be a document store");
        assert!(!masked(Some(DatabaseType::Postgres), Names::Other));
        assert!(!masked(None, Names::Model), "certain to be DAX");
    }

    #[test]
    fn a_rule_for_a_field_of_a_document_masks_all_in_it() {
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        let with = |include: MaskRule, exclude: Vec<MaskRule>| MaskingOverrides {
            include: vec![include],
            exclude,
        };
        let own = with(col("ssn"), vec![]);
        let field =
            |own: &MaskingOverrides, path: &str| should_mask_field(&rules, own, path, None, None);
        for path in [
            "ssn",
            "ssn.number",
            "SSN.number",
            "a.ssn.b",
            "logins[].ssn.x",
            "ssn[]",
            "ssn[][]",
            "ssn[].x",
        ] {
            assert!(field(&own, path), "{path}");
        }
        for path in [
            "ssnumber",
            "number",
            "a.number",
            "ssnumber.x",
            "[]",
            ".",
            "",
        ] {
            assert!(!field(&own, path), "{path}");
        }
        // What shows `number` does not show the one in `ssn`.
        assert!(field(&with(col("ssn"), vec![col("number")]), "ssn.number"));
        assert!(!field(&with(col("ssn"), vec![col("ssn")]), "ssn.number"));
        // "Never mask" on the column itself, and on no other one.
        let shown = with(col("ssn"), vec![col("ssn.number")]);
        assert!(!field(&shown, "ssn.number"));
        assert!(field(&shown, "ssn.issued"));
        // `SSN` and `ssn` are two fields, so one's exemption is not the other's.
        for other in ["SSN", "Ssn.number", "/^SSN$/", "S*"] {
            let shown = with(col("ssn"), vec![col(other)]);
            assert!(field(&shown, "ssn"), "{other}");
            assert!(field(&shown, "ssn.number"), "{other}");
            assert!(is_masked_field(&rules, &shown, "ssn"), "{other}");
            let column =
                |engine| should_mask_column_of(Some(engine), &rules, &shown, "ssn", None, None);
            assert!(column(DatabaseType::MongoDb), "{other}");
            // SQL goes on without regard to the case.
            let sql = other == "Ssn.number";
            assert_eq!(column(DatabaseType::Postgres), sql, "{other}");
        }
        let of_table = with(table_rule("customers.ssn"), vec![]);
        let table = Some("customers");
        assert!(should_mask_field(
            &rules,
            &of_table,
            "ssn.number",
            table,
            None
        ));
        let off = MaskingRules {
            enabled: false,
            ..rules.clone()
        };
        assert!(!should_mask_field(&off, &own, "ssn.number", None, None));
    }

    /// What comes before a dot is a table there, not a column.
    #[test]
    fn a_name_before_the_dot_masks_nothing_on_an_engine_that_speaks_sql() {
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        for (pattern, column) in [
            ("customers", "customers.id"),
            ("customers", "dbo.customers.id"),
            ("dbo", "dbo.customers.id"),
        ] {
            let own = MaskingOverrides {
                include: vec![col(pattern)],
                exclude: vec![],
            };
            let on = |engine| should_mask_column_of(engine, &rules, &own, column, None, None);
            assert!(!should_mask_result(&rules, &own, column, None, None));
            assert!(!on(Some(DatabaseType::Postgres)), "{pattern} {column}");
            assert!(!on(Some(DatabaseType::SqlServer)), "{pattern} {column}");
            assert!(on(Some(DatabaseType::MongoDb)), "{pattern} {column}");
            assert!(on(None), "not known: {pattern} {column}");
        }
    }

    /// The same table with and without its schema and its database.
    const CUSTOMERS_EMAIL: [&str; 8] = [
        "customers.email",
        "dbo.customers.email",
        "shop.dbo.customers.email",
        "DBO.Customers.Email",
        "*.customers.email",
        "dbo.customers.*mail",
        r"/^dbo\.customers\.email$/",
        r"/^shop\.(dbo|sales)\.customers\.e-?mail$/",
    ];

    #[test]
    fn a_table_rule_applies_with_and_without_its_schema() {
        let rules = MaskingRules::default();
        for pattern in CUSTOMERS_EMAIL {
            let own = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            let in_result =
                |table, column| should_mask_result(&rules, &own, column, Some(table), None);
            assert!(in_result("customers", "email"), "{pattern}");
            assert!(in_result("Customers", "EMAIL"), "{pattern}");
            assert!(!in_result("customers", "city"), "{pattern}");
            assert!(!in_result("orders", "email"), "{pattern}");

            let in_table =
                |schema, table| table_column_is_masked(&rules, &own, schema, table, "email");
            assert!(in_table(None, "customers"), "{pattern}");
            assert!(in_table(Some("dbo"), "customers"), "{pattern}");
            assert!(!in_table(Some("dbo"), "orders"), "{pattern}");
        }
        let own = MaskingOverrides {
            include: vec![table_rule("dbo.customers.email")],
            exclude: vec![],
        };
        // Where the schema is known, another one is another table.
        assert!(!table_column_is_masked(
            &rules,
            &own,
            Some("sales"),
            "customers",
            "email"
        ));
        // A rule for a column name does not know tables.
        let own = MaskingOverrides {
            include: vec![col("dbo.customers.email")],
            exclude: vec![],
        };
        assert!(!should_mask_result(
            &rules,
            &own,
            "email",
            Some("customers"),
            None
        ));
    }

    #[test]
    fn a_regular_expression_ends_where_it_says() {
        let rules = MaskingRules::default();
        for (pattern, longer) in [
            (r"/dbo\.customers\.email/", true),
            (r"/dbo\.customers\.email$/", false),
            (r"/^dbo\.orders\.total$|^dbo\.customers\.email$/", false),
            (r"/^dbo\.customers\.email$|^dbo\.orders\.total$/", false),
        ] {
            let own = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            for (table, column, masked) in [
                ("customers", "email", true),
                ("customers", "email_address", longer),
                ("customers", "city", false),
                ("customers", "home_email", false),
                ("old_customers", "email", false),
                ("orders", "email", false),
            ] {
                let case = format!("{pattern}: {table}.{column}");
                let in_result = should_mask_result(&rules, &own, column, Some(table), None);
                assert_eq!(in_result, masked, "{case}");
                let in_table = table_column_is_masked(&rules, &own, None, table, column);
                assert_eq!(in_table, masked, "{case}");
            }
        }
    }

    #[test]
    fn an_error_of_a_document_store_quotes_no_value() {
        let rules = MaskingRules::default();
        let own = MaskingOverrides::default();
        let error = "Cannot compare to '078-05-1120'";
        let on = |engine, sql: &str| mask_error_values_of(engine, &rules, &own, sql, error);
        let find = "db.people.find({})";
        for engine in [Some(DatabaseType::MongoDb), None] {
            assert!(!on(engine, find).contains("078"), "{engine:?}");
        }
        let sql = "SELECT city FROM people";
        let postgres = Some(DatabaseType::Postgres);
        assert_eq!(on(postgres, sql), error);
        assert_eq!(
            on(postgres, sql),
            mask_error_values(&rules, &own, sql, error)
        );
        let found = mask_error_values_on(DatabaseType::MongoDb, &rules, &own, find, error);
        assert!(!found.contains("078"), "{found}");
    }

    #[test]
    fn a_rule_for_every_table_of_a_schema_covers_a_column_but_not_all() {
        let rules = MaskingRules::default();
        let message = "Conversion failed when converting the varchar value \
            'Trondheim' to data type int.";
        for (pattern, one_column) in [
            ("sales.*.city", true),
            ("*.*.city", true),
            ("shop.sales.*.city", true),
            (r"/^sales\.\w+\.city$/", true),
            ("sales.*.*", false),
            ("shop.sales.*.*", false),
            (r"/^sales\..*\..*$/", false),
        ] {
            let own = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            // The schema of a table in the grid is not known.
            let in_result =
                |column| should_mask_result(&rules, &own, column, Some("products"), None);
            assert_eq!(in_result("city"), one_column, "{pattern}");
            assert!(!in_result("total"), "{pattern}");
            for schema in ["sales", "dbo"] {
                let sql = format!("SELECT CAST(city AS int) FROM {schema}.products");
                let told =
                    mask_error_values_on(DatabaseType::SqlServer, &rules, &own, &sql, message);
                if one_column {
                    assert!(!told.contains("Trondheim"), "{pattern}: {sql}: {told}");
                }
            }
            let in_table =
                |schema| table_column_is_masked(&rules, &own, Some(schema), "products", "city");
            assert!(in_table("sales"), "{pattern}");
            assert_eq!(in_table("dbo"), pattern == "*.*.city", "{pattern}");
        }
    }

    #[test]
    fn a_group_with_schema_and_table_covers_the_column() {
        let rules = MaskingRules::default();
        let own = MaskingOverrides {
            include: vec![table_rule(r"/^(dbo\.customers|sales\.clients)\.email$/")],
            exclude: vec![],
        };
        for (table, column, masked) in [
            ("customers", "email", true),
            ("clients", "email", true),
            ("customers", "city", false),
            ("clients", "email_address", false),
        ] {
            let in_result = should_mask_result(&rules, &own, column, Some(table), None);
            assert_eq!(in_result, masked, "{table}.{column}");
        }
    }

    #[test]
    fn an_error_hides_the_value_of_a_column_whose_rule_names_the_schema() {
        let rules = MaskingRules::default();
        let message = "Conversion failed when converting the varchar value \
            'ann@example.com' to data type int.";
        for pattern in CUSTOMERS_EMAIL {
            let own = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            let told = |sql: &str| {
                mask_error_values_on(DatabaseType::SqlServer, &rules, &own, sql, message)
            };
            for sql in [
                "SELECT CAST(email AS int) FROM dbo.customers",
                "SELECT CAST(email AS int) FROM customers",
                "SELECT CAST([email] AS int) FROM [shop].[dbo].[customers]",
            ] {
                let told = told(sql);
                assert!(!told.contains("ann@"), "{pattern}: {sql}: {told}");
            }
            for sql in [
                "SELECT CAST(city AS int) FROM dbo.customers",
                "SELECT CAST(email AS int) FROM dbo.orders",
            ] {
                assert_eq!(told(sql), message, "{pattern}: {sql}");
            }
        }
    }

    #[test]
    fn an_error_does_not_quote_a_masked_value() {
        let rules = MaskingRules::default();
        let overrides = MaskingOverrides {
            include: vec![col("email")],
            exclude: vec![],
        };
        let sql = "SELECT CAST(email AS int) FROM users WHERE city = 'Oslo'";
        let clean = |message: &str| mask_error_values(&rules, &overrides, sql, message);
        for message in [
            "Conversion failed when converting the varchar value 'ann@x.org' to data type int.",
            "Can't convert 'ann@x.org' to int",
            "invalid input syntax for type integer: \"ann@x.org\"",
            "Key (email)=(ann@x.org) already exists.",
            "The duplicate key value is (ann@x.org).",
            "Bad int64 value: ann@x.org",
            "Failing row contains (1, ann@x.org, null).",
            "cannot read 'O'ann@x.org' here",
            "value 'ann@x.org",
        ] {
            let out = clean(message);
            assert!(!out.contains("ann@"), "{out}");
            assert!(out.contains(MASKED), "{out}");
        }
        // Values that hold what usually ends one.
        for message in [
            "The duplicate key value is ((555) 123-4567, 078-05-1120).",
            "Violation of UNIQUE KEY constraint 'UQ_users'. The duplicate key value is (a) b, 078-05-1120).\nThe statement has been terminated.",
            "Duplicate entry 'O' 078-05-1120' for key 'users.name'",
            "Duplicate entry 'Oslo' 078-05-1120' for key 'users.name'",
            "Duplicate entry 'a' b' 078-05-1120' for key 'users.name'",
            "Incorrect integer value: 'x' 078-05-1120' for column 'n' at row 1",
            "Failing row contains (1, a) b,\n078-05-1120, null).",
            "Key (email)=(a) b\n078-05-1120) already exists.",
            "Bad value: x\n078-05-1120",
            "invalid input syntax for type integer: \"a\" 078-05-1120\"",
        ] {
            let out = clean(message);
            assert!(!out.contains("1120"), "{out}");
            assert!(out.contains(MASKED), "{out}");
        }
        for (message, kept) in [
            (
                "Duplicate entry 'ann@x.org' for key 'users.name'",
                "for key 'users.name'",
            ),
            ("Key (email)=(ann@x.org) already exists.", "already exists"),
            ("violates unique constraint \"users_uq\"", "users_uq"),
        ] {
            assert!(
                clean(message).ends_with(kept) || clean(message).contains(kept),
                "{message}"
            );
        }
        for message in [
            "Query execution error: Server error: `ERROR 1452 (23000): Cannot add or update a child row: a foreign key constraint fails (`shop`.`orders`, CONSTRAINT `fk_customer` FOREIGN KEY (`customer_id`) REFERENCES `customers` (`id`) ON DELETE CASCADE)`",
            "ERROR 1451 (23000): Cannot delete or update a parent row: a foreign key constraint fails (`shop`.`orders`, CONSTRAINT `fk_customer` FOREIGN KEY (`a`, `b`) REFERENCES `customers` (`a`, `b`))",
        ] {
            assert_eq!(clean(message), message);
        }
        for table in ["'orders'", "`shop`.`orders`", "'orders'`"] {
            let message = format!(
                "Server error: `ERROR 1142 (42000): UPDATE command denied to user 'bob'@'10.0.0.5' for table {table}"
            );
            let out = clean(&message);
            assert!(out.ends_with(&format!("for table {table}")), "{out}");
            assert!(!out.contains("bob") && !out.contains("10.0.0.5"), "{out}");
        }
        // The same words from a trigger, or with a value beside them.
        for message in [
            "ERROR 1644 (45000): Cannot add or update a child row: a foreign key constraint fails (`ann@x.org`, CONSTRAINT `c` FOREIGN KEY (`a`) REFERENCES `b` (`c`))",
            "ERROR 1644 (45000): UPDATE command denied to user 'bob'@'h' for table 'ann@x.org'",
            "ERROR 1452 (23000): Duplicate entry 'ann@x.org' for key 'a'. Cannot add or update a child row: a foreign key constraint fails (`s`.`o`, CONSTRAINT `c` FOREIGN KEY (`a`) REFERENCES `b` (`c`))",
            "ERROR 1142 (42000): UPDATE command denied to user 'bob'@'h' for table 'orders' because of 'ann@x.org'",
        ] {
            let out = clean(message);
            assert!(!out.contains("ann@"), "{out}");
        }
        for message in [
            "Invalid object name 'users'.",
            "near 'Oslo'",
            "Can't connect",
        ] {
            assert_eq!(clean(message), message);
        }
        let harmless = "SELECT CAST(name AS int) FROM users";
        let message = "invalid value 'Bob'";
        assert_eq!(
            mask_error_values(&rules, &overrides, harmless, message),
            message
        );
    }

    /// `message` as shown for a statement that reads a masked column.
    fn shown_error(message: &str) -> String {
        let overrides = MaskingOverrides {
            include: vec![col("email")],
            exclude: vec![],
        };
        let sql = "SELECT CAST(email AS int) FROM users";
        mask_error_values(&MaskingRules::default(), &overrides, sql, message)
    }

    #[test]
    fn an_arrow_error_does_not_say_a_masked_number_or_date() {
        for value in [
            "90210",
            "-90210",
            "90210.75",
            "-9.021e30",
            "NaN",
            "-inf",
            "2024-01-05",
            "2024-01-05T10:11:12",
        ] {
            let message = format!("Cast error: Can't cast value {value} to type Int8");
            assert_eq!(
                shown_error(&message),
                format!("Cast error: Can't cast value {MASKED} to type Int8")
            );
        }
        for (message, shown) in [
            (
                "Cannot cast Date64 value 90210 to Date32 without overflow",
                "Cannot cast Date64 value *** to Date32 without overflow",
            ),
            (
                "Cannot cast IntervalMonthDayNano { months: 1, days: 90210 } to IntervalYearMonth. Only",
                "Cannot cast *** to IntervalYearMonth. Only",
            ),
            (
                "Arithmetic overflow: Overflow happened on: -7 * 90210",
                "Arithmetic overflow: Overflow happened on: ***",
            ),
            (
                "Cannot cast to Decimal128(5, 2). Overflowing on -90210.5",
                "Cannot cast to Decimal128(5, 2). Overflowing on ***",
            ),
            (
                "-90210 is too small to store in a Decimal128 of precision 3. Min is -999",
                "*** is too small to store in a Decimal128 of precision 3. Min is -999",
            ),
            (
                "value of 90210 is out of range Decimal32",
                "value of *** is out of range Decimal32",
            ),
            (
                "Cannot convert 90210 to Decimal128: Overflow",
                "Cannot convert *** to Decimal128: Overflow",
            ),
            (
                "Failed to convert 90210 to datetime for Timestamp",
                "Failed to convert *** to datetime for Timestamp",
            ),
            (
                "Overflow converting 2624-01-05 10:11:12 to Nanosecond.",
                "Overflow converting *** to Nanosecond.",
            ),
            ("Timestamp 90210 out of range", "Timestamp *** out of range"),
            (
                "Type INT32 with value 90210 can't be cast because it is out of range",
                "Type INT32 with value *** can't be cast because it is out of range",
            ),
            (
                "Arithmetic overflow error for data type tinyint, value = 90210.000000.",
                "Arithmetic overflow error for data type tinyint, value = ***.",
            ),
            (
                "can't parse the string value 90210.5x to decimal",
                "can't parse the string value *** to decimal",
            ),
            (
                "parse decimal overflow (90210)",
                "parse decimal overflow (***)",
            ),
            (
                "Cannot parse decimal format: 90210abc",
                "Cannot parse decimal format: ***",
            ),
            (
                "Failed to parse ann x as interval amount",
                "Failed to parse *** as interval amount",
            ),
            (
                "Unable to parse date from 2024, 13, 90210",
                "Unable to parse date from ***",
            ),
            (
                "Unable to parse time from 25, 90, 90210",
                "Unable to parse time from ***",
            ),
            (
                "Cannot convert arrow_array::types::Date64Type 90210 to datetime",
                "Cannot convert arrow_array::types::Date64Type *** to datetime",
            ),
            (
                "Failed to create naive time with Time32SecondType 90210",
                "Failed to create naive time with Time32SecondType ***",
            ),
            (
                "Int64 overflow on abs(-90210)",
                "Int64 overflow on abs(***)",
            ),
            (
                "Signed integer overflow in GCD(90210, 5)",
                "Signed integer overflow in GCD(***)",
            ),
            (
                "Overflow happened on FACTORIAL(90210)",
                "Overflow happened on FACTORIAL(***)",
            ),
            (
                "Out of Range Error: Overflow in multiplication of INT32 (90210 * 90210)!",
                "Out of Range Error: Overflow in multiplication of INT32 (***)!",
            ),
            (
                "Date arithmetic overflow: 2024-01-05 + 90210",
                "Date arithmetic overflow: ***",
            ),
            ("int64 overflow: 90210 + 1", "int64 overflow: ***"),
            (
                "Division by zero: 90210 / 0 at [1:8]",
                "Division by zero: *** at [1:8]",
            ),
            (
                "Overflow in multiplication of DECIMAL(18) (90210 * 90210)!",
                "Overflow in multiplication of DECIMAL(18) (***)!",
            ),
            ("Division by zero: 90210 / 0", "Division by zero: ***"),
            (
                "Number out of representable range: type FIXED[SB1](2,0), value 90210",
                "Number out of representable range: type FIXED[SB1](2,0), value ***",
            ),
            (
                "Failed to cast variant value 90210 to BOOLEAN",
                "Failed to cast variant value *** to BOOLEAN",
            ),
            (
                "row with column values (ID:90210) already exists",
                "row with column values (***) already exists",
            ),
        ] {
            assert_eq!(shown_error(message), shown.replace("***", MASKED));
        }
    }

    #[test]
    fn quotes_and_line_breaks_in_a_value_do_not_end_its_mask() {
        for value in [
            "ann",
            "say 'hi' now ann",
            "O'Ann ann",
            "x\n'ann' ann",
            "'' ann",
            "note 'A': call ann",
            "NULL",
        ] {
            for (before, after) in [
                (
                    "Cast error: Cannot cast string '",
                    "' to value of Int32 type",
                ),
                ("Cannot cast value '", "' to value of Boolean type"),
                (
                    "Parser error: Error parsing timestamp from '",
                    "': error parsing date",
                ),
            ] {
                assert_eq!(
                    shown_error(&format!("{before}{value}{after}")),
                    format!("{before}{MASKED}{after}")
                );
            }
        }
        assert_eq!(
            shown_error(r#"Parser error: "say \"hi\" now" does not fit in Decimal128(10, 2)"#),
            format!(r#"Parser error: "{MASKED}" does not fit in Decimal128(10, 2)"#)
        );
    }

    #[test]
    fn a_value_with_line_breaks_is_hidden_to_its_end() {
        for (before, after) in [
            ("can't parse the string value ", " to decimal"),
            ("Cannot parse decimal format: ", ""),
            ("Failed to parse ", " as interval amount"),
            ("Failed to cast variant value ", " to BOOLEAN"),
            ("row with column values (", ") already exists"),
        ] {
            assert_eq!(
                shown_error(&format!("{before}1.2\nann 7{after}")),
                format!("{before}{MASKED}{after}")
            );
        }
    }

    #[test]
    fn a_backslash_in_a_value_does_not_show_what_follows() {
        // Cut right after the backslash.
        let shown = shown_error(r#"invalid input syntax for type integer: "ann\"#);
        assert!(!shown.contains("ann"), "{shown}");
        for before in [
            "Invalid input syntax for type interval:",
            "Invalid decimal format:",
        ] {
            for after in ["\"", ""] {
                let shown = shown_error(&format!(r#"{before} "x \"ann\" 7{after}"#));
                assert!(!shown.contains("ann") && !shown.contains('7'), "{shown}");
            }
        }
        // PostgreSQL does not escape, so this value ends with the backslash.
        let shown = shown_error(r#"invalid input for inet: "C:\" HINT: closest is "ann""#);
        assert!(!shown.contains("ann") && !shown.contains("C:"), "{shown}");
    }

    /// What people need from an error that says no value stays readable.
    #[test]
    fn errors_without_values_stay_whole() {
        for message in [
            "Divide by zero error encountered.",
            "Arithmetic overflow error converting expression to data type int.",
            "Incorrect syntax near the keyword FROM. Line 3, position 12.",
            "Transaction (Process ID 52) was deadlocked on lock resources with another process and has been chosen as the deadlock victim. Rerun the transaction.",
            "The query processor ran out of internal resources and could not produce a query plan (8623).",
            "Execution Timeout Expired. The timeout period elapsed prior to completion of the operation.",
            "Conversion failed when converting date and/or time from character string.",
            "ERROR: division by zero",
            "ERROR: integer out of range",
            "ERROR: canceling statement due to statement timeout",
            "ERROR: column u.emial does not exist\nLINE 1: SELECT u.emial FROM users u\nHINT: Perhaps you meant to reference the column u.email.",
            "ERROR: could not serialize access due to concurrent update (SQLSTATE 40001)",
            "ERROR 1205 (HY000): Lock wait timeout exceeded; try restarting transaction",
            "ERROR 1136 (21S01): Column count doesn't match value count at row 1",
            "ERROR 2013 (HY000): Lost connection to MySQL server during query",
            "Out of Memory Error: failed to allocate data of size 16.0 MiB (1.8 GiB/1.8 GiB used)",
            "Binder Error: No function matches the given name and argument types. You might need to add explicit type casts.",
            "Parser Error: syntax error at or near FROM\nLINE 1: SELECT FROM users",
        ] {
            assert_eq!(shown_error(message), message);
        }
    }

    #[test]
    fn an_error_too_long_to_check_shows_nothing_of_a_value() {
        // The value lies across the limit, with a character of three bytes at
        // it, and with quotes of its own.
        for pad in 0..3 {
            let long = format!("ann{}'x' \"y\" ann{}", "a".repeat(pad), "世".repeat(6_000));
            for message in [
                format!("Cannot cast string '{long}' to value of Int32 type"),
                format!("invalid input syntax for type integer: \"{long}\""),
                format!("can't parse the string value {long} to decimal"),
            ] {
                assert!(message.len() > MAX_ERROR_BYTES);
                assert_eq!(shown_error(&message), ERROR_TOO_LONG);
            }
        }
        // At the limit everything is still checked.
        let (before, after) = ("Cannot cast string '", "' to value of Int32 type");
        let value = "a".repeat(MAX_ERROR_BYTES - before.len() - after.len());
        assert_eq!(
            shown_error(&format!("{before}{value}{after}")),
            format!("{before}{MASKED}{after}")
        );
        // Without masked columns a long error stays whole.
        let message = "a".repeat(2 * MAX_ERROR_BYTES);
        let none = MaskingOverrides::default();
        let sql = "SELECT CAST(id AS int) FROM users";
        assert_eq!(
            mask_error_values(&MaskingRules::default(), &none, sql, &message),
            message
        );
    }

    #[test]
    fn numbers_that_are_not_values_stay_in_errors() {
        for message in [
            "vector has 3 dimensions, column expects 2",
            "Cannot cast to FixedSizeList(3): value at index 0 has length 2",
            "Cannot cast LIST to non-list data type Int8",
            "Cannot cast to Decimal128(10, 2). The scale causes overflow.",
            "Msg 8134, Level 16, State 1, Line 7: Divide by zero error encountered.",
            "Arithmetic overflow error converting expression to data type DECIMAL(10, 2).",
            "ERROR: integer out of range (SQLSTATE 22003) at character 15",
            "ERROR 1264 (22003): Out of range value for column 'age' at row 1",
            "ORA-01722: invalid number at line 3, column 12",
            "Code: 241. Memory limit exceeded: maximum: 9.31 GiB",
            "Query timeout after 30 seconds, limit is 100 rows",
            "Unsupported CAST from Utf8 to Int8",
            "Cannot cast value of type STRING to INT64",
            "timestamp out of range",
        ] {
            assert_eq!(shown_error(message), message);
        }
    }

    /// The example messages of the tests above, with the parts of the values
    /// in them that must not be seen.
    const EXAMPLES: &[(&str, &[&str])] = &[
        (
            "Conversion failed when converting the varchar value 'ann@x.org' to data type int.",
            &["ann", "ann@x.org", "'ann"],
        ),
        (
            "Can't convert 'ann@x.org' to int",
            &["ann", "ann@x.org", "'ann"],
        ),
        (
            r#"invalid input syntax for type integer: "ann@x.org""#,
            &["ann", "ann@x.org"],
        ),
        (
            "Key (email)=(ann@x.org) already exists.",
            &["ann", "ann@x.org"],
        ),
        (
            "The duplicate key value is (ann@x.org).",
            &["ann", "ann@x.org"],
        ),
        ("Bad int64 value: ann@x.org", &["ann", "ann@x.org"]),
        (
            "Failing row contains (1, ann@x.org, null).",
            &["ann", "ann@x.org"],
        ),
        ("cannot read 'O'ann@x.org' here", &["ann@x.org", "'ann"]),
        ("value 'ann@x.org", &["ann", "ann@x.org", "'ann"]),
        (
            "The duplicate key value is ((555) 123-4567, 078-05-1120).",
            &["1120", "078", "555"],
        ),
        (
            "Violation of UNIQUE KEY constraint 'UQ_users'. The duplicate key value is (a) b, 078-05-1120).\nThe statement has been terminated.",
            &["1120", "078"],
        ),
        (
            "Duplicate entry 'O' 078-05-1120' for key 'users.name'",
            &["1120", "078"],
        ),
        (
            "Duplicate entry 'Oslo' 078-05-1120' for key 'users.name'",
            &["1120", "078"],
        ),
        (
            "Duplicate entry 'a' b' 078-05-1120' for key 'users.name'",
            &["1120", "078"],
        ),
        (
            "Incorrect integer value: 'x' 078-05-1120' for column 'n' at row 1",
            &["1120", "078"],
        ),
        (
            "Failing row contains (1, a) b,\n078-05-1120, null).",
            &["1120", "078"],
        ),
        (
            "Key (email)=(a) b\n078-05-1120) already exists.",
            &["1120", "078"],
        ),
        ("Bad value: x\n078-05-1120", &["1120", "078"]),
        (
            r#"invalid input syntax for type integer: "a" 078-05-1120""#,
            &["1120", "078"],
        ),
        (
            "Duplicate entry 'ann@x.org' for key 'users.name'",
            &["ann", "ann@x.org", "'ann"],
        ),
        (
            "ERROR 1644 (45000): Cannot add or update a child row: a foreign key constraint fails (`ann@x.org`, CONSTRAINT `c` FOREIGN KEY (`a`) REFERENCES `b` (`c`))",
            &["ann@x.org"],
        ),
        (
            "ERROR 1644 (45000): UPDATE command denied to user 'bob'@'h' for table 'ann@x.org'",
            &["ann", "ann@x.org", "'ann", "bob", "@'h'"],
        ),
        (
            "ERROR 1452 (23000): Duplicate entry 'ann@x.org' for key 'a'. Cannot add or update a child row: a foreign key constraint fails (`s`.`o`, CONSTRAINT `c` FOREIGN KEY (`a`) REFERENCES `b` (`c`))",
            &["ann", "ann@x.org", "'ann"],
        ),
        (
            "ERROR 1142 (42000): UPDATE command denied to user 'bob'@'h' for table 'orders' because of 'ann@x.org'",
            &["ann", "ann@x.org", "'ann", "bob", "@'h'"],
        ),
        ("invalid value 'Bob'", &["Bob"]),
        (
            "Cannot cast Date64 value 90210 to Date32 without overflow",
            &["90210"],
        ),
        (
            "Cannot cast IntervalMonthDayNano { months: 1, days: 90210 } to IntervalYearMonth. Only",
            &["90210", "months"],
        ),
        (
            "Arithmetic overflow: Overflow happened on: -7 * 90210",
            &["90210", "-7"],
        ),
        (
            "Cannot cast to Decimal128(5, 2). Overflowing on -90210.5",
            &["90210"],
        ),
        (
            "-90210 is too small to store in a Decimal128 of precision 3. Min is -999",
            &["90210"],
        ),
        ("value of 90210 is out of range Decimal32", &["90210"]),
        ("Cannot convert 90210 to Decimal128: Overflow", &["90210"]),
        (
            "Failed to convert 90210 to datetime for Timestamp",
            &["90210"],
        ),
        (
            "Overflow converting 2624-01-05 10:11:12 to Nanosecond.",
            &["2624", "10:11:12"],
        ),
        ("Timestamp 90210 out of range", &["90210"]),
        (
            "Type INT32 with value 90210 can't be cast because it is out of range",
            &["90210"],
        ),
        (
            "Arithmetic overflow error for data type tinyint, value = 90210.000000.",
            &["90210"],
        ),
        (
            "can't parse the string value 90210.5x to decimal",
            &["90210"],
        ),
        ("parse decimal overflow (90210)", &["90210"]),
        ("Cannot parse decimal format: 90210abc", &["90210"]),
        ("Failed to parse ann x as interval amount", &["ann"]),
        (
            "Unable to parse date from 2024, 13, 90210",
            &["90210", "2024"],
        ),
        ("Unable to parse time from 25, 90, 90210", &["90210"]),
        (
            "Cannot convert arrow_array::types::Date64Type 90210 to datetime",
            &["90210"],
        ),
        (
            "Failed to create naive time with Time32SecondType 90210",
            &["90210"],
        ),
        ("Int64 overflow on abs(-90210)", &["90210"]),
        ("Signed integer overflow in GCD(90210, 5)", &["90210"]),
        ("Overflow happened on FACTORIAL(90210)", &["90210"]),
        (
            "Out of Range Error: Overflow in multiplication of INT32 (90210 * 90210)!",
            &["90210"],
        ),
        (
            "Date arithmetic overflow: 2024-01-05 + 90210",
            &["90210", "2024"],
        ),
        ("int64 overflow: 90210 + 1", &["90210"]),
        ("Division by zero: 90210 / 0 at [1:8]", &["90210"]),
        (
            "Overflow in multiplication of DECIMAL(18) (90210 * 90210)!",
            &["90210"],
        ),
        ("Division by zero: 90210 / 0", &["90210"]),
        (
            "Number out of representable range: type FIXED[SB1](2,0), value 90210",
            &["90210"],
        ),
        ("Failed to cast variant value 90210 to BOOLEAN", &["90210"]),
        (
            "row with column values (ID:90210) already exists",
            &["90210"],
        ),
        (
            "Cast error: Cannot cast string 'ann' to value of Int32 type",
            &["'ann", "ann'"],
        ),
        (
            "Cannot cast value 'ann' to value of Boolean type",
            &["'ann", "ann'"],
        ),
        (
            "Parser error: Error parsing timestamp from 'ann': error parsing date",
            &["ann", "'ann", "ann'"],
        ),
        (
            "Cast error: Cannot cast string 'say 'hi' now ann' to value of Int32 type",
            &["ann'", "'hi'", "now"],
        ),
        (
            "Cannot cast value 'say 'hi' now ann' to value of Boolean type",
            &["ann'", "'hi'", "now"],
        ),
        (
            "Parser error: Error parsing timestamp from 'say 'hi' now ann': error parsing date",
            &["ann", "ann'", "'hi'", "now"],
        ),
        (
            "Cast error: Cannot cast string 'O'Ann ann' to value of Int32 type",
            &["ann'"],
        ),
        (
            "Cannot cast value 'O'Ann ann' to value of Boolean type",
            &["ann'"],
        ),
        (
            "Parser error: Error parsing timestamp from 'O'Ann ann': error parsing date",
            &["ann", "ann'"],
        ),
        (
            "Cast error: Cannot cast string 'x\n'ann' ann' to value of Int32 type",
            &["'ann", "ann'"],
        ),
        (
            "Cannot cast value 'x\n'ann' ann' to value of Boolean type",
            &["'ann", "ann'"],
        ),
        (
            "Parser error: Error parsing timestamp from 'x\n'ann' ann': error parsing date",
            &["ann", "'ann", "ann'"],
        ),
        (
            "Cast error: Cannot cast string ''' ann' to value of Int32 type",
            &["ann'"],
        ),
        (
            "Cannot cast value ''' ann' to value of Boolean type",
            &["ann'"],
        ),
        (
            "Parser error: Error parsing timestamp from ''' ann': error parsing date",
            &["ann", "ann'"],
        ),
        (
            "Cast error: Cannot cast string 'note 'A': call ann' to value of Int32 type",
            &["ann'", "call"],
        ),
        (
            "Cannot cast value 'note 'A': call ann' to value of Boolean type",
            &["ann'", "call"],
        ),
        (
            "Parser error: Error parsing timestamp from 'note 'A': call ann': error parsing date",
            &["ann", "ann'", "call"],
        ),
        (
            "Cast error: Cannot cast string 'NULL' to value of Int32 type",
            &["NULL"],
        ),
        (
            "Cannot cast value 'NULL' to value of Boolean type",
            &["NULL"],
        ),
        (
            "Parser error: Error parsing timestamp from 'NULL': error parsing date",
            &["NULL"],
        ),
        (
            "can't parse the string value 1.2\nann 7 to decimal",
            &["ann", "1.2", " 7"],
        ),
        ("Cannot parse decimal format: 1.2\nann 7", &["1.2", " 7"]),
        (
            "Failed to parse 1.2\nann 7 as interval amount",
            &["ann", "1.2", " 7"],
        ),
        (
            "Failed to cast variant value 1.2\nann 7 to BOOLEAN",
            &["ann", "1.2", " 7"],
        ),
        (
            "row with column values (1.2\nann 7) already exists",
            &["ann", "1.2", " 7"],
        ),
        (
            r#"Parser error: "say \"hi\" now" does not fit in Decimal128(10, 2)"#,
            &[r#"\"hi"#, "now"],
        ),
        (r#"invalid input syntax for type integer: "ann\"#, &["ann"]),
        (
            r#"invalid input for inet: "C:\" HINT: closest is "ann""#,
            &["ann", "C:"],
        ),
        (
            r#"Invalid input syntax for type interval: "x \"ann\" 7""#,
            &["ann", " 7"],
        ),
        (
            r#"Invalid input syntax for type interval: "x \"ann\" 7"#,
            &["ann", " 7"],
        ),
        (r#"Invalid decimal format: "x \"ann\" 7""#, &["ann", " 7"]),
        (r#"Invalid decimal format: "x \"ann\" 7"#, &["ann", " 7"]),
        (
            "Cast error: Can't cast value 90210 to type Int8",
            &["90210"],
        ),
        (
            "Cast error: Can't cast value -9.021e30 to type Int8",
            &["9.021e30"],
        ),
        ("Cast error: Can't cast value NaN to type Int8", &["NaN"]),
        ("Cast error: Can't cast value -inf to type Int8", &["inf"]),
        (
            "Cast error: Can't cast value 2024-01-05T10:11:12 to type Int8",
            &["2024", "10:11:12"],
        ),
        (
            "Server error: `ERROR 1142 (42000): UPDATE command denied to user 'bob'@'10.0.0.5' for table 'orders'",
            &["bob", "10.0.0.5"],
        ),
        (
            "Server error: `ERROR 1142 (42000): UPDATE command denied to user 'bob'@'10.0.0.5' for table `shop`.`orders`",
            &["bob", "10.0.0.5"],
        ),
        (
            "Server error: `ERROR 1142 (42000): UPDATE command denied to user 'bob'@'10.0.0.5' for table 'orders'`",
            &["bob", "10.0.0.5"],
        ),
        (
            "Incorrect integer value: 'planted' for column 'n' at row 1",
            &["planted"],
        ),
    ];

    #[test]
    fn no_example_error_shows_a_value() {
        for (message, values) in EXAMPLES {
            let shown = shown_error(message);
            assert!(shown.contains(MASKED), "{shown}");
            for value in *values {
                assert!(message.contains(value), "{value}: {message}");
                assert!(!shown.contains(value), "{value}: {shown}");
            }
        }
    }

    /// A message without quotes and one with them, or one cut short, do not
    /// keep each other's values from being hidden.
    #[test]
    fn errors_said_together_show_no_value() {
        for (message, shown) in [
            (
                "Can't cast value 90210 to type Int8; value: 'ann' 7'",
                "Can't cast value *** to type Int8; value: '***'",
            ),
            // The apostrophe of `can't` could be the value's, so the end is not certain.
            (
                "Cannot cast string 'x' 90210' to value of Decimal128(5, 2) type: can't parse the string value 90210 to decimal",
                "Cannot cast string '***",
            ),
            // The words after the value are none that the engine says.
            (
                "Error parsing timestamp from 'x' 7': ann 90210",
                "Error parsing timestamp from '***",
            ),
            // The rest quotes again.
            (
                "Cannot cast string 'x' 7' to value of Int32 type: 'x' ann 90210",
                "Cannot cast string '***",
            ),
            // So does it here, with another kind of quote.
            (
                "Cannot cast string 'x' 7' to value of Int32 type: \"ann\" 90210",
                "Cannot cast string '***",
            ),
            (
                "duplicate entry 'cannot cast value 5' ann' to type' for key 'k'",
                "duplicate entry '***' for key 'k'",
            ),
        ] {
            assert_eq!(shown_error(message), shown.replace("***", MASKED));
        }
    }

    #[test]
    fn a_long_error_is_checked_in_good_time() {
        let start = std::time::Instant::now();
        for part in [
            "'users' ",
            "table 'users' ",
            "value 'users' ",
            "`users` ",
            "'' ",
            "o'x 'y",
            "=(a) x",
            "type a a a ",
            "                ",
            "\"\\\" does not fit ",
            "cast string 'a' to value of ",
            "error parsing a from '",
            "can't parse the string value a",
            "parse decimal overflow (a) ",
            "can't cast value 1 ",
        ] {
            let message = part.repeat(MAX_ERROR_BYTES / part.len());
            assert_ne!(shown_error(&message), ERROR_TOO_LONG);
            assert_eq!(shown_error(&message.repeat(1_000)), ERROR_TOO_LONG);
        }
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    /// An error of the driver for SQL Server, and the same under Messages.
    fn sql_server(code: u32, text: &str) -> [String; 2] {
        [
            format!(
                "Query execution error: Token error: '{text}' on server box executing  on line 1 (code: {code}, state: 1, class: 14)"
            ),
            format!("Msg {code}, Level 14, State 1, Line 1\n{text}"),
        ]
    }

    /// A row or a key in an error has the columns of the table, whatever the
    /// statement names.
    #[test]
    fn an_error_that_quotes_a_row_is_cleaned_for_every_statement() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        let mut messages: Vec<(Option<DatabaseType>, String)> = [
            (
                DatabaseType::Postgres,
                "null value in column \"city\" of relation \"people\" violates not-null constraint\nDETAIL: Failing row contains (1, 078-05-1120, null).",
            ),
            (
                DatabaseType::Postgres,
                "duplicate key value violates unique constraint \"people_ssn\"\nDETAIL: Key (ssn)=(078-05-1120) already exists.",
            ),
            (
                DatabaseType::MySql,
                "Duplicate entry '078-05-1120' for key 'people.ssn'",
            ),
            (
                DatabaseType::MySql,
                "Query execution error: Server error: `ERROR 1062 (23000): Duplicate entry '078-05-1120' for key 'people.ssn''",
            ),
            (
                DatabaseType::MySql,
                "Query execution error: Server error: `ERROR 1062 (23000): Doppelter Eintrag 'Oslo' 078-05-1120' für Schlüssel 'people.ssn''",
            ),
            (
                DatabaseType::MySql,
                "Query execution error: Server error: `ERROR 1062 (23000): 重复条目'078-05-1120'键'people.ssn''",
            ),
        ]
        .map(|(engine, message)| (Some(engine), message.to_string()))
        .into();
        for (code, text) in [
            (
                2627,
                "Violation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (078-05-1120).",
            ),
            (
                2601,
                "Cannot insert duplicate key row in object 'dbo.people' with unique index 'IX_people'. The duplicate key value is (078-05-1120).",
            ),
            (
                2628,
                "String or binary data would be truncated in table 'shop.dbo.people', column 'ssn'. Truncated value: '078-05-1120'.",
            ),
            (
                2601,
                "Eine Zeile mit doppeltem Schlüssel kann in das Objekt 'dbo.people' mit dem eindeutigen Index 'IX_people' nicht eingefügt werden. Der doppelte Schlüsselwert ist (078-05-1120).",
            ),
            (
                1505,
                "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name 'dbo.people' and the index name 'IX_people'. The duplicate key value is (078-05-1120).",
            ),
            (
                1505,
                "Die CREATE UNIQUE INDEX-Anweisung wurde beendet, weil ein doppelter Schlüssel für den Objektnamen 'dbo.people' und den Indexnamen 'IX_people' gefunden wurde. Der doppelte Schlüsselwert ist (078-05-1120).",
            ),
            (
                2627,
                "Violation de la contrainte UNIQUE KEY 'UQ_people'. Valeur de clé dupliquée : (078-05-1120).",
            ),
            (
                2628,
                "Zeichenfolgen- oder Binärdaten würden abgeschnitten. Abgeschnittener Wert: „078-05-1120“.",
            ),
        ] {
            for message in sql_server(code, text) {
                messages.push((Some(DatabaseType::SqlServer), message.clone()));
                messages.push((None, message));
            }
        }
        for sql in ["UPDATE people SET city = 'Oslo' WHERE id = 1", "COMMIT"] {
            for (engine, message) in &messages {
                let told = mask_error_values_from(*engine, &rules, &none, sql, sql, message);
                assert!(!told.contains("1120"), "{sql}: {told}");
                assert!(told.contains(MASKED), "{sql}: {told}");
                if let Some(engine) = engine {
                    assert_eq!(
                        mask_error_values_on(*engine, &rules, &none, sql, message),
                        told
                    );
                }
                let off = MaskingRules {
                    enabled: true,
                    patterns: Vec::new(),
                };
                let whole = mask_error_values_from(*engine, &off, &none, sql, sql, message);
                assert_eq!(&whole, message);
                let own = MaskingOverrides {
                    include: vec![col("ssn")],
                    exclude: vec![],
                };
                let told = mask_error_values_from(*engine, &off, &own, sql, sql, message);
                assert!(!told.contains("1120"), "{sql}: {told}");
            }
        }
    }

    /// The driver's own marks around the server's text open no value.
    #[test]
    fn an_error_of_mysql_keeps_its_reason() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        let foreign_key = "ERROR 1452 (23000): Cannot add or update a child row: a foreign key constraint fails (`shop`.`people`, CONSTRAINT `fk_ssn` FOREIGN KEY (`ssn`) REFERENCES `numbers` (`id`))";
        let syntax = "ERROR 1064 (42000): You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'ssn = NULL' at line 1";
        let lock_wait =
            "ERROR 1205 (HY000): Lock wait timeout exceeded; try restarting transaction";
        let deadlock = "ERROR 1213 (40001): Deadlock found when trying to get lock; try restarting transaction";
        let read_only = "ERROR 1792 (25006): Cannot execute statement in a READ ONLY transaction.";
        let no_database = "ERROR 1049 (42000): Unknown database 'shop'";
        let ambiguous = "ERROR 1052 (23000): Column 'id' in where clause is ambiguous";
        let not_grouped = "ERROR 1055 (42000): Expression #2 of SELECT list is not in GROUP BY clause and contains nonaggregated column 'shop.people.city' which is not functionally dependent on columns in GROUP BY clause; this is incompatible with sql_mode=only_full_group_by";
        let not_grouped_mariadb = "ERROR 1055 (42000): 'shop.people.city' isn't in GROUP BY";
        let no_function = "ERROR 1305 (42000): FUNCTION shop.age does not exist";
        for (text, shown) in [
            (
                "ERROR 1062 (23000): Duplicate entry '078-05-1120' for key 'people.ssn'",
                "ERROR 1062 (23000): Duplicate entry '[masked]' for key 'people.ssn'",
            ),
            (
                "ERROR 1062 (23000): Duplicate entry 'O'Brien 1120' for key 'people.ssn'",
                "ERROR 1062 (23000): Duplicate entry '[masked]' for key 'people.ssn'",
            ),
            (
                "ERROR 1062 (23000): Duplicate entry 'a`b' c` 1120' for key 'people.ssn'",
                "ERROR 1062 (23000): Duplicate entry '[masked]' for key 'people.ssn'",
            ),
            (
                "ERROR 1048 (23000): Column 'ssn' cannot be null",
                "ERROR 1048 (23000): Column 'ssn' cannot be null",
            ),
            (foreign_key, foreign_key),
            (syntax, syntax),
            (
                "ERROR 1064 (42000): You have an error in your SQL syntax; check the manual that corresponds to your MariaDB server version for the right syntax to use near '078-05-1120'' at line 2",
                "ERROR 1064 (42000): You have an error in your SQL syntax; check the manual that corresponds to your MariaDB server version for the right syntax to use near '[masked]' at line 2",
            ),
            (lock_wait, lock_wait),
            (deadlock, deadlock),
            (read_only, read_only),
            (
                "ERROR 1045 (28000): Access denied for user 'ann'@'10.0.0.5' (using password: YES)",
                "ERROR 1045 (28000): Access denied for user '[masked]' (using password: YES)",
            ),
            (no_database, no_database),
            (ambiguous, ambiguous),
            (not_grouped, not_grouped),
            (not_grouped_mariadb, not_grouped_mariadb),
            (no_function, no_function),
            (
                "ERROR 1366 (HY000): Incorrect integer value: 'x`1120' for column 'ssn' at row 1",
                "ERROR 1366 (HY000): Incorrect integer value: '[masked]' for column 'ssn' at row 1",
            ),
        ] {
            let shown = shown.replace("[masked]", MASKED);
            for start in ["", "Query execution error: "] {
                let message = format!("{start}Server error: `{text}'");
                let sql = "UPDATE people SET ssn = NULL";
                let told = mask_error_values_on(DatabaseType::MySql, &rules, &none, sql, &message);
                assert_eq!(told, format!("{start}Server error: `{shown}'"));
            }
        }
        // Without the end that the driver writes, nothing says where a value
        // ends. A SIGNAL can take any number and any beginning, so a text that
        // is not the server's own throughout stays hidden.
        for message in [
            "Server error: `ERROR 1062 (23000): Duplicate entry '078-05-1120' for key 'people",
            "Server error: `ERROR 1062 (23000): Duplicate entry '078-05-1120'",
            "Server error: `ERROR 1644 (45000): 078-05-1120 is not allowed'",
            "Server error: `ERROR 1001 (45000): 078-05-1120 is not allowed'",
            "Server error: `ERROR 1062 (45000): Duplicate entry 'a' for key 'k', see 078-05-1120'",
            "Server error: `ERROR 1062 (23000): 078-05-1120 is taken'",
            "Server error: `ERROR 1062 (23000): Duplicate entry 'a' for key 'people.ssn' of 078-05-1120'",
            "Server error: `ERROR 1062 (23000): Duplicate entry 'a' for key 'people.ssn' of '078-05-1120''",
            "Server error: `ERROR 1062 (23000): Duplicate entry 'a' for key '078-05-1120''",
            "Server error: `ERROR 1052 (23000): Column 'id' in 078-05-1120 is ambiguous'",
            "Server error: `ERROR 1305 (42000): FUNCTION 078-05-1120 does not exist'",
            "Server error: `ERROR 1049 (42000): Unknown database '078-05-1120''",
            "Server error: `ERROR 1048 (23000): Column 'ssn' cannot be null for 078-05-1120'",
            "Server error: `ERROR 1366 (HY000): Incorrect 078-05-1120 value: 'a' for column 'ssn' at row 1'",
        ] {
            for sql in [
                "UPDATE people SET ssn = NULL",
                "UPDATE people SET city = 'Oslo'",
            ] {
                let told = mask_error_values_on(DatabaseType::MySql, &rules, &none, sql, message);
                assert!(!told.contains("1120"), "{told}");
            }
        }
    }

    /// Whatever the statement was, and whatever marks the text has in it.
    #[test]
    fn a_mysql_error_that_is_not_known_is_hidden_as_a_whole() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        let sql = "UPDATE people SET city = 'Oslo' WHERE id = 1";
        for text in [
            "078-05-1120 is not allowed",
            "number ` 078-05-1120 is not allowed",
            "number `a` 078-05-1120 `b` is not allowed",
            "Ann's number 078-05-1120 is not allowed",
            "it's 078-05-1120",
            "'078-05-1120'",
            "line one\n078-05-1120",
        ] {
            for start in ["", "Query execution error: "] {
                let message = format!("{start}Server error: `ERROR 1644 (45000): {text}'");
                let hidden = format!("{start}Server error: `ERROR 1644 (45000): {MASKED}'");
                for engine in [Some(DatabaseType::MySql), None] {
                    let told = mask_error_values_from(engine, &rules, &none, sql, sql, &message);
                    assert_eq!(told, hidden);
                    let again = mask_error_values_from(engine, &rules, &none, sql, sql, &told);
                    assert_eq!(again, hidden);
                }
                assert_eq!(catalog_error(sql, &message), hidden);
                // Without rules nothing is protected.
                let off = MaskingRules {
                    enabled: true,
                    patterns: Vec::new(),
                };
                let told = mask_error_values_on(DatabaseType::MySql, &off, &none, sql, &message);
                assert_eq!(told, message);
            }
        }
        // Names of keys and tables are names only if they look like one.
        for message in [
            "Server error: `ERROR 1452 (23000): Cannot add or update a child row: a foreign key constraint fails (`shop`.`people`, CONSTRAINT `078-05-1120` FOREIGN KEY (`ssn`) REFERENCES `numbers` (`id`))'",
            "Server error: `ERROR 1142 (42000): UPDATE command denied to user 'bob'@'h' for table '078-05-1120''",
        ] {
            let told = mask_error_values_on(DatabaseType::MySql, &rules, &none, sql, message);
            assert!(!told.contains("1120"), "{told}");
        }
    }

    #[test]
    fn a_taken_key_of_sql_server_keeps_its_names() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        for (code, text, names) in [
            (
                2627,
                "Violation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (078-05-1120).",
                "UQ_people",
            ),
            (
                2601,
                "Cannot insert duplicate key row in object 'dbo.people' with unique index 'IX_people'. The duplicate key value is (078-05-1120).",
                "IX_people",
            ),
        ] {
            for message in sql_server(code, text) {
                let engine = DatabaseType::SqlServer;
                let told = mask_error_values_on(engine, &rules, &none, "COMMIT", &message);
                for name in [names, "dbo.people", &code.to_string()] {
                    assert!(told.contains(name), "{told}");
                }
                assert!(!told.contains("1120"), "{told}");
            }
            // Elsewhere the same text may come from a trigger.
            let [message, _] = sql_server(code, text);
            let told =
                mask_error_values_on(DatabaseType::Postgres, &rules, &none, "COMMIT", &message);
            assert!(!told.contains("people"), "{told}");
        }
    }

    /// Under these numbers a trigger or a procedure can say anything.
    #[test]
    fn an_own_text_on_sql_server_is_hidden_and_its_number_stays() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        for (code, text) in [
            (50000, "078-05-1120 is not allowed"),
            (
                50000,
                "Ann's number '078-05-1120' is taken (code: 547, state: 0, class: 16)",
            ),
            (50000, "a' on server b (code: 102, x) 078-05-1120"),
            (
                50000,
                "one\nMsg 547, Level 16, State 0, Line 1\n078-05-1120",
            ),
            (50000, "078-05-1120 Msg 50000, Level 16, State 1, Line 1"),
            (50001, "078-05-1120"),
            (2147483647, "078-05-1120"),
            (13000, "078-05-1120"),
            (
                15600,
                "An invalid parameter or option was specified for procedure '078-05-1120'.",
            ),
        ] {
            let hidden = sql_server(code, MASKED);
            for (message, hidden) in sql_server(code, text).iter().zip(&hidden) {
                for sql in [
                    "UPDATE people SET city = 5 WHERE id = 1",
                    "COMMIT",
                    "SELECT * FROM t",
                ] {
                    for engine in [Some(DatabaseType::SqlServer), None] {
                        let told = mask_error_values_from(engine, &rules, &none, sql, sql, message);
                        assert_eq!(&told, hidden);
                        let again = mask_error_values_from(engine, &rules, &none, sql, sql, &told);
                        assert_eq!(&again, hidden);
                    }
                }
                let off = MaskingRules {
                    enabled: true,
                    patterns: Vec::new(),
                };
                let engine = DatabaseType::SqlServer;
                let told = mask_error_values_on(engine, &off, &none, "COMMIT", message);
                assert_eq!(&told, message);
            }
        }
        for (code, text) in [
            (102, "Incorrect syntax near 'FORM'."),
            (207, "Invalid column name 'citty'."),
            (208, "Invalid object name 'dbo.peple'."),
            (
                229,
                "The SELECT permission was denied on the object 'people', database 'shop', schema 'dbo'.",
            ),
            (
                515,
                "Cannot insert the value NULL into column 'ssn', table 'shop.dbo.people'; column does not allow nulls. UPDATE fails.",
            ),
            (
                547,
                "The UPDATE statement conflicted with the CHECK constraint \"CK_city\". The conflict occurred in database \"shop\", table \"dbo.people\", column 'city'.",
            ),
        ] {
            for message in sql_server(code, text) {
                let (engine, sql) = (DatabaseType::SqlServer, "UPDATE people SET city = 5");
                let told = mask_error_values_on(engine, &rules, &none, sql, &message);
                assert_eq!(told, message);
            }
        }
    }

    #[test]
    fn a_value_that_did_not_convert_is_hidden_for_every_statement() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        for (code, before, after) in [
            (
                245,
                "Conversion failed when converting the varchar value '",
                "' to data type int.",
            ),
            (
                248,
                "The conversion of the varchar value '",
                "' overflowed an int column.",
            ),
            (
                244,
                "The conversion of the varchar value '",
                "' overflowed an INT2 column. Use a larger integer column.",
            ),
            (
                220,
                "Arithmetic overflow error for data type tinyint, value = ",
                ".",
            ),
        ] {
            let value = if code == 220 { "7805" } else { "O' 7805" };
            for message in sql_server(code, &format!("{before}{value}{after}")) {
                for sql in ["UPDATE people SET city = 5 WHERE id = 1", "COMMIT"] {
                    let engine = DatabaseType::SqlServer;
                    let told = mask_error_values_on(engine, &rules, &none, sql, &message);
                    assert!(!told.contains("7805"), "{told}");
                    assert!(told.contains(&format!("{before}{MASKED}{after}")), "{told}");
                }
            }
        }
        let german = "Fehler beim Konvertieren des varchar-Werts \"7805\" in den int-Datentyp.";
        for message in sql_server(245, german) {
            let told =
                mask_error_values_on(DatabaseType::SqlServer, &rules, &none, "COMMIT", &message);
            assert!(!told.contains("7805"), "{told}");
        }
    }

    #[test]
    fn an_error_of_sql_server_with_nothing_but_names_stays_as_it_is() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        for (code, text) in [
            (
                515,
                "Cannot insert the value NULL into column 'ssn', table 'shop.dbo.people'; column does not allow nulls. UPDATE fails.",
            ),
            (
                547,
                "The UPDATE statement conflicted with the FOREIGN KEY constraint \"FK_city\". The conflict occurred in database \"shop\", table \"dbo.cities\", column 'id'.",
            ),
        ] {
            for message in sql_server(code, text) {
                for sql in ["UPDATE people SET city = 5 WHERE id = 1", "COMMIT"] {
                    let engine = DatabaseType::SqlServer;
                    let told = mask_error_values_on(engine, &rules, &none, sql, &message);
                    assert_eq!(told, message);
                }
            }
            // `ssn` is masked: the driver's own words around the text go.
            let told = sql_server(code, text).map(|message| {
                let (engine, sql) = (DatabaseType::SqlServer, "UPDATE people SET ssn = NULL");
                mask_error_values_on(engine, &rules, &none, sql, &message)
            });
            let [_, listed] = sql_server(code, text);
            assert_eq!(told, [format!("{text} (code: {code})"), listed]);
        }
    }

    /// Only the number that the server gave counts, and only for one error.
    #[test]
    fn an_error_inside_another_keeps_its_value_hidden() {
        let rules = MaskingRules::default();
        let none = MaskingOverrides::default();
        let sql = "UPDATE people SET ssn = NULL";
        let shown = |message: &str| {
            mask_error_values_on(DatabaseType::SqlServer, &rules, &none, sql, message)
        };
        let raised = "Msg 547, Level 16, State 0, Line 1\nThe value '078-05-1120' is not allowed";
        for message in sql_server(50000, raised) {
            let told = shown(&message);
            assert!(!told.contains("1120"), "{told}");
        }
        let names = "The UPDATE statement conflicted with the CHECK constraint 'CK_people'.";
        let value =
            "Conversion failed when converting the varchar value '078-05-1120' to data type int.";
        for (first, second) in [
            (sql_server(547, names), sql_server(245, value)),
            (sql_server(245, value), sql_server(547, names)),
        ] {
            for first in &first {
                for second in &second {
                    let told = shown(&format!("{first}\n{second}"));
                    assert!(!told.contains("1120"), "{told}");
                }
            }
        }
    }

    #[test]
    fn only_names_stay_in_the_errors_that_quote_them() {
        let rules = MaskingRules::default();
        let overrides = MaskingOverrides {
            include: vec![col("email")],
            exclude: vec![],
        };
        let sql = "SELECT f(email) FROM users";
        let clean = |message: &str| mask_error_values(&rules, &overrides, sql, message);
        // Values that look like a name.
        for message in [
            "Duplicate field key '4711'",
            "Duplicate field key 'AB-4711'",
            "[MAP_KEY_DOES_NOT_EXIST] Key '4711' does not exist.",
            "expected JSON array\nHINT: See the value of key \"4711\".",
            "relation \"x4711\" does not exist",
            "function \"x4711\" does not exist",
            "schema \"x4711\" does not exist",
            "database \"x4711\" does not exist",
            "column \"x4711\" of relation \"users\" does not exist",
            "The column 'x4711' was specified multiple times for 'p'.",
            "Could not find stored procedure 'x4711'.",
            "Invalid index '4711'",
            "Unknown object '4711'",
            "Unknown table 'x4711'",
        ] {
            let out = clean(message);
            assert!(!out.contains("4711"), "{out}");
            assert!(out.contains(MASKED), "{out}");
        }
        for message in [
            "Violation of UNIQUE KEY constraint 'UQ_a'. Cannot insert duplicate key in object 'dbo.people'.",
            "Cannot insert duplicate key row in object 'dbo.people' with unique index 'IX_a'.",
            "Cannot insert the value NULL into column 'name', table 'shop.dbo.people'; column does not allow nulls.",
            "The SELECT permission was denied on the object 'people', database 'shop', schema 'dbo'.",
            "The transaction log for database 'shop' is full due to 'users'.",
            "null value in column \"name\" of relation \"people\" violates not-null constraint",
            "new row for relation \"people\" violates check constraint \"people_ck\"",
            "update or delete on table \"people\" violates foreign key constraint \"fk_a\" on table \"orders\"",
            "Data too long for column 'name' at row 1",
        ] {
            assert_eq!(clean(message), message);
        }
        let message = "Duplicate entry '4711' for key 'people.name'";
        assert_eq!(clean(message), message.replace("4711", MASKED));
        // Only a duplicate entry is told with the name of a key.
        for message in [
            "Incorrect value: 'x' for key '4711'",
            "Incorrect value: 'x' 4711' for key 'y'",
            "Invalid text 'x' for key '4711'",
            "Invalid text 'x' for key '4711' y'",
            "Duplicate field key 'x' for key '4711'",
            "Duplicate entry 'x' for key '4711' y' for key 'people.name'",
        ] {
            let out = clean(message);
            assert!(!out.contains("4711"), "{out}");
            assert!(out.contains(MASKED), "{out}");
        }
    }

    #[test]
    fn values_are_taken_out_in_one_go() {
        let text = "masked = ann smith, Ann, a = 1, é, 12";
        assert_eq!(
            without_values(text, &["ann", "masked", "ann smith", "1", "é", ""]),
            "[masked] = [masked], Ann, a = [masked], [masked], 12"
        );
    }

    #[test]
    fn a_rule_for_a_whole_table_needs_the_table() {
        let rules = MaskingRules::default();
        for pattern in [
            "customers.*",
            "dbo.customers.*",
            r"/^customers\..*$/",
            r"/^customers\.(.*)$/",
            r"/^customers\.(?:.+)$/",
            r"/^customers\.[^.]*$/",
        ] {
            let overrides = MaskingOverrides {
                include: vec![table_rule(pattern)],
                exclude: vec![],
            };
            let hidden = |sql: &str, columns: &[&str]| {
                let columns: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
                columns_for_ai(&rules, &overrides, sql, &columns).hidden
            };
            let joined = "SELECT a.x, b.y FROM (SELECT 1 x) a JOIN (SELECT 2 y) b ON 1=1";
            assert_eq!(hidden(joined, &["x", "y"]), [false, false], "{pattern}");
            assert_eq!(hidden("SELECT total FROM orders", &["total"]), [false]);
            // The grid, which goes by the names in the statement.
            for (table, masked) in [("orders", false), ("customers", true)] {
                let words = [table.to_string()];
                let result = should_mask_result(&rules, &overrides, "total", None, Some(&words));
                assert!(!result || masked, "{pattern}: {table}");
            }
            let customers = "SELECT phone FROM customers JOIN orders USING (id)";
            assert_eq!(hidden(customers, &["phone"]), [true], "{pattern}");
            // Nothing is known about the statement.
            let unknown = should_mask_result(&rules, &overrides, "phone", None, None);
            assert!(unknown, "{pattern}");
        }
    }
}
