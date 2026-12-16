use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricStatus {
    Available,
    Incomplete,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricValue<T> {
    pub status: MetricStatus,
    pub value: Option<T>,
    pub reason: Option<String>,
}

impl<T> MetricValue<T> {
    pub fn available(value: T) -> Self {
        Self {
            status: MetricStatus::Available,
            value: Some(value),
            reason: None,
        }
    }

    pub fn incomplete(value: T, reason: impl Into<String>) -> Self {
        Self {
            status: MetricStatus::Incomplete,
            value: Some(value),
            reason: Some(reason.into()),
        }
    }

    pub fn not_applicable(reason: impl Into<String>) -> Self {
        Self {
            status: MetricStatus::NotApplicable,
            value: None,
            reason: Some(reason.into()),
        }
    }

    pub fn is_not_applicable(&self) -> bool {
        self.status == MetricStatus::NotApplicable
    }

    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> MetricValue<U> {
        MetricValue {
            status: self.status,
            value: self.value.map(map),
            reason: self.reason,
        }
    }
}
