//! Hides data values in excerpts of code: lines of SQL, Python, M or DAX that
//! are shown, exported or sent as part of an answer about the code.
//!
//! An excerpt can be cut anywhere and its language is not known, so a value is
//! never told from a name by grammar alone. Where the quotes do not add up,
//! the whole excerpt is hidden.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use super::{
    MASKED, MaskingRules, has_table_rule, identifiers, is_model_regex, should_mask_result,
    table_column_is_masked,
};
use crate::notebook_security::redact::mask_secrets;
use sqlly_core::{MaskRule, MaskingOverrides, RuleScope};

/// The longest text read again for names that only a quoting rule can tell.
const MAX_QUOTED: usize = 64 * 1024;

/// Names remembered; more are looked up each time.
const MAX_SEEN: usize = 100_000;

/// What stands before a quote and belongs to the string: `N'…'`, `rb"…"`.
const STRING_PREFIXES: &[&str] = &["n", "e", "u", "x", "b", "r", "f", "br", "rb", "fr", "rf"];

/// The masking rules, ready to be asked about many excerpts.
pub struct CodeMasks {
    rules: MaskingRules,
    own: MaskingOverrides,
    table_rules: bool,
    /// A rule is a regular expression for names like `Sales[Email]`, which
    /// code writes in too many ways to look for.
    model_regex: bool,
    seen: Mutex<HashMap<String, bool>>,
}

impl CodeMasks {
    /// `include` holds the rules that connections add. Code is not read through
    /// one connection, so all of them count, and what a connection exempts is
    /// still hidden.
    pub fn new(rules: MaskingRules, include: Vec<MaskRule>) -> Self {
        let own = MaskingOverrides {
            include,
            exclude: Vec::new(),
        };
        let model_regex = own
            .include
            .iter()
            .chain(&rules.patterns)
            .any(is_model_regex);
        Self {
            table_rules: model_regex || has_table_rule(&rules, &own),
            model_regex,
            rules,
            own,
            seen: Mutex::default(),
        }
    }

    /// For rules that are there and cannot be read: any column may be private.
    pub fn everything() -> Self {
        let rule = MaskRule {
            pattern: "*".into(),
            scope: RuleScope::ColumnName,
        };
        Self::new(
            MaskingRules {
                enabled: true,
                patterns: vec![rule],
            },
            Vec::new(),
        )
    }

    /// Whether a mask covers this column.
    pub fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        let schema = Some(schema).filter(|s| !s.is_empty());
        self.rules.enabled
            && (self.hides_name(column)
                || (self.table_rules
                    && table_column_is_masked(&self.rules, &self.own, schema, table, column)))
    }

    /// `text` without the secrets in it (passwords, keys, tokens), which holds
    /// whether or not masking is on.
    pub fn secrets(&self, text: &str) -> String {
        without_secrets(text)
    }

    /// An excerpt without its secrets and, when it has to do with a masked
    /// column, without its strings, numbers and comments. `covered` says that
    /// it does; otherwise its own words and `words` tell. A string that is the
    /// name of something (`is_name`) stays.
    pub fn code(
        &self,
        text: &str,
        covered: bool,
        words: &BTreeSet<String>,
        is_name: &dyn Fn(&str) -> bool,
    ) -> String {
        let text = without_secrets(text);
        if !self.is_covered(&text, covered, words) {
            return text;
        }
        hide_literals(&text, is_name).unwrap_or_else(|| MASKED.to_string())
    }

    /// [`Self::code`] for a comment, where any word can be a value.
    pub fn comment(&self, text: &str, covered: bool) -> String {
        let text = without_secrets(text);
        if self.is_covered(&text, covered, &BTreeSet::new()) {
            MASKED.to_string()
        } else {
            text
        }
    }

    fn is_covered(&self, text: &str, covered: bool, words: &BTreeSet<String>) -> bool {
        self.rules.enabled
            && !text.trim().is_empty()
            && (covered || words.iter().any(|word| self.hides_name(word)) || self.touches(text))
    }

    /// Whether `text`, of any length, names a masked column anywhere, also in
    /// strings and comments.
    pub fn touches(&self, text: &str) -> bool {
        if !self.rules.enabled {
            return false;
        }
        if self.model_regex {
            return true;
        }
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let mut seen: HashSet<&str> = HashSet::new();
        let found = text
            .split(|c: char| !is_word(c))
            .chain(names_of_several_words(text))
            .filter(|name| !name.is_empty())
            .any(|name| seen.insert(name) && self.hides_name(name));
        // `[a]]b]` and the like.
        if found
            || (text.len() <= MAX_QUOTED
                && identifiers(text).iter().any(|name| self.hides_name(name)))
        {
            return true;
        }
        if !self.table_rules {
            return false;
        }
        // A rule for every column of a table counts where the table is named.
        // The column asked about is one that no other kind of rule names.
        let names: Vec<String> = seen.into_iter().map(str::to_string).collect();
        should_mask_result(&self.rules, &self.own, "zq7", None, Some(&names))
    }

    /// Whether a column of this name is masked in some table.
    fn hides_name(&self, name: &str) -> bool {
        let seen = || self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = seen().get(name) {
            return *known;
        }
        let hides = should_mask_result(&self.rules, &self.own, name, None, Some(&[]));
        let mut seen = seen();
        if seen.len() < MAX_SEEN {
            seen.insert(name.to_string(), hides);
        }
        hides
    }
}

/// [`mask_secrets`] for text that may end in `…` in the middle of a secret,
/// where the pattern of the whole one no longer fits.
fn without_secrets(text: &str) -> String {
    let Some(stem) = text.strip_suffix('\u{2026}') else {
        return mask_secrets(text).0;
    };
    let mut stem = stem.to_string();
    for quote in ['"', '\''] {
        if stem.matches(quote).count() % 2 == 1 {
            stem.push(quote);
            stem = mask_secrets(&stem).0;
            stem.pop();
        }
    }
    let mut stem = mask_secrets(&stem).0;
    let last = stem.rfind(char::is_whitespace).map_or(0, |at| {
        at + stem[at..].chars().next().map_or(1, char::len_utf8)
    });
    let word = &stem[last..];
    if word.chars().count() >= 16 && word.contains(|c: char| c.is_ascii_digit()) {
        stem.truncate(last);
        stem.push_str(MASKED);
    }
    stem.push('\u{2026}');
    stem
}

/// `code` without strings, numbers and comments, or `None` when it cannot be
/// told where a string starts and ends.
fn hide_literals(code: &str, is_name: &dyn Fn(&str) -> bool) -> Option<String> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let names = |text: &str| {
        is_name(text)
            || text
                .split('.')
                .all(|part| is_name(part.trim_matches(['[', ']', '`'])))
    };
    let mut out = String::with_capacity(code.len());
    // The word that ends right before `rest`.
    let mut word = String::new();
    let mut rest = code;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if c == '\'' || c == '"' {
            // `don't` opens nothing, and then the next quote is not what it
            // seems either.
            let prefix = word.to_ascii_lowercase();
            if !prefix.is_empty() && !STRING_PREFIXES.contains(&prefix.as_str()) {
                return None;
            }
            let end = after.find(c)?;
            let (inside, next) = (&after[..end], &after[end + 1..]);
            let says_nothing = !inside.is_empty() && !inside.contains(char::is_alphanumeric);
            // `, ` between two quotes is what stands between two strings when
            // the code starts inside one.
            if says_nothing || inside.contains('\\') || next.starts_with(is_word) {
                return None;
            }
            out.push(c);
            out.push_str(if inside.is_empty() || names(inside) {
                inside
            } else {
                MASKED
            });
            out.push(c);
            word.clear();
            rest = next;
            continue;
        }
        if c == '#' || ["--", "//", "/*"].iter().any(|open| rest.starts_with(open)) {
            out.push_str(MASKED);
            return Some(out);
        }
        if c.is_numeric() && word.is_empty() {
            let end = rest
                .find(|c: char| !(is_word(c) || c == '.'))
                .unwrap_or(rest.len());
            out.push_str(MASKED);
            rest = &rest[end..];
            // Not a prefix: `5'` opens nothing that is known.
            word.push('0');
            continue;
        }
        if is_word(c) {
            word.push(c);
        } else {
            word.clear();
        }
        out.push(c);
        rest = after;
    }
    Some(out)
}

/// The parts of `text` that may be a name of more than one word. Such names
/// stand between quotes, tags or separators: `['kunden-nr']`, `[Card Number]`,
/// `<kunden-nr>`.
pub(super) fn names_of_several_words(text: &str) -> impl Iterator<Item = &str> {
    let between = |c: char| "'\"`[]<>=,;:(){}/\n\r\t".contains(c);
    let clean = |part| str::trim_matches(part, |c: char| c.is_whitespace() || c == '\\');
    let whole = |part: &&str| {
        part.len() <= 128 && part.contains(|c: char| !(c.is_alphanumeric() || c == '_'))
    };
    text.split(between)
        .chain(text.split(move |c: char| between(c) || c == '.'))
        .map(clean)
        .filter(whole)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masks(include: &[(&str, RuleScope)]) -> CodeMasks {
        let include = include
            .iter()
            .map(|(pattern, scope)| MaskRule {
                pattern: (*pattern).into(),
                scope: *scope,
            })
            .collect();
        CodeMasks::new(MaskingRules::default(), include)
    }

    fn code(text: &str) -> String {
        masks(&[]).code(text, false, &BTreeSet::new(), &|name| {
            ["ssn", "users", "dbo", "id"].contains(&name.to_lowercase().as_str())
        })
    }

    #[test]
    fn values_beside_a_masked_column_are_hidden_and_names_stay() {
        for (text, wanted) in [
            (
                "CASE WHEN ssn = '123-45-6789' THEN 1 END",
                "CASE WHEN ssn = '[masked]' THEN [masked] END",
            ),
            (
                "ssn IN (N'ann''s', 123456789)",
                "ssn IN (N'[masked]''[masked]', [masked])",
            ),
            (
                r#"df["ssn"] == "123-45-6789""#,
                r#"df["ssn"] == "[masked]""#,
            ),
            (
                r#"spark.table("dbo.users").select("SSN", 'x9')"#,
                r#"spark.table("dbo.users").select("SSN", '[masked]')"#,
            ),
            (
                "ssn = 123-45-6789 -- Ann Smith",
                "ssn = [masked]-[masked]-[masked] [masked]",
            ),
            ("t1.ssn + x_2", "t1.ssn + x_2"),
        ] {
            assert_eq!(code(text), wanted, "{text}");
        }
    }

    #[test]
    fn a_regular_expression_for_a_model_column_hides_values() {
        let own = masks(&[(r"/^Sales\[Email\]$/", RuleScope::ColumnName)]);
        assert!(own.covers("", "Sales", "Email"));
        assert!(!own.covers("", "Sales", "City"));
        let text = "CALCULATE([Total], 'Sales'[Email] = \"ann@x.org\")";
        assert!(own.touches(text));
        let shown = own.code(text, false, &BTreeSet::new(), &|_| false);
        assert!(!shown.contains("ann"), "{shown}");
    }

    #[test]
    fn code_with_nothing_masked_is_left_alone() {
        for text in ["region = 'West' AND year > 2024", "don't", ""] {
            assert_eq!(code(text), text);
        }
    }

    #[test]
    fn quotes_that_do_not_add_up_hide_the_whole_excerpt() {
        for text in [
            "ssn = '123-45-67\u{2026}",
            // The line starts inside a string.
            "ann', 'bob', 'eve' /* ssn",
            "45-6789', '987-65-4321') AND ssn > '",
            // Two apostrophes in a comment turn text and strings around.
            "don't use ssn 'ann smith' here, won't work",
            r"ssn = 'it\'s ann' OR x = 'b'",
            "concat(ssn, ', ')",
        ] {
            assert_eq!(code(text), MASKED, "{text}");
        }
    }

    #[test]
    fn secrets_go_whatever_the_columns_are_called() {
        let mut off = masks(&[]);
        off.rules.enabled = false;
        for masks in [masks(&[]), off] {
            for text in [
                "jdbc:sqlserver://h;user=a;password=Hunter2x;",
                "CREATE LOGIN a WITH PASSWORD = 'Hunter2x'",
                "CREATE LOGIN a WITH PASSWORD = 'Hunter2x\u{2026}",
                "https://a.blob.core.windows.net/c?sig=Hunter2xHunter2xHunter2x%3D",
                "key('Hunter2xHunter2xHunter2x\u{2026}",
            ] {
                let out = masks.code(text, false, &BTreeSet::new(), &|_| false);
                assert!(!out.contains("Hunter2x"), "{out}");
                assert!(!masks.secrets(text).contains("Hunter2x"));
                assert!(!masks.comment(text, false).contains("Hunter2x"));
            }
        }
    }

    #[test]
    fn rules_of_tables_and_words_of_the_whole_code_count() {
        let all = masks(&[("users.*", RuleScope::TableDotColumn)]);
        let none = BTreeSet::new();
        let ask = |text: &str, words: &BTreeSet<String>| all.code(text, false, words, &|_| false);
        assert_eq!(
            ask("FROM dbo.users WHERE a = 'x1'", &none),
            "FROM dbo.users WHERE a = '[masked]'"
        );
        assert_eq!(
            ask("FROM orders WHERE a = 'x1'", &none),
            "FROM orders WHERE a = 'x1'"
        );
        let one = masks(&[("mail", RuleScope::ColumnName)]);
        let words = BTreeSet::from(["mail".to_string()]);
        assert_eq!(
            one.code("a = 'x1'", false, &words, &|_| false),
            "a = '[masked]'"
        );
        assert!(all.covers("dbo", "users", "a") && !all.covers("dbo", "orders", "a"));

        let one = masks(&[("dbo.users.mail", RuleScope::TableDotColumn)]);
        assert_eq!(
            one.code("mail = 'a@b.c'", false, &none, &|_| false),
            "mail = '[masked]'"
        );
        let accent = masks(&[("contrase\u{f1}a", RuleScope::ColumnName)]);
        assert!(accent.covers("", "t", "CONTRASE\u{d1}A"));
        assert_eq!(
            accent.code("CONTRASE\u{d1}A = 'x1'", false, &none, &|_| false),
            "CONTRASE\u{d1}A = '[masked]'"
        );
    }

    #[test]
    fn a_comment_about_a_masked_column_is_hidden_whole() {
        let masks = masks(&[]);
        assert_eq!(masks.comment("-- ssn of Ann Smith", false), MASKED);
        assert_eq!(masks.comment("-- as Ann Smith asked", true), MASKED);
        assert_eq!(
            masks.comment("-- region of the order", false),
            "-- region of the order"
        );
    }

    #[test]
    fn names_of_more_than_one_word_are_found_between_quotes_and_tags() {
        let masks = masks(&[
            ("kunden-nr", RuleScope::ColumnName),
            ("card holder", RuleScope::ColumnName),
        ]);
        for text in [
            "df['kunden-nr'] == 'K-7'",
            r#"{\"Kunden-Nr\": 7}"#,
            "<kunden-nr>K-7</kunden-nr>",
            "kunden-nr: K-7",
            "t.[Card Holder] = 'Ann'",
            "SELECT dbo.t.`kunden-nr`",
        ] {
            assert!(masks.touches(text), "{text}");
        }
        for text in ["kunden - nr", "a.card, b.holder", ""] {
            assert!(!masks.touches(text), "{text}");
        }
        let text = "df['kunden-nr'] == 'K-7'";
        assert_eq!(
            masks.code(text, false, &BTreeSet::new(), &|n| n == "kunden-nr"),
            "df['kunden-nr'] == '[masked]'"
        );
    }

    #[test]
    fn rules_that_cannot_be_read_cover_every_column() {
        let all = CodeMasks::everything();
        assert!(all.covers("dbo", "orders", "region") && all.touches("region"));
        assert_eq!(
            all.code("region = 'West'", false, &BTreeSet::new(), &|_| false),
            "region = '[masked]'"
        );
    }
}
