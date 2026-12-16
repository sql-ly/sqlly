use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, RetrievalError};
use crate::id::{CheckId, RunId};

pub const DIAGNOSTIC_EVIDENCE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Verified,
    Suspected,
    NotAvailable,
    NotRun,
}

impl EvidenceStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Suspected => "suspected",
            Self::NotAvailable => "not available",
            Self::NotRun => "not run",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    Engine,
    Measured,
    Counterfactual,
    Inferred,
    FixtureDeclared,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceUnavailable {
    MissingCapability { capability: String },
    CheckFailed { message: String },
    PermissionDenied { permission: String },
    Unknown { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticEvidence {
    pub schema_version: u32,
    pub run_id: RunId,
    pub check_id: CheckId,
    pub status: EvidenceStatus,
    pub actual: Option<Value>,
    pub expected: Option<Value>,
    pub source: Option<EvidenceSource>,
    pub scope: BTreeMap<String, Value>,
    pub caveat: Option<String>,
    pub unavailable: Option<EvidenceUnavailable>,
}

impl DiagnosticEvidence {
    pub fn verified(
        run_id: RunId,
        check_id: CheckId,
        source: EvidenceSource,
        actual: Value,
    ) -> Self {
        Self::base(run_id, check_id, EvidenceStatus::Verified, Some(source)).with_actual(actual)
    }

    pub fn suspected(
        run_id: RunId,
        check_id: CheckId,
        source: EvidenceSource,
        caveat: impl Into<String>,
    ) -> Self {
        Self::base(run_id, check_id, EvidenceStatus::Suspected, Some(source)).with_caveat(caveat)
    }

    pub fn not_available(
        run_id: RunId,
        check_id: CheckId,
        source: EvidenceSource,
        reason: EvidenceUnavailable,
    ) -> Self {
        let mut evidence = Self::base(run_id, check_id, EvidenceStatus::NotAvailable, Some(source));
        evidence.unavailable = Some(reason);
        evidence
    }

    pub fn check_failed(run_id: RunId, check_id: CheckId, message: impl Into<String>) -> Self {
        Self::not_available(
            run_id,
            check_id,
            EvidenceSource::Engine,
            EvidenceUnavailable::CheckFailed {
                message: message.into(),
            },
        )
    }

    pub fn not_run(run_id: RunId, check_id: CheckId) -> Self {
        Self::base(run_id, check_id, EvidenceStatus::NotRun, None)
    }

    fn base(
        run_id: RunId,
        check_id: CheckId,
        status: EvidenceStatus,
        source: Option<EvidenceSource>,
    ) -> Self {
        Self {
            schema_version: DIAGNOSTIC_EVIDENCE_SCHEMA_VERSION,
            run_id,
            check_id,
            status,
            actual: None,
            expected: None,
            source,
            scope: BTreeMap::new(),
            caveat: None,
            unavailable: None,
        }
    }

    pub fn with_actual(mut self, actual: Value) -> Self {
        self.actual = Some(actual);
        self
    }

    pub fn with_expected(mut self, expected: Value) -> Self {
        self.expected = Some(expected);
        self
    }

    pub fn with_caveat(mut self, caveat: impl Into<String>) -> Self {
        self.caveat = Some(caveat.into());
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.schema_version != DIAGNOSTIC_EVIDENCE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "diagnostic evidence",
                expected: DIAGNOSTIC_EVIDENCE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.run_id.validate("diagnostic run ID")?;
        self.check_id.validate("diagnostic check ID")?;
        match self.status {
            EvidenceStatus::Verified | EvidenceStatus::Suspected if self.source.is_none() => {
                return Err(RetrievalError::InvalidDomain(
                    "verified or suspected evidence requires a source".into(),
                ));
            }
            EvidenceStatus::NotAvailable if self.unavailable.is_none() => {
                return Err(RetrievalError::InvalidDomain(
                    "not available evidence requires a reason".into(),
                ));
            }
            EvidenceStatus::NotRun if self.source.is_some() || self.unavailable.is_some() => {
                return Err(RetrievalError::InvalidDomain(
                    "not run evidence cannot claim a source or failure".into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmState {
    Cold,
    Warm,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Exact,
    Approximate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineProvenance {
    pub engine_name: String,
    pub engine_version: String,
    pub adapter_name: String,
    pub adapter_version: String,
    pub execution: ExecutionMode,
    pub warm_state: WarmState,
    pub sample_count: Option<u32>,
    pub captured_at: Option<DateTime<Utc>>,
    pub environment: BTreeMap<String, String>,
}

impl EngineProvenance {
    pub fn new(
        engine_name: impl Into<String>,
        engine_version: impl Into<String>,
        adapter_name: impl Into<String>,
        adapter_version: impl Into<String>,
        execution: ExecutionMode,
    ) -> Self {
        Self {
            engine_name: engine_name.into(),
            engine_version: engine_version.into(),
            adapter_name: adapter_name.into(),
            adapter_version: adapter_version.into(),
            execution,
            warm_state: WarmState::Unknown,
            sample_count: None,
            captured_at: None,
            environment: BTreeMap::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("engine name", &self.engine_name),
            ("engine version", &self.engine_version),
            ("adapter name", &self.adapter_name),
            ("adapter version", &self.adapter_version),
        ] {
            if value.trim().is_empty() {
                return Err(RetrievalError::InvalidDomain(format!(
                    "{field} must not be empty"
                )));
            }
        }
        if self.sample_count == Some(0) {
            return Err(RetrievalError::InvalidDomain(
                "sample count must be greater than zero when present".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunProvenance {
    Engine(EngineProvenance),
    Counterfactual(EngineProvenance),
    FixtureDeclared { fixture_id: String },
}

impl RunProvenance {
    pub fn source(&self) -> EvidenceSource {
        match self {
            Self::Engine(_) => EvidenceSource::Engine,
            Self::Counterfactual(_) => EvidenceSource::Counterfactual,
            Self::FixtureDeclared { .. } => EvidenceSource::FixtureDeclared,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Engine(provenance) | Self::Counterfactual(provenance) => provenance.validate(),
            Self::FixtureDeclared { fixture_id } if fixture_id.trim().is_empty() => Err(
                RetrievalError::InvalidDomain("fixture provenance requires a fixture ID".into()),
            ),
            Self::FixtureDeclared { .. } => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencySource {
    Measured,
    FixtureDeclared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyMeasurement {
    pub nanos: u64,
    pub source: LatencySource,
}

impl LatencyMeasurement {
    pub fn measured(nanos: u64) -> Self {
        Self {
            nanos,
            source: LatencySource::Measured,
        }
    }

    pub fn fixture_declared(nanos: u64) -> Self {
        Self {
            nanos,
            source: LatencySource::FixtureDeclared,
        }
    }
}
