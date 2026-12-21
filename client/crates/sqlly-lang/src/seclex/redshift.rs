//! Amazon Redshift lexical rules for the security lexer.
//!
//! Redshift grew out of PostgreSQL 8.0, so it keeps that family's quoting
//! (`E'…'`, `$tag$…$tag$`, doubled quotes) but not the later defaults:
//! 8.0 had no `standard_conforming_strings`, and a backslash inside a plain
//! `'…'` escaped the next character. The Redshift guide does not say which
//! rule applies today, so a text that holds a backslash is read both ways.
//! The same goes for nested block comments and for a bare carriage return
//! at the end of a `--` comment: both follow PostgreSQL by default and get a
//! second reading when the text could tell them apart.

use super::rules::{Dollar, Rules};

/// The default reading. `base` is the plain rule set of `rules::primary`.
pub(super) fn primary(base: Rules) -> Rules {
    Rules {
        single_backslash: true,
        nested_comments: true,
        line_ends_at_cr: true,
        e_strings: true,
        dollar: Dollar::Tagged,
        ..base
    }
}

/// Every other reading of `sql` that can move a token boundary.
pub(super) fn alternates(sql: &str, base: Rules) -> Vec<(Rules, String)> {
    let bytes = sql.as_bytes();
    let has_backslash = bytes.contains(&b'\\');
    let may_nest = bytes.windows(2).filter(|w| *w == b"/*").count() >= 2;
    let has_lone_cr = bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'));
    // `false` is the default rule, `true` the other one.
    let options = |matters: bool| {
        if matters {
            &[false, true][..]
        } else {
            &[false][..]
        }
    };

    let mut out = Vec::new();
    for &plain_backslash in options(has_backslash) {
        for &flat in options(may_nest) {
            for &runs_on in options(has_lone_cr) {
                if !(plain_backslash || flat || runs_on) {
                    continue;
                }
                let rules = Rules {
                    single_backslash: !plain_backslash,
                    nested_comments: !flat,
                    line_ends_at_cr: !runs_on,
                    ..base
                };
                let mut notes = Vec::new();
                if plain_backslash {
                    notes.push("backslash is an ordinary character in strings");
                }
                if flat {
                    notes.push("block comments do not nest");
                }
                if runs_on {
                    notes.push("a bare carriage return does not end a -- comment");
                }
                out.push((rules, format!("Amazon Redshift ({})", notes.join(", "))));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::seclex::{LexEngine, LexTarget, views};

    fn shadows(sql: &str) -> Vec<String> {
        views(sql, LexTarget::Engine(LexEngine::Redshift))
            .views
            .into_iter()
            .map(|v| v.shadow)
            .collect()
    }

    #[test]
    fn ordinary_sql_has_one_reading() {
        let found = shadows("select 'it''s', \"Q\" from t -- done\r\nwhere a = $$x;y$$");
        assert_eq!(found.len(), 1);
        assert!(!found[0].contains("it"), "{found:?}");
        assert!(!found[0].contains("done"), "{found:?}");
        assert!(!found[0].contains("x;y"), "{found:?}");
    }

    #[test]
    fn a_backslash_before_a_quote_is_read_both_ways() {
        let found = shadows(r"select 'a\'; drop table t; --'");
        assert_eq!(found.len(), 2);
        assert!(!found[0].contains("drop"), "{found:?}");
        assert!(found[1].contains("drop table t"), "{found:?}");
    }

    #[test]
    fn nested_comments_are_read_both_ways() {
        let found = shadows("select 1 /* a /* b */ ; drop table t /* c */ */");
        assert!(found.iter().any(|s| s.contains("drop table t")));
        assert!(found.iter().any(|s| !s.contains("drop table t")));
    }

    #[test]
    fn a_bare_carriage_return_is_read_both_ways() {
        let found = shadows("select 1 -- x\rdrop table t");
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("drop table t"));
        assert!(!found[1].contains("drop table t"));
    }

    #[test]
    fn escape_and_dollar_strings_hide_their_contents() {
        for sql in [
            r"select E'a\'; drop table t'",
            "select $q$; drop table t$q$",
        ] {
            assert!(shadows(sql).iter().any(|s| !s.contains("drop")), "{sql}");
        }
    }

    #[test]
    fn a_double_quoted_name_stays_a_name() {
        let found = shadows("select \"drop\"\"x\" from t");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains('['), "{found:?}");
    }
}
