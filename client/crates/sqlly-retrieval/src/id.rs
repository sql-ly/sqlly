use serde::{Deserialize, Serialize};
use std::fmt;

use crate::error::RetrievalError;

macro_rules! stable_id {
    ($name:ident) => {
        #[derive(
            Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn validate(&self, field: &'static str) -> Result<(), RetrievalError> {
                if self.0.trim().is_empty() {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "{field} must not be empty"
                    )));
                }
                Ok(())
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self::new(value)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self::new(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

stable_id!(CheckId);
stable_id!(ConnectionId);
stable_id!(DatasetId);
stable_id!(EmbeddingSpaceId);
stable_id!(EvaluationRunId);
stable_id!(ExperimentId);
stable_id!(ModelId);
stable_id!(ProjectId);
stable_id!(QueryId);
stable_id!(RecordId);
stable_id!(RunId);
stable_id!(SuiteId);
stable_id!(TraceId);
