//! Pattern-based sensitive-column matching for result auto-masking.
//!
//! Globbing is implemented by hand (`*` any run, `?` one character, ASCII
//! case-insensitive). Patterns wrapped in slashes (`/…/`) are compiled as
//! case-insensitive regular expressions via the `regex` crate.

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;

mod plan;
mod trace;
#[cfg(test)]
mod trace_name_tests;
#[cfg(test)]
mod trace_scope_tests;
#[cfg(test)]
pub(crate) mod trace_tests;
pub use plan::{plan_names_masked_column, plan_without_values};
pub use sqlly_core::{MaskRule, MaskingOverrides, RuleScope};
pub(crate) use trace::is_followed_function;
pub use trace::{
    Reads, Traced, columns_for_ai, columns_for_ai_by_name, columns_for_ai_from, settings_columns,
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
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = lower(pattern).collect();
    let txt: Vec<char> = lower(text).collect();
    glob_match_chars(&pat, &txt)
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
    if let Some(inner) = regex_inner(pattern) {
        return with_regex(inner.to_string(), true, |regex| {
            regex.is_some_and(|regex| regex.is_match(candidate))
        });
    }
    glob_match(pattern, candidate)
}

/// [`pattern_matches`] with only `A` to `Z` in any case, outside a regular
/// expression.
fn pattern_matches_ascii_case(pattern: &str, candidate: &str) -> bool {
    if regex_inner(pattern).is_some() {
        return pattern_matches(pattern, candidate);
    }
    let letters = |text: &str| -> Vec<char> {
        let letters = text.chars().map(|c| c.to_ascii_lowercase());
        letters.collect()
    };
    glob_match_chars(&letters(pattern), &letters(candidate))
}

/// The names a rule that hides a column is checked against: the whole name
/// and what follows its last dot, whatever the rest looks like.
fn readings(column: &str) -> [&str; 2] {
    [column, column.rsplit('.').next().unwrap_or(column)]
}

/// Whether a rule that hides a column applies. `users.email` may be the
/// `email` of `users` or one name with a dot in it, so both readings count.
pub fn rule_matches(rule: &MaskRule, column: &str, table: Option<&str>) -> bool {
    let names = readings(column);
    match rule.scope {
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
    }
}

/// Whether a rule that shows a column applies. Stricter than
/// [`rule_matches`]: `user*` shows `user_id`, not `users.password`.
fn exemption_matches(rule: &MaskRule, column: &str, table: Option<&str>) -> bool {
    // Only a rule that hides a column takes letters like `Ñ` and `ñ` for one.
    let pattern_matches = pattern_matches_ascii_case;
    let bare = bare_column_name(column);
    match rule.scope {
        RuleScope::ColumnName => {
            pattern_matches(&rule.pattern, bare) || rule.pattern.eq_ignore_ascii_case(column)
        }
        RuleScope::TableDotColumn => {
            table.is_some_and(|table| pattern_matches(&rule.pattern, &format!("{table}.{bare}")))
        }
    }
}

/// Whether a `table.column` rule could apply to `column`, whose table is not
/// known. `words` are the names in the statement, `None` when that is not known
/// either: a rule for every column of a table counts only when it names it.
fn could_apply(rule: &MaskRule, column: &str, words: Option<&[String]>) -> bool {
    if rule.scope != RuleScope::TableDotColumn {
        return false;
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
        return with_regex(format!("^(?:{column_half})"), true, |half| {
            half.is_none_or(|half| names.iter().any(|name| half.is_match(name)))
        });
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
    masks(global, overrides, column, table, |rule| {
        rule_matches(rule, column, table)
    })
}

/// [`should_mask`] for a result column. Without a known table (a join, a
/// restored result), a `table.column` rule for that column name applies:
/// hiding a harmless value is better than showing a secret one. `words` are the
/// [`identifiers`] of the statement, `None` when it is not known.
pub fn should_mask_result(
    global: &MaskingRules,
    overrides: &MaskingOverrides,
    column: &str,
    table: Option<&str>,
    words: Option<&[String]>,
) -> bool {
    masks(global, overrides, column, table, |rule| {
        rule_matches(rule, column, table) || (table.is_none() && could_apply(rule, column, words))
    })
}

fn masks(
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
            .any(|rule| exemption_matches(rule, column, table))
        && overrides.include.iter().chain(&global.patterns).any(hides)
}

/// Whether any of `words` names a masked column. A `table.column` rule counts
/// when both of its names appear, wherever they are. With more words than can
/// be paired in good time, it counts in any case.
fn mentions_masked_column(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    words: &[String],
) -> bool {
    if !rules.enabled {
        return false;
    }
    if words
        .iter()
        .any(|name| should_mask(rules, overrides, name, None))
    {
        return true;
    }
    if !has_table_rule(rules, overrides) {
        return false;
    }
    let patterns: Vec<Pattern> = overrides
        .include
        .iter()
        .chain(&rules.patterns)
        .filter(|rule| rule.scope == RuleScope::TableDotColumn)
        .filter_map(|rule| Pattern::new(&rule.pattern))
        .collect();
    let words: std::collections::BTreeSet<&String> = words.iter().collect();
    if words.len() > MAX_PAIRED_WORDS {
        return true;
    }
    let mut full = String::new();
    let mut letters = Vec::new();
    words.iter().any(|name| {
        words.iter().any(|table| {
            readings(name).iter().any(|name| {
                full.clear();
                full.extend([table.as_str(), ".", name]);
                letters.clear();
                letters.extend(lower(&full));
                patterns.iter().any(|pattern| match pattern {
                    Pattern::Regex(regex) => regex.is_match(&full),
                    Pattern::Glob(glob) => glob_match_chars(glob, &letters),
                })
            }) && should_mask(rules, overrides, name, Some(table))
        })
    })
}

/// Whether `sql` names a masked column. A `*` names none.
pub fn names_masked_column(rules: &MaskingRules, overrides: &MaskingOverrides, sql: &str) -> bool {
    mentions_masked_column(rules, overrides, &identifiers(sql))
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
}

fn has_table_rule(rules: &MaskingRules, overrides: &MaskingOverrides) -> bool {
    let mut all = overrides.include.iter().chain(&rules.patterns);
    rules.enabled && all.any(|rule| rule.scope == RuleScope::TableDotColumn)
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
    let unknown = engine.is_kql() && what_it_reads(engine, rules, overrides, sql) == Reads::Unknown;
    unknown.then_some(
        "SQLly could not follow this query, so it masked every column of the result. \
         A simpler query may show more: plain names, common operators and built-in functions.",
    )
}

/// `message` without the stored values a database quotes in its errors
/// (`Conversion failed when converting the varchar value 'ann@x.org'`), for a
/// statement that reads a masked column or `*`. What `sql` itself says stays:
/// whoever gets the message already has it.
pub fn mask_error_values(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    message: &str,
) -> String {
    mask_error_values_from(rules, overrides, sql, sql, message)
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
    mask_error_values_from(rules, overrides, reads, sql, message)
}

/// [`mask_error_values`] for a statement that reads the results of others:
/// `reads` is all of their text, `sql` its own.
pub fn mask_error_values_from(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    reads: &str,
    sql: &str,
    message: &str,
) -> String {
    let may_read_masked = reads.contains('*')
        || trace::may_be_kql(reads)
        || mentions_masked_column(rules, overrides, &identifiers(reads));
    if !rules.enabled || !may_read_masked {
        return message.to_string();
    }
    redact_values(&sql.to_lowercase(), message)
}

/// Replaces what `message` quotes unless `known` says it. A stored value may
/// hold quotes and parentheses itself, so where it ends is only believed when
/// nothing after it could still belong to it; otherwise the rest goes too.
fn redact_values(known: &str, message: &str) -> String {
    if let Some(names) = names_of_a_mysql_error(message) {
        return names;
    }
    use std::sync::LazyLock;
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
            r#"(?i)(?:['"`] for key|\bconstraint|\btrigger|\bunique index"#,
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
            r#"(?i)^(?: for key ['"][^'"\s]*['"]"#,
            r#"| for column [^\s]+(?: at row \d+)?"#,
            r#"| for function [\w.]+"#,
            r#"| to data type \w+(?: ?\([\d, ]*\))?"#,
            r#"| to (?:a |an )?\w+)?[\s.;,:)]*(?:The statement has been terminated\.\s*)?$"#,
        ))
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
    let mut out = String::with_capacity(message.len());
    let mut kept = 0;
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
            let before = &message[..mark.start()];
            let first = first_close(message, start, quote);
            let rest = |i: usize| &message[i + quote.len()..];
            let is_value = VALUE.is_match(before);
            if let Some(first) = first.filter(|_| !is_value) {
                let text = &message[start..first];
                let is_name = NAMED.is_match(before)
                    && text
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_.$-".contains(c));
                if text.is_empty() || is_name || contains_term(known, &text.to_lowercase()) {
                    at = first + quote.len();
                    continue;
                }
            }
            let end = match first {
                Some(first) if !rest(first).contains(quote) => Some(first),
                _ => {
                    let ends = |says_more: bool| {
                        message[start..]
                            .rmatch_indices(quote)
                            .map(|(i, _)| start + i)
                            .filter(|i| AFTER_QUOTE.is_match(rest(*i)))
                            .find(|i| !says_more || rest(*i).contains(char::is_alphabetic))
                    };
                    // `'…' for key 'name'` ends in a quote that is not the value's.
                    ends(true).or_else(|| ends(false))
                }
            };
            (start, end)
        };
        let value = &message[start..end.unwrap_or(message.len())];
        let said = value.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
        if end.is_some() && (value.is_empty() || contains_term(known, &said.to_lowercase())) {
            at = end.map_or(message.len(), |end| end + 1);
            continue;
        }
        out.push_str(&message[kept..start]);
        out.push_str(MASKED);
        kept = end.unwrap_or(message.len());
        at = end.map_or(message.len(), |end| end + 1);
        if at >= message.len() {
            break;
        }
    }
    out.push_str(&message[kept..]);
    out
}

/// The two messages of MySQL and MariaDB that quote names and no stored value,
/// without the user and host. Only when nothing else is in the message: a
/// trigger of the user's own may say anything, under its own number.
fn names_of_a_mysql_error(message: &str) -> Option<String> {
    static FOREIGN_KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^[\w :]*`?ERROR 14(?:51|52) \(23000\): ",
            r"Cannot (?:add or update a child|delete or update a parent) row: ",
            r"a foreign key constraint fails \(`[^`]+`(?:\.`[^`]+`)?, CONSTRAINT `[^`]+` ",
            r"FOREIGN KEY \((?:`[^`]+`(?:, )?)+\) REFERENCES `[^`]+`(?:\.`[^`]+`)? ",
            r"\((?:`[^`]+`(?:, )?)+\)",
            r"(?: ON (?:DELETE|UPDATE) (?:CASCADE|RESTRICT|NO ACTION|SET NULL|SET DEFAULT))*",
            r"\)[`'.\s]*$",
        ))
        .expect("a valid pattern")
    });
    static DENIED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^([\w :]*`?ERROR 114[23] \(42000\): [A-Z]+(?: [A-Z]+)?(?:, ?[A-Z]+)* ",
            r"command denied to user )'[^']*'@'[^']*'",
            r"( for (?:column '[^']+' in )?table (?:'[^']+'|`[^`]+`(?:\.`[^`]+`)?)[`'.\s]*)$",
        ))
        .expect("a valid pattern")
    });
    if FOREIGN_KEY.is_match(message) {
        return Some(message.to_string());
    }
    let denied = DENIED.captures(message)?;
    Some(format!("{}'{MASKED}'{}", &denied[1], &denied[2]))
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
    let mut out = text.to_string();
    for value in values.iter().filter(|value| !value.is_empty()) {
        let mut from = 0;
        while let Some(at) = out[from..].find(value).map(|at| from + at) {
            let end = at + value.len();
            if is_term(&out, at, end) {
                out.replace_range(at..end, MASKED);
                from = at + MASKED.len();
            } else {
                from = end;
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
    /// `[` starts an array or an index, not a name (all but SQL Server and
    /// SQLite). It matters where the two end differently.
    arrays: bool,
    /// `//` starts a comment (Snowflake). Not among [`Reading::all`].
    slash_comments: bool,
    /// `/* /* */ */` is one comment (PostgreSQL, SQL Server). Not among
    /// [`Reading::all`].
    nested_comments: bool,
}

impl Reading {
    /// The ways in which engines could read `sql`, the plain one first.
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
        all
    }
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

/// Identifier-shaped words in `sql`, string literals and comments left out.
/// The engine is not known here, so where engines disagree about what is a
/// comment or a string, the words under every reading count: a word too many
/// can only hide more.
pub fn identifiers(sql: &str) -> Vec<String> {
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

fn lexemes(sql: &str) -> Vec<Lexeme> {
    lexemes_as(sql, Reading::default())
}

fn lexemes_as(sql: &str, reading: Reading) -> Vec<Lexeme> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i += 1;
            while i < chars.len() {
                if reading.backslash && chars[i] == '\\' {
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
            || (c == '/' && chars.get(i + 1) == Some(&'/') && reading.slash_comments)
        {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut open = 1;
            while i < chars.len() && open > 0 {
                let pair = (chars[i], chars.get(i + 1));
                if pair == ('*', Some(&'/')) {
                    open -= 1;
                    i += 2;
                } else if reading.nested_comments && pair == ('/', Some(&'*')) {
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
            while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '$')) {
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
            assert!(!mentions_masked_column(&rules, &overrides, &words));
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
