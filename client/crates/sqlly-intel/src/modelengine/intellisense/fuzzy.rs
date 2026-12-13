//! Fuzzy symbol matching, mirroring the Swift `CompletionMatcher` semantics:
//! non-keyword candidates always match on *contains* as the floor, word-start
//! capital-letter (camel-hump) matching is supported, and a query typed with
//! interior capitals (`PuOr`) is explicit camel intent — each chunk must begin
//! a word, and a hit outranks a plain prefix hit, so `PuOr` puts
//! `PurchaseOrder` above `Purple`.

pub use crate::intellisense::score::fuzzy::{
    ACRONYM_SCORE, CAMEL_SCORE, CONTAINS_SCORE, PREFIX_SCORE, score,
};

#[cfg(test)]
mod tests {
    use crate::modelengine::intellisense::fuzzy;

    fn with_humps<R>(hump_matching: bool, f: impl FnOnce() -> R) -> R {
        crate::matching::with_match_options(
            crate::matching::MatchOptions {
                hump_matching,
                ..Default::default()
            },
            f,
        )
    }

    /// Hump matching off: only case-insensitive prefix/substring hits, so the
    /// camel/acronym queries the tests below rely on stop matching.
    #[test]
    fn humps_off_matches_case_insensitive_prefix_and_substring_only() {
        with_humps(false, || {
            assert_eq!(fuzzy::score("PoOr", "PurchaseOrder"), None);
            assert_eq!(fuzzy::score("PoOr", "Poor"), Some(fuzzy::PREFIX_SCORE));
            assert_eq!(fuzzy::score("SoTa", "SomeTable"), None);
            assert_eq!(fuzzy::score("ST", "SomeTable"), None);
            assert_eq!(fuzzy::score("ST", "some_table"), None);
            assert_eq!(
                fuzzy::score("sometab", "SomeTable"),
                Some(fuzzy::PREFIX_SCORE)
            );
            assert_eq!(
                fuzzy::score("TABLE", "SomeTable"),
                Some(fuzzy::CONTAINS_SCORE)
            );
            assert_eq!(
                fuzzy::score("user", "CreatedByUser"),
                Some(fuzzy::CONTAINS_SCORE)
            );
            assert_eq!(fuzzy::score("", "Whatever"), Some(0));
        });
    }

    #[test]
    fn humps_on_keeps_camel_and_acronym_tiers() {
        with_humps(true, || {
            assert_eq!(
                fuzzy::score("PuOr", "PurchaseOrder"),
                Some(fuzzy::CAMEL_SCORE)
            );
            assert_eq!(fuzzy::score("ST", "SomeTable"), Some(fuzzy::CAMEL_SCORE));
            assert_eq!(
                fuzzy::score("user", "CreatedByUser"),
                Some(fuzzy::ACRONYM_SCORE)
            );
        });
    }

    #[test]
    fn contains_is_the_floor_for_symbols() {
        // `user` matches CreatedByUser (word start) and anything with "user".
        assert_eq!(
            fuzzy::score("user", "CreatedByUser"),
            Some(fuzzy::ACRONYM_SCORE)
        );
        assert_eq!(
            fuzzy::score("user", "TenantUserName"),
            Some(fuzzy::ACRONYM_SCORE)
        );
        assert_eq!(
            fuzzy::score("user", "superuser_audit"),
            Some(fuzzy::CONTAINS_SCORE)
        );
        assert_eq!(fuzzy::score("user", "UserName"), Some(fuzzy::PREFIX_SCORE));
        assert_eq!(fuzzy::score("user", "Account"), None);
    }

    #[test]
    fn interior_capitals_mean_camel_first() {
        // PuOr: each chunk begins a word of PurchaseOrder, so it is a camel
        // hit, well above the literal prefix match on Purple.
        let purchase = fuzzy::score("PuOr", "PurchaseOrder").expect("camel hit");
        let purple = fuzzy::score("Pur", "Purple").expect("prefix hit");
        assert_eq!(purchase, fuzzy::CAMEL_SCORE);
        assert_eq!(purple, fuzzy::PREFIX_SCORE);
        assert!(purchase > purple);
    }

    /// Every chunk must begin a word: `So` does not begin `Same` and `Nw`
    /// does not begin `Networks`, so neither is a camel hit (feedback
    /// ifb_2ff4); `PoOr` then falls back to its literal prefix on `Poor`.
    #[test]
    fn a_chunk_that_begins_no_word_is_not_a_camel_match() {
        assert_eq!(fuzzy::score("SoTa", "SomeTable"), Some(fuzzy::CAMEL_SCORE));
        assert_eq!(fuzzy::score("SoTa", "SameTable"), None);
        assert_eq!(
            fuzzy::score("GeNe", "GeoNetworks"),
            Some(fuzzy::CAMEL_SCORE)
        );
        assert_eq!(fuzzy::score("GeNw", "GeoNetworks"), None);
        assert_eq!(fuzzy::score("PoOr", "PurchaseOrder"), None);
        assert_eq!(fuzzy::score("PoOr", "Poor"), Some(fuzzy::PREFIX_SCORE));
    }

    /// A camel hit outranks a case-insensitive prefix: `GEONe` lands on every
    /// word of `GeoEngineOrderNetwork` but is only a prefix of `GeoNetworks`.
    #[test]
    fn camel_hit_outranks_case_insensitive_prefix() {
        let camel = fuzzy::score("GEONe", "GeoEngineOrderNetwork").unwrap();
        let prefix = fuzzy::score("GEONe", "GeoNetworks").unwrap();
        assert_eq!(camel, fuzzy::CAMEL_SCORE);
        assert_eq!(prefix, fuzzy::PREFIX_SCORE);
    }

    #[test]
    fn bare_initials_match_snake_and_pascal() {
        assert_eq!(fuzzy::score("ST", "SomeTable"), Some(fuzzy::CAMEL_SCORE));
        // Typed capitals land on snake_case word starts too.
        assert_eq!(fuzzy::score("ST", "some_table"), Some(fuzzy::CAMEL_SCORE));
    }

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(fuzzy::score("", "Whatever"), Some(0));
    }
}
