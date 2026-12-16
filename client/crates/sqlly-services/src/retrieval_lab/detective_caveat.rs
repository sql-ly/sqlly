//! The fixed limitation each detective check can attach to its evidence.
//! Evidence stores the English sentence (JSON, CLI and saved reports keep
//! reading it); [`DetectiveCaveat::from_english`] turns a stored sentence
//! back into its kind so a UI can word it in its own language.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetectiveCaveat {
    TargetMissingAtVersion,
    StableIdUnmapped,
    StableIdAmbiguous,
    TargetTextEmpty,
    TargetVectorInvalid,
    FilterRejectsTarget,
    ExactRankBeyondCutoff,
    UnfilteredContainsTarget,
    NoExactRank,
    DedupMovesInsideCutoff,
    DedupDropsCopies,
    FilterPlacementChangesOutcome,
    IndexCoverageGap,
    NoVectorIndex,
    AnnMiss,
    AnnRanAsExact,
    AnnReexecutionReturnsTarget,
    OutsideExactTopK,
    RerankerDemotion,
    RerankerKeptTarget,
    RerankerNotTheBlocker,
}

impl DetectiveCaveat {
    pub const ALL: [Self; 21] = [
        Self::TargetMissingAtVersion,
        Self::StableIdUnmapped,
        Self::StableIdAmbiguous,
        Self::TargetTextEmpty,
        Self::TargetVectorInvalid,
        Self::FilterRejectsTarget,
        Self::ExactRankBeyondCutoff,
        Self::UnfilteredContainsTarget,
        Self::NoExactRank,
        Self::DedupMovesInsideCutoff,
        Self::DedupDropsCopies,
        Self::FilterPlacementChangesOutcome,
        Self::IndexCoverageGap,
        Self::NoVectorIndex,
        Self::AnnMiss,
        Self::AnnRanAsExact,
        Self::AnnReexecutionReturnsTarget,
        Self::OutsideExactTopK,
        Self::RerankerDemotion,
        Self::RerankerKeptTarget,
        Self::RerankerNotTheBlocker,
    ];

    /// The sentence stored in the evidence's `caveat`.
    pub fn english(self) -> &'static str {
        match self {
            Self::TargetMissingAtVersion => {
                "no row with the requested stable ID exists at the frozen dataset version"
            }
            Self::StableIdUnmapped => {
                "the requested stable ID does not map to a row at this version"
            }
            Self::StableIdAmbiguous => {
                "the stable-ID mapping is ambiguous because duplicate IDs exist"
            }
            Self::TargetTextEmpty => "at least one matching target row has null or empty text",
            Self::TargetVectorInvalid => {
                "the target vector is null, has the wrong dimensions, or contains a non-finite component"
            }
            Self::FilterRejectsTarget => {
                "at least one original metadata filter rejects a matching target row"
            }
            Self::ExactRankBeyondCutoff => {
                "the target's exact rank exceeds the original cutoff; this is a cutoff observation, not an embedding explanation"
            }
            Self::UnfilteredContainsTarget => {
                "the unfiltered exact counterfactual contains the target but the original results do not; inspect filter, ANN, and reranker evidence"
            }
            Self::NoExactRank => {
                "the target row exists but has no rank in the exhaustive exact search; inspect stable-ID and vector evidence"
            }
            Self::DedupMovesInsideCutoff => {
                "deduplicating stable IDs and exact text/vector pairs moves the target inside the original cutoff"
            }
            Self::DedupDropsCopies => {
                "deduplicating stable IDs and exact text/vector pairs drops copies ranked ahead of the target; the deduplicated ranking is counterfactual"
            }
            Self::FilterPlacementChangesOutcome => {
                "moving the same metadata expression between prefilter and postfilter changes the counterfactual outcome"
            }
            Self::IndexCoverageGap => {
                "index metadata reports unindexed rows or a dataset-version mismatch; internal candidate evidence is still unavailable"
            }
            Self::NoVectorIndex => {
                "no vector index is declared; this does not expose internal ANN candidates or prove why the original run omitted a row"
            }
            Self::AnnMiss => {
                "ANN miss: exact search ranks the target inside top K, but the same ANN request does not return it; try more probes, a refine factor, or exact search"
            }
            Self::AnnRanAsExact => {
                "the approximate request ran as an exact scan (no usable vector index), so ANN cannot be the blocker"
            }
            Self::AnnReexecutionReturnsTarget => {
                "the re-executed ANN request returns the target; the original run may have used different index state or settings"
            }
            Self::OutsideExactTopK => {
                "the target is outside the exact top K, so ANN is not what excludes it"
            }
            Self::RerankerDemotion => {
                "reranker demotion: retrieval without the reranker returns the target inside top K, but the reranked results do not contain it"
            }
            Self::RerankerKeptTarget => {
                "the reranker moved the target down but kept it in the results"
            }
            Self::RerankerNotTheBlocker => {
                "retrieval without the reranker does not return the target either, so the reranker is not what excludes it"
            }
        }
    }

    /// The kind whose [`english`](Self::english) sentence is `caveat`, or
    /// `None` for any other text (an engine or schema message).
    pub fn from_english(caveat: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.english() == caveat)
    }
}

#[cfg(test)]
mod tests {
    use super::DetectiveCaveat;

    #[test]
    fn every_sentence_maps_back_to_its_kind() {
        for kind in DetectiveCaveat::ALL {
            assert_eq!(DetectiveCaveat::from_english(kind.english()), Some(kind));
        }
        assert_eq!(
            DetectiveCaveat::from_english("vector column `v` is absent"),
            None
        );
    }
}
