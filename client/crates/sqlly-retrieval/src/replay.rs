use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cost::CostRates;
use crate::error::{Result, RetrievalError};
use crate::evaluation::{
    EvaluationRun, EvaluationSuite, evaluate_suite_with_costs_validated, validate_run_map,
};
use crate::id::QueryId;
use crate::run::SearchRun;

pub const REPLAY_BUNDLE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayBundle {
    pub schema_version: u32,
    pub suite: EvaluationSuite,
    pub candidate_runs: BTreeMap<QueryId, SearchRun>,
    pub baseline_runs: BTreeMap<QueryId, SearchRun>,
}

impl ReplayBundle {
    pub fn new(
        suite: EvaluationSuite,
        candidate_runs: BTreeMap<QueryId, SearchRun>,
        baseline_runs: BTreeMap<QueryId, SearchRun>,
    ) -> Result<Self> {
        let bundle = Self {
            schema_version: REPLAY_BUNDLE_SCHEMA_VERSION,
            suite,
            candidate_runs,
            baseline_runs,
        };
        bundle.validate()?;
        Ok(bundle)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != REPLAY_BUNDLE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "replay bundle",
                expected: REPLAY_BUNDLE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.suite.validate()?;
        validate_run_map(&self.suite, &self.candidate_runs)?;
        validate_run_map(&self.suite, &self.baseline_runs)?;
        Ok(())
    }

    pub fn replay(&self) -> Result<EvaluationRun> {
        self.validate()?;
        evaluate_suite_with_costs_validated(
            &self.suite,
            &self.candidate_runs,
            &self.baseline_runs,
            &CostRates::default(),
        )
    }

    pub fn verify(&self, expected: &EvaluationRun) -> Result<bool> {
        expected.validate()?;
        let actual = self.replay()?;
        Ok(&actual == expected)
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let bundle: Self = serde_json::from_str(json)?;
        bundle.validate()?;
        Ok(bundle)
    }
}
