pub(crate) use crate::hashing::sha256_parts as sha256;

#[cfg(test)]
mod tests {
    /// Pinned before the hand-rolled SHA-256 was replaced by `sha2`.
    #[test]
    fn history_digest_matches_value_pinned_before_the_sha2_switch() {
        assert_eq!(
            super::sha256(&[b"sqlly-lance-history-value-v1", b"Int32", &[1, 2, 3]]),
            "690ea01f5e0cc43e99a8d53988bc4d59d2426120fca829b535c6f38cf0aaf17b"
        );
    }
}
