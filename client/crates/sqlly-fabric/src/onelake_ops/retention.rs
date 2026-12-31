//! How long old data stays: a mirror's retention setting, each table's own
//! Delta settings, and how far back a time travel query can count on.
//!
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/articles/item-management/definitions/mirrored-database-definition>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/overview>
//! - <https://learn.microsoft.com/en-us/fabric/data-engineering/lakehouse-table-maintenance>

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use serde_json::Value;

use super::mirror_limits::MirrorSource;
use crate::definition::DecodedDefinition;
use crate::rest::{ApiError, json_str, non_empty};
use crate::table_health::{LakehouseHealth, LastOp, TableHealth};

pub const DOCS_MIRROR_RETENTION: &str =
    "https://learn.microsoft.com/en-us/fabric/mirroring/overview";

/// Delta's own defaults when a table sets nothing.
pub const DELTA_DEFAULT_FILE_HOURS: u64 = 7 * 24;
pub const DELTA_DEFAULT_LOG_HOURS: u64 = 30 * 24;

/// What a mirror's definition says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MirrorSettings {
    /// The service's word for the source.
    pub source_type: String,
    /// `None` when the definition does not set it. Which default applies
    /// then depends on how and when the mirror was made: 1 day for one made
    /// in the portal since mid-June 2025, 7 days for older ones and for ones
    /// made through the API.
    pub retention_days: Option<u32>,
    pub change_data_feed: Option<bool>,
    pub default_schema: Option<String>,
    /// Tables chosen one by one; `None` when every table is mirrored.
    pub chosen_tables: Option<usize>,
}

impl MirrorSettings {
    pub fn source(&self) -> Option<MirrorSource> {
        MirrorSource::from_definition_type(&self.source_type)
    }

    /// The days that are certain. An unset retention may be as short as one
    /// day.
    pub fn certain_days(&self) -> u32 {
        self.retention_days.unwrap_or(1)
    }
}

pub fn parse_mirror_settings(def: &DecodedDefinition) -> Result<MirrorSettings, ApiError> {
    let text = def
        .parts
        .iter()
        .find(|p| p.path.eq_ignore_ascii_case("mirroring.json"))
        .and_then(|p| p.text.as_deref())
        .ok_or_else(|| {
            ApiError::InvalidResponse("the mirror's definition has no mirroring.json".into())
        })?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{FEFF}'))
        .map_err(|e| ApiError::InvalidResponse(format!("mirroring.json is not JSON: {e}")))?;
    let target = v
        .pointer("/properties/target/typeProperties")
        .cloned()
        .unwrap_or_default();
    Ok(MirrorSettings {
        source_type: v
            .pointer("/properties/source/type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        retention_days: target
            .get("retentionInDays")
            .and_then(|d| d.as_u64().or_else(|| d.as_str()?.trim().parse().ok()))
            .and_then(|d| u32::try_from(d).ok()),
        change_data_feed: target
            .get("enableDeltaChangeDataFeed")
            .and_then(Value::as_bool),
        default_schema: non_empty(json_str(&target, "defaultSchema")),
        chosen_tables: v
            .pointer("/properties/mountedTables")
            .and_then(Value::as_array)
            .map(Vec::len),
    })
}

/// Hours in a Delta interval such as `interval 7 days`, `168 hours` or
/// `INTERVAL 1 WEEK`. Several parts add up. `None` when any part is not
/// understood, so a wrong number is never shown.
pub fn parse_interval_hours(s: &str) -> Option<u64> {
    let lower = s.trim().to_ascii_lowercase();
    let body = lower.strip_prefix("interval").unwrap_or(&lower);
    let parts: Vec<&str> = body.split_whitespace().collect();
    if parts.is_empty() || !parts.len().is_multiple_of(2) {
        return None;
    }
    let mut seconds = 0u64;
    for pair in parts.chunks(2) {
        let count: u64 = pair[0].trim_matches('\'').parse().ok()?;
        let unit = match pair[1].trim_matches('\'').trim_end_matches('s') {
            "second" => 1,
            "minute" => 60,
            "hour" => 3_600,
            "day" => 86_400,
            "week" => 7 * 86_400,
            _ => return None,
        };
        seconds = seconds.checked_add(count.checked_mul(unit)?)?;
    }
    Some(seconds / 3_600)
}

/// A Delta duration setting of one table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum DurationSetting {
    /// Set on the table.
    Set { hours: u64 },
    /// Not set; Delta's default applies.
    Default { hours: u64 },
    /// Set to something this version cannot read.
    Unreadable(String),
    /// The table's log could not be read.
    Unknown,
}

impl DurationSetting {
    pub fn hours(&self) -> Option<u64> {
        match self {
            Self::Set { hours } | Self::Default { hours } => Some(*hours),
            Self::Unreadable(_) | Self::Unknown => None,
        }
    }

    fn of(table: &TableHealth, key: &str, default_hours: u64) -> Self {
        let Some(meta) = table.log.as_ref().ok().and_then(|l| l.metadata.as_ref()) else {
            return Self::Unknown;
        };
        match meta.property(key) {
            None => Self::Default {
                hours: default_hours,
            },
            Some(raw) => parse_interval_hours(raw).map_or_else(
                || Self::Unreadable(raw.to_string()),
                |hours| Self::Set { hours },
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableRetention {
    pub table: String,
    /// `delta.deletedFileRetentionDuration`: how long VACUUM keeps files no
    /// version uses any more.
    pub old_files: DurationSetting,
    /// `delta.logRetentionDuration`: how long the version history is kept.
    pub history: DurationSetting,
    pub oldest_version: Option<u64>,
    pub last_vacuum: Option<DateTime<Utc>>,
    /// Queries back to here are safe with these settings. Older ones may
    /// work until the next VACUUM and fail after it. `None` when a setting
    /// is unknown.
    pub safe_since: Option<DateTime<Utc>>,
}

pub fn table_retention(
    health: &LakehouseHealth,
    mirror: Option<&MirrorSettings>,
) -> Vec<TableRetention> {
    health
        .tables
        .iter()
        .map(|t| {
            let old_files = DurationSetting::of(
                t,
                "delta.deletedFileRetentionDuration",
                DELTA_DEFAULT_FILE_HOURS,
            );
            let history =
                DurationSetting::of(t, "delta.logRetentionDuration", DELTA_DEFAULT_LOG_HOURS);
            // Fabric vacuums mirrored tables itself, by the mirror's setting.
            let mirror_hours = mirror.map(|m| u64::from(m.certain_days()) * 24);
            let safe_hours = match (old_files.hours(), history.hours()) {
                (Some(f), Some(h)) => Some(f.min(h).min(mirror_hours.unwrap_or(u64::MAX))),
                _ => None,
            };
            TableRetention {
                table: t.table.display(),
                oldest_version: t.log.as_ref().ok().and_then(|l| l.oldest_retained_version),
                last_vacuum: match &t.last_vacuum {
                    LastOp::Found { at, .. } => *at,
                    _ => None,
                },
                safe_since: safe_hours
                    .and_then(|h| i64::try_from(h).ok())
                    .and_then(TimeDelta::try_hours)
                    .and_then(|d| health.read_at.checked_sub_signed(d)),
                old_files,
                history,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{RawDefinition, RawPart, decode_definition};
    use crate::delta_log::LogLimits;
    use crate::model::{FactSource, ResourceKey};
    use crate::test_support::run;
    use base64::Engine as _;

    fn settings(json: &str) -> Result<MirrorSettings, ApiError> {
        let raw = RawDefinition {
            format: None,
            parts: vec![RawPart {
                path: "mirroring.json".into(),
                payload: base64::engine::general_purpose::STANDARD.encode(json),
                payload_type: "InlineBase64".into(),
            }],
        };
        parse_mirror_settings(&decode_definition(&raw, 1 << 20))
    }

    #[test]
    fn an_unset_retention_is_reported_as_unset_and_counted_as_one_day() {
        let s = settings(r#"{"properties":{"source":{"type":"MSSQL"},"target":{"type":"MountedRelationalDatabase","typeProperties":{"defaultSchema":"dbo","format":"Delta"}}}}"#).unwrap();
        assert_eq!(s.retention_days, None);
        assert_eq!(s.certain_days(), 1);
        assert_eq!(s.source(), Some(MirrorSource::SqlServerOlder));
        assert_eq!(s.chosen_tables, None);
        let s = settings(r#"{"properties":{"source":{"type":"Snowflake"},"target":{"typeProperties":{"retentionInDays":14}},"mountedTables":[{},{}]}}"#).unwrap();
        assert_eq!(s.certain_days(), 14);
        assert_eq!(s.source(), None);
        assert_eq!(s.chosen_tables, Some(2));
        assert!(settings("nope").is_err());
        assert!(parse_mirror_settings(&DecodedDefinition::default()).is_err());
    }

    #[test]
    fn intervals_are_read_or_refused_never_guessed() {
        for (text, hours) in [
            ("interval 7 days", 168),
            ("INTERVAL 1 WEEK", 168),
            ("168 hours", 168),
            ("interval 1 day 12 hours", 36),
            ("interval '30' day", 720),
        ] {
            assert_eq!(parse_interval_hours(text), Some(hours), "{text}");
        }
        for bad in ["", "interval", "7", "interval 1 month", "interval x days"] {
            assert_eq!(parse_interval_hours(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_mirror_s_one_day_beats_a_table_s_seven() {
        let now = Utc::now();
        let (key, store): (ResourceKey, _) =
            crate::sample::sample_lakehouse_stores(now).swap_remove(0);
        let health = run(crate::table_health::read_lakehouse(
            &store,
            key,
            &LogLimits::default(),
            2,
            now,
            FactSource::SampleData,
            |_, _| {},
        ))
        .unwrap();
        let plain = table_retention(&health, None);
        assert!(!plain.is_empty());
        let mirror = settings(r#"{"properties":{}}"#).unwrap();
        for (p, m) in plain.iter().zip(table_retention(&health, Some(&mirror))) {
            if let Some(safe) = m.safe_since {
                assert_eq!(safe, now - TimeDelta::hours(24));
                assert!(p.safe_since.unwrap() <= safe);
            }
        }
    }
}
