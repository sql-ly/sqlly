use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::cost::ExternalUsage;
use crate::error::{Result, RetrievalError};
use crate::evaluation::ExecutionStatus;
use crate::evidence::{DiagnosticEvidence, LatencyMeasurement, RunProvenance};
use crate::id::{QueryId, RecordId, RunId};
use crate::model::{ResolvedDataset, SearchConfig};

pub const SEARCH_RUN_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchHit {
    pub record_id: RecordId,
    pub score: Option<f64>,
}

impl SearchHit {
    pub fn new(record_id: RecordId, score: Option<f64>) -> Self {
        Self { record_id, score }
    }

    pub fn unranked_score(record_id: RecordId) -> Self {
        Self::new(record_id, None)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFailure {
    pub message: String,
    pub engine_code: Option<String>,
}

impl RunFailure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            engine_code: None,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.message.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "run failure message must not be empty".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutcome {
    Succeeded {
        hits: Vec<SearchHit>,
    },
    Failed {
        failure: RunFailure,
    },
    Cancelled {
        failure: RunFailure,
    },
    Partial {
        hits: Vec<SearchHit>,
        failure: RunFailure,
    },
}

impl SearchOutcome {
    pub fn succeeded(hits: Vec<SearchHit>) -> Self {
        Self::Succeeded { hits }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            failure: RunFailure::new(message),
        }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::Cancelled {
            failure: RunFailure::new(message),
        }
    }

    pub fn partial(hits: Vec<SearchHit>, message: impl Into<String>) -> Self {
        Self::Partial {
            hits,
            failure: RunFailure::new(message),
        }
    }

    pub fn observed_hits(&self) -> &[SearchHit] {
        match self {
            Self::Succeeded { hits } | Self::Partial { hits, .. } => hits,
            Self::Failed { .. } | Self::Cancelled { .. } => &[],
        }
    }

    pub fn successful_hits(&self) -> Option<&[SearchHit]> {
        match self {
            Self::Succeeded { hits } => Some(hits),
            _ => None,
        }
    }

    pub fn status(&self) -> ExecutionStatus {
        match self {
            Self::Succeeded { .. } => ExecutionStatus::Succeeded,
            Self::Failed { .. } => ExecutionStatus::Failed,
            Self::Cancelled { .. } => ExecutionStatus::Cancelled,
            Self::Partial { .. } => ExecutionStatus::Partial,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRun {
    schema_version: u32,
    run_id: RunId,
    query_id: QueryId,
    config: SearchConfig,
    resolved_dataset: ResolvedDataset,
    input_fingerprint: String,
    provenance: RunProvenance,
    timing: Option<LatencyMeasurement>,
    outcome: SearchOutcome,
    diagnostics: Vec<DiagnosticEvidence>,
    /// External provider usage observed during the run: `None` when it was
    /// not recorded (fixture or older runs), empty when no external call ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_usage: Option<Vec<ExternalUsage>>,
}

impl SearchRun {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: RunId,
        query_id: QueryId,
        config: SearchConfig,
        resolved_dataset: ResolvedDataset,
        provenance: RunProvenance,
        timing: Option<LatencyMeasurement>,
        outcome: SearchOutcome,
        diagnostics: Vec<DiagnosticEvidence>,
    ) -> Result<Self> {
        let input_fingerprint = config.input.fingerprint()?;
        let run = Self {
            schema_version: SEARCH_RUN_SCHEMA_VERSION,
            run_id,
            query_id,
            config,
            resolved_dataset,
            input_fingerprint,
            provenance,
            timing,
            outcome,
            diagnostics,
            external_usage: None,
        };
        run.validate_contents()?;
        Ok(run)
    }

    /// Record the external usage observed while executing this run.
    pub fn with_external_usage(mut self, usage: Vec<ExternalUsage>) -> Result<Self> {
        self.external_usage = Some(usage);
        self.validate()?;
        Ok(self)
    }

    pub fn external_usage(&self) -> Option<&[ExternalUsage]> {
        self.external_usage.as_deref()
    }

    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    pub fn query_id(&self) -> &QueryId {
        &self.query_id
    }

    pub fn config(&self) -> &SearchConfig {
        &self.config
    }

    pub fn resolved_dataset(&self) -> &ResolvedDataset {
        &self.resolved_dataset
    }

    pub fn input_fingerprint(&self) -> &str {
        &self.input_fingerprint
    }

    pub fn provenance(&self) -> &RunProvenance {
        &self.provenance
    }

    pub fn timing(&self) -> Option<LatencyMeasurement> {
        self.timing
    }

    pub fn outcome(&self) -> &SearchOutcome {
        &self.outcome
    }

    pub fn diagnostics(&self) -> &[DiagnosticEvidence] {
        &self.diagnostics
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_contents()?;
        if self.input_fingerprint != self.config.input.fingerprint()? {
            return Err(RetrievalError::InvalidDomain(
                "search run input fingerprint does not match its frozen input".into(),
            ));
        }
        Ok(())
    }

    fn validate_contents(&self) -> Result<()> {
        if self.schema_version != SEARCH_RUN_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "search run",
                expected: SEARCH_RUN_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.run_id.validate("run ID")?;
        self.query_id.validate("run query ID")?;
        self.config.validate_resolved(&self.resolved_dataset)?;
        self.provenance.validate()?;
        validate_hits(self.outcome.observed_hits(), self.config.top_k)?;
        match &self.outcome {
            SearchOutcome::Failed { failure } | SearchOutcome::Cancelled { failure } => {
                failure.validate()?;
            }
            SearchOutcome::Partial { failure, .. } => failure.validate()?,
            SearchOutcome::Succeeded { .. } => {}
        }
        for usage in self.external_usage.iter().flatten() {
            usage.validate()?;
        }
        for diagnostic in &self.diagnostics {
            diagnostic.validate()?;
            if diagnostic.run_id != self.run_id {
                return Err(RetrievalError::InvalidDomain(
                    "diagnostic evidence run ID differs from its search run".into(),
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_hits(hits: &[SearchHit], top_k: usize) -> Result<()> {
    if hits.len() > top_k {
        return Err(RetrievalError::InvalidDomain(format!(
            "run returned {} hits with top K {}",
            hits.len(),
            top_k
        )));
    }
    let mut seen = HashSet::with_capacity(hits.len());
    for hit in hits {
        hit.record_id.validate("search hit record ID")?;
        if !seen.insert(&hit.record_id) {
            return Err(RetrievalError::DuplicateRecord(hit.record_id.clone()));
        }
        if hit.score.is_some_and(|score| !score.is_finite()) {
            return Err(RetrievalError::InvalidDomain(format!(
                "search hit `{}` has a non-finite score",
                hit.record_id
            )));
        }
    }
    Ok(())
}
