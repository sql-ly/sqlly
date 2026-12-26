//! Pattern-based sensitive-column matching for result auto-masking.
//!
//! Globbing is implemented by hand (`*` any run, `?` one character, ASCII
//! case-insensitive). Patterns wrapped in slashes (`/…/`) are compiled as
//! case-insensitive regular expressions via the `regex` crate.

use serde::{Deserialize, Serialize};

mod trace;
#[cfg(test)]
pub(crate) mod trace_tests;
pub use sqlly_core::{MaskRule, MaskingOverrides, RuleScope};
pub use trace::{
    Traced, columns_for_ai, columns_for_ai_by_name, settings_columns, table_column_is_masked,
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

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let txt: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    glob_match_chars(&pat, &txt)
}

fn glob_match_chars(pat: &[char], txt: &[char]) -> bool {
    match pat.first() {
        None => txt.is_empty(),
        Some('*') => {
            let rest = skip_stars(pat);
            glob_match_chars(rest, txt) || (!txt.is_empty() && glob_match_chars(pat, &txt[1..]))
        }
        Some('?') => !txt.is_empty() && glob_match_chars(&pat[1..], &txt[1..]),
        Some(ch) => !txt.is_empty() && txt[0] == *ch && glob_match_chars(&pat[1..], &txt[1..]),
    }
}

fn skip_stars(pat: &[char]) -> &[char] {
    let n = pat.iter().take_while(|c| **c == '*').count();
    &pat[n..]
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
                letters.extend(full.chars().map(|c| c.to_ascii_lowercase()));
                patterns.iter().any(|pattern| match pattern {
                    Pattern::Regex(regex) => regex.is_match(&full),
                    Pattern::Glob(glob) => glob_match_chars(glob, &letters),
                })
            }) && should_mask(rules, overrides, name, Some(table))
        })
    })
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
            None => {
                let glob = pattern.chars().map(|c| c.to_ascii_lowercase());
                Some(Self::Glob(glob.collect()))
            }
        }
    }
}

fn has_table_rule(rules: &MaskingRules, overrides: &MaskingOverrides) -> bool {
    let mut all = overrides.include.iter().chain(&rules.patterns);
    rules.enabled && all.any(|rule| rule.scope == RuleScope::TableDotColumn)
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

/// [`mask_error_values`] for a statement that reads the results of others:
/// `reads` is all of their text, `sql` its own.
pub fn mask_error_values_from(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    reads: &str,
    sql: &str,
    message: &str,
) -> String {
    let may_read_masked =
        reads.contains('*') || mentions_masked_column(rules, overrides, &identifiers(reads));
    if !rules.enabled || !may_read_masked {
        return message.to_string();
    }
    static QUOTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // Quoted text (an apostrophe inside a word opens nothing, and a cut
        // message may lack the closing quote), `(col)=(value)`, `value is
        // (…)`, `row contains (…)` and `value: …`.
        regex::Regex::new(concat!(
            r#"(?is)(?:^|\W)'((?:[^']|''|'\w)*)(?:'|$)"#,
            r#"|(?:^|\W)"((?:[^"]|""|"\w)*)(?:"|$)"#,
            r#"|`([^`]*)(?:`|$)"#,
            r#"|(?:=\s*|\bvalues? is |\bcontains )\(([^\n]*?)\)(?:[\s.,;]|$)"#,
            r#"|\bvalues?:\s*([^\s'"`(][^\n]*)"#,
        ))
        .expect("a valid pattern")
    });
    let known = sql.to_lowercase();
    let mut out = String::with_capacity(message.len());
    let mut last = 0;
    for found in QUOTED.captures_iter(message) {
        let Some(value) = found.iter().skip(1).flatten().next() else {
            continue;
        };
        if value.is_empty() || contains_term(&known, &value.as_str().to_lowercase()) {
            continue;
        }
        out.push_str(&message[last..value.start()]);
        out.push_str(MASKED);
        last = value.end();
    }
    out.push_str(&message[last..]);
    out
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

/// Identifier-shaped words in `sql`, string literals and comments left out.
pub fn identifiers(sql: &str) -> Vec<String> {
    lexemes(sql)
        .into_iter()
        .filter_map(|token| match token {
            Lexeme::Name(name, _) => Some(name),
            Lexeme::Mark(_) => None,
        })
        .collect()
}

fn lexemes(sql: &str) -> Vec<Lexeme> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i += 1;
            while i < chars.len() {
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
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                i += 1;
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
            '[' => Some(']'),
            '"' => Some('"'),
            '`' => Some('`'),
            _ => None,
        } {
            i += 1;
            let mut name = String::new();
            while i < chars.len() {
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
