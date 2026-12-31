//! Creating, changing and deleting one schedule of an item.
//!
//! Update Item Schedule replaces the whole configuration
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/core/job-scheduler/update-item-schedule>),
//! so an edit starts from the schedule exactly as Fabric returned it and
//! changes only what the user changed. Other schedules are never touched.

use chrono::{NaiveDateTime, NaiveTime, Weekday};
use serde_json::{Value, json};

use super::{SendError, not_sent};
use crate::model::ResourceKey;
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Method, Page, Sleeper, encode_path_segment,
    parse_page,
};
use crate::schedules::{
    ItemSchedule, MonthlyOccurrence, ScheduleConfig, parse_schedules_page, time_zone,
};
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

/// Schedules one item may have.
pub const MAX_SCHEDULES: usize = 20;
const MAX_INTERVAL_MINUTES: u32 = 5_270_400;
const MAX_TIMES: usize = 100;

/// A schedule with the JSON it was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSchedule {
    pub parsed: ItemSchedule,
    raw: Value,
}

impl StoredSchedule {
    /// Whether an update could drop the parameters its runs get. Fabric's
    /// reply left `executionData` out, which it does for schedules without
    /// parameters and may do for others; an update then cannot send it back.
    pub fn may_lose_parameters(&self) -> bool {
        self.raw.get("executionData").is_none()
    }

    /// A schedule that never came from Fabric, for the sample tenant.
    pub(super) fn from_sample(parsed: ItemSchedule) -> Self {
        let mut configuration = frequency_fields(&parsed.config).unwrap_or_else(|| json!({}));
        if let ScheduleConfig::Other { raw_type } = &parsed.config {
            configuration["type"] = json!(raw_type);
        }
        for (key, value) in [("startDateTime", parsed.start), ("endDateTime", parsed.end)] {
            if let Some(value) = value {
                configuration[key] = json!(local_time(value));
            }
        }
        if let Some(zone) = &parsed.time_zone {
            configuration["localTimeZoneId"] = json!(zone);
        }
        Self {
            raw: json!({
                "id": parsed.id,
                "enabled": parsed.enabled,
                "configuration": configuration,
                "executionData": null,
            }),
            parsed,
        }
    }
}

/// What the user sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleDraft {
    pub enabled: bool,
    pub config: ScheduleConfig,
    /// Local times in `time_zone`.
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    /// Windows time zone ID.
    pub time_zone: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleProblem {
    EndNotAfterStart,
    UnknownTimeZone,
    BadInterval,
    BadTimes,
    NoWeekdays,
    BadMonths,
    /// SQLLY does not know this kind of schedule and will not rewrite it.
    UnknownType,
    TooManySchedules,
}

impl ScheduleDraft {
    /// The draft an edit of `schedule` starts from; `None` when Fabric sent
    /// no window or time zone to keep.
    pub fn from_schedule(schedule: &ItemSchedule) -> Option<Self> {
        Some(Self {
            enabled: schedule.enabled,
            config: schedule.config.clone(),
            start: schedule.start?,
            end: schedule.end?,
            time_zone: schedule.time_zone.clone()?,
        })
    }

    pub fn check(&self) -> Result<(), ScheduleProblem> {
        if self.end <= self.start {
            return Err(ScheduleProblem::EndNotAfterStart);
        }
        if time_zone(&self.time_zone).is_none() {
            return Err(ScheduleProblem::UnknownTimeZone);
        }
        let check_times = |times: &[NaiveTime]| {
            if times.is_empty() || times.len() > MAX_TIMES {
                Err(ScheduleProblem::BadTimes)
            } else {
                Ok(())
            }
        };
        match &self.config {
            ScheduleConfig::Interval { minutes } => {
                if (1..=MAX_INTERVAL_MINUTES).contains(minutes) {
                    Ok(())
                } else {
                    Err(ScheduleProblem::BadInterval)
                }
            }
            ScheduleConfig::Daily { times } => check_times(times),
            ScheduleConfig::Weekly { weekdays, times } => {
                if weekdays.is_empty() {
                    return Err(ScheduleProblem::NoWeekdays);
                }
                check_times(times)
            }
            ScheduleConfig::Monthly {
                recurrence,
                occurrence,
                times,
            } => {
                let day_ok = match occurrence {
                    MonthlyOccurrence::DayOfMonth(day) => (1..=31).contains(day),
                    MonthlyOccurrence::OrdinalWeekday { week, .. } => (1..=5).contains(week),
                };
                if !(1..=12).contains(recurrence) || !day_ok {
                    return Err(ScheduleProblem::BadMonths);
                }
                check_times(times)
            }
            ScheduleConfig::Other { .. } => Err(ScheduleProblem::UnknownType),
        }
    }
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// The fields that say how often a schedule runs, by type.
fn frequency_fields(config: &ScheduleConfig) -> Option<Value> {
    let clock = |times: &[NaiveTime]| -> Vec<String> {
        times
            .iter()
            .map(|t| t.format("%H:%M").to_string())
            .collect()
    };
    Some(match config {
        ScheduleConfig::Interval { minutes } => json!({ "type": "Cron", "interval": minutes }),
        ScheduleConfig::Daily { times } => json!({ "type": "Daily", "times": clock(times) }),
        ScheduleConfig::Weekly { weekdays, times } => json!({
            "type": "Weekly",
            "weekdays": weekdays.iter().map(|d| weekday_name(*d)).collect::<Vec<_>>(),
            "times": clock(times),
        }),
        ScheduleConfig::Monthly {
            recurrence,
            occurrence,
            times,
        } => json!({
            "type": "Monthly",
            "recurrence": recurrence,
            "occurrence": match occurrence {
                MonthlyOccurrence::DayOfMonth(day) => {
                    json!({ "occurrenceType": "DayOfMonth", "dayOfMonth": day })
                }
                MonthlyOccurrence::OrdinalWeekday { week, weekday } => {
                    let index = ["First", "Second", "Third", "Fourth", "Fifth"]
                        .get((*week as usize).saturating_sub(1))?;
                    json!({
                        "occurrenceType": "OrdinalWeekday",
                        "weekIndex": index,
                        "weekday": weekday_name(*weekday),
                    })
                }
            },
            "times": clock(times),
        }),
        ScheduleConfig::Other { .. } => return None,
    })
}

const FREQUENCY_KEYS: [&str; 6] = [
    "type",
    "interval",
    "times",
    "weekdays",
    "recurrence",
    "occurrence",
];

fn local_time(at: NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// `configuration` with the draft's values; fields the draft does not
/// change, and fields SQLLY does not know, stay as they are.
fn configuration(
    base: Option<(&Value, &ItemSchedule)>,
    draft: &ScheduleDraft,
) -> Result<Value, ScheduleProblem> {
    let mut out = base
        .and_then(|(raw, _)| raw.get("configuration"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let was = base.map(|(_, parsed)| parsed);
    if was.is_none_or(|s| s.config != draft.config) {
        for key in FREQUENCY_KEYS {
            out.remove(key);
        }
        let Some(Value::Object(fields)) = frequency_fields(&draft.config) else {
            return Err(ScheduleProblem::UnknownType);
        };
        out.extend(fields);
    }
    if was.is_none_or(|s| s.start != Some(draft.start)) {
        out.insert("startDateTime".into(), json!(local_time(draft.start)));
    }
    if was.is_none_or(|s| s.end != Some(draft.end)) {
        out.insert("endDateTime".into(), json!(local_time(draft.end)));
    }
    if was.is_none_or(|s| s.time_zone.as_ref() != Some(&draft.time_zone)) {
        out.insert("localTimeZoneId".into(), json!(draft.time_zone));
    }
    Ok(Value::Object(out))
}

fn schedules_url(key: &ResourceKey, job_type: &str) -> String {
    format!(
        "{}/workspaces/{}/items/{}/jobs/{}/schedules",
        Plane::Fabric.base_url(),
        encode_path_segment(&key.workspace_id),
        encode_path_segment(&key.item_id),
        encode_path_segment(job_type)
    )
}

fn schedule_url(s: &ItemSchedule) -> String {
    format!(
        "{}/{}",
        schedules_url(&s.item, &s.job_type),
        encode_path_segment(&s.id)
    )
}

/// A new schedule. `existing` is how many the item has.
pub fn plan_create(
    key: &ResourceKey,
    item_name: &str,
    job_type: &str,
    existing: usize,
    draft: &ScheduleDraft,
) -> Result<WritePlan, ScheduleProblem> {
    if existing >= MAX_SCHEDULES {
        return Err(ScheduleProblem::TooManySchedules);
    }
    draft.check()?;
    let body = json!({
        "enabled": draft.enabled,
        "configuration": configuration(None, draft)?,
    });
    Ok(WritePlan {
        operation: "devops.schedule.create",
        plane: Plane::Fabric,
        method: Method::Post,
        url: schedules_url(key, job_type),
        body: Some(body.to_string()),
        target: item_name.to_string(),
        risk: WriteRisk::Medium,
    })
}

fn update_plan(
    schedule: &StoredSchedule,
    item_name: &str,
    enabled: bool,
    configuration: Value,
) -> WritePlan {
    let mut body = json!({ "enabled": enabled, "configuration": configuration });
    if let Some(data) = schedule.raw.get("executionData").filter(|d| !d.is_null()) {
        body["executionData"] = data.clone();
    }
    WritePlan {
        operation: "devops.schedule.update",
        plane: Plane::Fabric,
        method: Method::Patch,
        url: schedule_url(&schedule.parsed),
        body: Some(body.to_string()),
        target: item_name.to_string(),
        risk: if schedule.may_lose_parameters() {
            WriteRisk::High
        } else {
            WriteRisk::Medium
        },
    }
}

/// Changes a schedule. High risk when its run parameters could be lost.
pub fn plan_update(
    schedule: &StoredSchedule,
    item_name: &str,
    draft: &ScheduleDraft,
) -> Result<WritePlan, ScheduleProblem> {
    draft.check()?;
    let configuration = configuration(Some((&schedule.raw, &schedule.parsed)), draft)?;
    Ok(update_plan(
        schedule,
        item_name,
        draft.enabled,
        configuration,
    ))
}

/// Turns a schedule on or off and sends everything else back unchanged, so
/// it works for schedule types SQLLY does not know.
pub fn plan_set_enabled(schedule: &StoredSchedule, item_name: &str, enabled: bool) -> WritePlan {
    let configuration = schedule
        .raw
        .get("configuration")
        .cloned()
        .unwrap_or_default();
    update_plan(schedule, item_name, enabled, configuration)
}

pub fn plan_delete(schedule: &StoredSchedule, item_name: &str) -> WritePlan {
    WritePlan {
        operation: "devops.schedule.delete",
        plane: Plane::Fabric,
        method: Method::Delete,
        url: schedule_url(&schedule.parsed),
        body: None,
        target: item_name.to_string(),
        risk: WriteRisk::Medium,
    }
}

/// A page of List Item Schedules, keeping each entry's JSON.
pub fn parse_stored_page(
    body: &str,
    key: &ResourceKey,
    job_type: &str,
) -> Result<Page<StoredSchedule>, ApiError> {
    parse_page(body, |raw| {
        let one = json!({ "value": [raw] }).to_string();
        let parsed = parse_schedules_page(&one, key, job_type)?
            .items
            .pop()
            .ok_or_else(|| ApiError::InvalidResponse("empty schedule".into()))?;
        Ok(StoredSchedule {
            parsed,
            raw: raw.clone(),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_stored_schedules(
        &self,
        key: &ResourceKey,
        job_type: &str,
    ) -> Result<Listing<StoredSchedule>, ApiError> {
        let url = format!(
            "{}/jobs/{}/schedules",
            self.item_url(key),
            encode_path_segment(job_type)
        );
        self.list_paged(url, |body| parse_stored_page(body, key, job_type))
            .await
    }

    /// Sends a change to one schedule if it is still as `reviewed`.
    pub async fn send_schedule_change(
        &self,
        write: ConfirmedWrite,
        reviewed: &StoredSchedule,
    ) -> Result<(), SendError> {
        let now = self
            .list_stored_schedules(&reviewed.parsed.item, &reviewed.parsed.job_type)
            .await
            .map_err(not_sent)?;
        if !now.items.contains(reviewed) {
            return Err(SendError::ChangedSinceReview);
        }
        self.send_write(write).await?;
        Ok(())
    }

    /// Creates a schedule if the item still has `existing` of them, so a
    /// lost answer to an earlier try cannot lead to two.
    pub async fn send_new_schedule(
        &self,
        write: ConfirmedWrite,
        key: &ResourceKey,
        job_type: &str,
        existing: usize,
    ) -> Result<(), SendError> {
        let now = self
            .list_stored_schedules(key, job_type)
            .await
            .map_err(not_sent)?;
        if !now.complete || now.items.len() != existing {
            return Err(SendError::ChangedSinceReview);
        }
        self.send_write(write).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};
    use crate::write_plan::Confirmation;

    const LIST: &str = r#"{"value":[
      {"id":"s1","enabled":true,"createdDateTime":"2025-01-01T00:00:00",
       "configuration":{"type":"Weekly","weekdays":["Monday"],"times":["06:00"],
         "startDateTime":"2025-01-01T00:00:00Z","endDateTime":"2030-01-01T00:00:00",
         "localTimeZoneId":"Central Standard Time","future":7},
       "executionData":{"parameters":{"a":1}}},
      {"id":"s2","enabled":false,"configuration":{"type":"Moonphase","startDateTime":"2025-01-01T00:00:00"}}]}"#;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        }
    }

    fn stored() -> Vec<StoredSchedule> {
        parse_stored_page(LIST, &key(), "Pipeline").unwrap().items
    }

    fn body(plan: &WritePlan) -> Value {
        serde_json::from_str(plan.body.as_deref().unwrap()).unwrap()
    }

    fn time(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn an_edit_keeps_the_time_zone_and_everything_it_did_not_change() {
        let schedule = &stored()[0];
        let mut draft = ScheduleDraft::from_schedule(&schedule.parsed).unwrap();
        draft.config = ScheduleConfig::Weekly {
            weekdays: vec![Weekday::Mon, Weekday::Thu],
            times: vec![time(7, 30)],
        };
        let plan = plan_update(schedule, "Load", &draft).unwrap();
        assert!(plan.url.ends_with("/items/it/jobs/Pipeline/schedules/s1"));
        assert_eq!(
            body(&plan),
            json!({
                "enabled": true,
                "configuration": {
                    "type": "Weekly", "weekdays": ["Monday", "Thursday"], "times": ["07:30"],
                    "startDateTime": "2025-01-01T00:00:00Z", "endDateTime": "2030-01-01T00:00:00",
                    "localTimeZoneId": "Central Standard Time", "future": 7
                },
                "executionData": { "parameters": { "a": 1 } }
            })
        );
    }

    #[test]
    fn changing_the_kind_drops_the_old_kinds_fields() {
        let schedule = &stored()[0];
        let mut draft = ScheduleDraft::from_schedule(&schedule.parsed).unwrap();
        draft.config = ScheduleConfig::Interval { minutes: 15 };
        let configuration = body(&plan_update(schedule, "Load", &draft).unwrap());
        let configuration = &configuration["configuration"];
        assert_eq!(configuration["type"], "Cron");
        assert_eq!(configuration["interval"], 15);
        assert!(configuration.get("weekdays").is_none() && configuration.get("times").is_none());
    }

    #[test]
    fn an_unknown_kind_can_be_switched_on_but_not_rewritten() {
        let schedule = &stored()[1];
        assert_eq!(ScheduleDraft::from_schedule(&schedule.parsed), None);
        let plan = plan_set_enabled(schedule, "Load", true);
        assert_eq!(body(&plan)["configuration"]["type"], "Moonphase");
        assert_eq!(body(&plan)["enabled"], true);
    }

    #[test]
    fn a_draft_is_checked_against_fabrics_limits() {
        let good = ScheduleDraft::from_schedule(&stored()[0].parsed).unwrap();
        assert_eq!(good.check(), Ok(()));
        let with = |f: &dyn Fn(&mut ScheduleDraft)| {
            let mut d = good.clone();
            f(&mut d);
            d.check().err()
        };
        assert_eq!(
            with(&|d| d.end = d.start),
            Some(ScheduleProblem::EndNotAfterStart)
        );
        assert_eq!(
            with(&|d| d.time_zone = "Nowhere".into()),
            Some(ScheduleProblem::UnknownTimeZone)
        );
        assert_eq!(
            with(&|d| d.config = ScheduleConfig::Interval { minutes: 0 }),
            Some(ScheduleProblem::BadInterval)
        );
        assert_eq!(
            with(&|d| d.config = ScheduleConfig::Daily { times: vec![] }),
            Some(ScheduleProblem::BadTimes)
        );
        assert_eq!(
            plan_create(&key(), "Load", "Pipeline", MAX_SCHEDULES, &good).err(),
            Some(ScheduleProblem::TooManySchedules)
        );
    }

    #[test]
    fn a_change_that_could_drop_parameters_needs_the_name_typed() {
        let [kept, unknown] = &stored()[..] else {
            panic!("two schedules")
        };
        assert!(!kept.may_lose_parameters());
        assert!(!plan_set_enabled(kept, "Load", false).needs_typed_target());
        assert!(unknown.may_lose_parameters());
        assert!(plan_set_enabled(unknown, "Load", true).needs_typed_target());
        // Deleting a schedule loses its parameters by definition.
        assert!(!plan_delete(unknown, "Load").needs_typed_target());
    }

    #[test]
    fn a_failed_read_is_not_a_sent_schedule() {
        let t = FakeTransport::always(reply(503, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let schedule = &stored()[0];
        let write = plan_set_enabled(schedule, "Load", false)
            .confirm(&Confirmation::Accepted)
            .unwrap();
        let Err(SendError::Api(error)) = run(client.send_schedule_change(write, schedule)) else {
            panic!("the read failed")
        };
        assert!(!crate::devops::may_have_been_applied(&error), "{error:?}");
        assert!(t.requests().iter().all(|r| r.method == Method::Get));
    }

    #[test]
    fn a_schedule_somebody_else_changed_is_not_overwritten() {
        let t = FakeTransport::new(vec![reply(200, &LIST.replace("06:00", "08:00"))]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let schedule = &stored()[0];
        let write = plan_set_enabled(schedule, "Load", false)
            .confirm(&Confirmation::Accepted)
            .unwrap();
        assert_eq!(
            run(client.send_schedule_change(write, schedule)),
            Err(SendError::ChangedSinceReview)
        );
        assert_eq!(t.requests().len(), 1);
    }
}
