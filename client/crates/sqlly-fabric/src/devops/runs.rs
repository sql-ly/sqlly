//! Starting and stopping jobs, and the Spark sessions of a workspace.
//!
//! Run On Demand Item Job is not idempotent
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/core/job-scheduler/run-on-demand-item-job>):
//! it is sent once. When the answer is lost, the item's runs are read to see
//! whether a new one appeared; the job is never sent again.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{may_have_been_applied, not_sent};
use crate::jobs::{JobInstance, JobStatus};
use crate::model::{ItemType, ResourceKey};
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Method, Sleeper, encode_path_segment,
    json_str, non_empty, parse_page, parse_utc, required_str,
};
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

/// How often a lost start is looked up, and the wait before each look.
const LOOKUPS: usize = 4;
const LOOKUP_WAIT_SECS: u64 = 5;

/// The job a "Run now" starts for an item type, when it needs no further
/// input.
pub fn runnable_job_type(item_type: &ItemType) -> Option<&'static str> {
    match item_type {
        ItemType::DataPipeline => Some("Pipeline"),
        ItemType::Notebook => Some("RunNotebook"),
        ItemType::SparkJobDefinition => Some("sparkjob"),
        ItemType::Dataflow => Some("Execute"),
        ItemType::CopyJob => Some("CopyJob"),
        _ => None,
    }
}

/// One parameter of a run. `kind` is Fabric's type word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobParameter {
    pub name: String,
    pub value: String,
    pub kind: ParameterKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParameterKind {
    Text,
    Boolean,
    Integer,
    Number,
}

/// `0.5` or `-12.25`, but not `01.5`, which is more likely a code.
fn is_decimal(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    digits.split_once('.').is_some_and(|(whole, part)| {
        let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        all_digits(whole) && all_digits(part) && (whole == "0" || !whole.starts_with('0'))
    })
}

/// Reads one `name=value` per line. A value that is a whole number, a number
/// or true/false is sent as that type unless it is in double quotes.
pub fn parse_parameters(text: &str) -> Result<Vec<JobParameter>, String> {
    let mut out: Vec<JobParameter> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once('=').ok_or_else(|| line.to_string())?;
        let (name, value) = (name.trim(), value.trim());
        // Fabric compares parameter names without case.
        if name.is_empty() || out.iter().any(|p| p.name.eq_ignore_ascii_case(name)) {
            return Err(line.to_string());
        }
        let quoted = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .filter(|_| value.len() >= 2);
        let kind = if quoted.is_some() {
            ParameterKind::Text
        } else if value == "true" || value == "false" {
            ParameterKind::Boolean
        } else if value.parse::<i64>().is_ok_and(|n| n.to_string() == value) {
            ParameterKind::Integer
        } else if is_decimal(value) {
            ParameterKind::Number
        } else {
            ParameterKind::Text
        };
        out.push(JobParameter {
            name: name.to_string(),
            value: quoted.unwrap_or(value).to_string(),
            kind,
        });
    }
    Ok(out)
}

fn item_jobs_url(key: &ResourceKey) -> String {
    format!(
        "{}/workspaces/{}/items/{}/jobs",
        Plane::Fabric.base_url(),
        encode_path_segment(&key.workspace_id),
        encode_path_segment(&key.item_id)
    )
}

pub fn plan_start(
    key: &ResourceKey,
    item_name: &str,
    job_type: &str,
    parameters: &[JobParameter],
) -> WritePlan {
    let parameters: Vec<Value> = parameters
        .iter()
        .map(|p| {
            let (kind, value) = match p.kind {
                ParameterKind::Text => ("Text", json!(p.value)),
                ParameterKind::Boolean => ("Boolean", json!(p.value == "true")),
                ParameterKind::Integer => ("Integer", json!(p.value.parse::<i64>().ok())),
                ParameterKind::Number => ("Number", json!(p.value.parse::<f64>().ok())),
            };
            json!({ "name": p.name, "value": value, "type": kind })
        })
        .collect();
    WritePlan {
        operation: "devops.job.start",
        plane: Plane::Fabric,
        method: Method::Post,
        url: format!(
            "{}/{}/instances",
            item_jobs_url(key),
            encode_path_segment(job_type)
        ),
        body: (!parameters.is_empty()).then(|| json!({ "parameters": parameters }).to_string()),
        target: item_name.to_string(),
        risk: WriteRisk::Low,
    }
}

pub fn plan_cancel(run: &JobInstance, item_name: &str) -> WritePlan {
    WritePlan {
        operation: "devops.job.cancel",
        plane: Plane::Fabric,
        method: Method::Post,
        url: format!(
            "{}/instances/{}/cancel",
            item_jobs_url(&run.item),
            encode_path_segment(&run.id)
        ),
        body: None,
        target: item_name.to_string(),
        risk: WriteRisk::Medium,
    }
}

/// What is known after a start was sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartOutcome {
    /// Fabric accepted the job. The run id is missing when Fabric named none
    /// and the run is not listed yet.
    Accepted { run_id: Option<String> },
    /// The answer was lost, but this new run appeared. Someone else could
    /// have started it at the same moment.
    FoundAfterLostAnswer { run: Box<JobInstance> },
    /// The answer was lost and no new run is listed. It may still appear.
    Unknown { error: ApiError },
}

/// The run id in `…/jobs/instances/{id}`; some items answer with a URL that
/// has none.
fn run_id(location: &str) -> Option<String> {
    let path = location.split('?').next()?.trim_end_matches('/');
    let (before, id) = path.rsplit_once('/')?;
    let is_id = before.ends_with("/instances") && !id.is_empty();
    is_id.then(|| id.to_string())
}

/// A Spark session or batch of a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LivySession {
    pub id: String,
    pub name: String,
    pub item: Option<ResourceKey>,
    pub item_name: String,
    pub item_type: ItemType,
    pub state: JobStatus,
    pub operation: Option<String>,
    pub job_type: Option<String>,
    pub submitter: Option<String>,
    pub spark_application_id: Option<String>,
    pub run_id: Option<String>,
    pub submitted: Option<DateTime<Utc>>,
    pub started: Option<DateTime<Utc>>,
    pub ended: Option<DateTime<Utc>>,
    pub queued_secs: Option<u64>,
    pub running_secs: Option<u64>,
    pub cancel_reason: Option<String>,
}

/// `{"value": 180, "timeUnit": "Seconds"}` in seconds.
fn duration_secs(v: &Value, key: &str) -> Option<u64> {
    let duration = v.get(key)?;
    let value = duration.get("value")?.as_f64().filter(|n| *n >= 0.0)?;
    let unit = match duration.get("timeUnit")?.as_str()? {
        "Seconds" => 1.0,
        "Minutes" => 60.0,
        "Hours" => 3600.0,
        "Days" => 86400.0,
        _ => return None,
    };
    Some((value * unit).round() as u64)
}

pub fn parse_livy_page(body: &str) -> Result<crate::rest::Page<LivySession>, ApiError> {
    parse_page(body, |v| {
        let reference = v.get("item").unwrap_or(&Value::Null);
        let submitter = v.get("submitter").unwrap_or(&Value::Null);
        let state = json_str(v, "state").unwrap_or_default();
        Ok(LivySession {
            id: required_str(v, "livyId")?,
            name: json_str(v, "livyName").unwrap_or_default(),
            item: non_empty(json_str(reference, "itemId"))
                .zip(non_empty(json_str(reference, "workspaceId")))
                .map(|(item_id, workspace_id)| ResourceKey {
                    workspace_id,
                    item_id,
                }),
            item_name: json_str(v, "itemName").unwrap_or_default(),
            item_type: ItemType::from_api(&json_str(v, "itemType").unwrap_or_default()),
            // The job scheduler's word for the same state.
            state: match state.as_str() {
                "Succeeded" => JobStatus::Completed,
                other => JobStatus::from_api(other),
            },
            operation: non_empty(json_str(v, "operationName")),
            job_type: non_empty(json_str(v, "jobType")),
            submitter: non_empty(json_str(submitter, "displayName"))
                .or_else(|| non_empty(json_str(submitter, "id"))),
            spark_application_id: non_empty(json_str(v, "sparkApplicationId")),
            run_id: non_empty(json_str(v, "jobInstanceId")),
            submitted: parse_utc(v, "submittedDateTime"),
            started: parse_utc(v, "startDateTime"),
            ended: parse_utc(v, "endDateTime"),
            queued_secs: duration_secs(v, "queuedDuration"),
            running_secs: duration_secs(v, "runningDuration"),
            cancel_reason: non_empty(json_str(v, "cancellationReason")),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Starts a job planned with [`plan_start`]. An `Err` means it did not
    /// start.
    pub async fn start_job(
        &self,
        write: ConfirmedWrite,
        key: &ResourceKey,
        job_type: &str,
    ) -> Result<StartOutcome, ApiError> {
        // Read first, so a run that appears later is known to be new.
        let before: BTreeSet<String> = self
            .retry_throttled(|| self.list_job_instances(key))
            .await
            .map_err(not_sent)?
            .items
            .into_iter()
            .map(|r| r.id)
            .collect();
        let lost = match self.send_write_once(write).await {
            Ok(reply) => match reply.location.as_deref().and_then(run_id) {
                Some(id) => return Ok(StartOutcome::Accepted { run_id: Some(id) }),
                None => None,
            },
            Err(e) if may_have_been_applied(&e) => Some(e),
            Err(e) => return Err(e),
        };
        for _ in 0..LOOKUPS {
            self.sleeper.sleep_secs(LOOKUP_WAIT_SECS).await;
            let Ok(now) = self.list_job_instances(key).await else {
                continue;
            };
            let mut new = now.items.into_iter().filter(|r| {
                !before.contains(&r.id)
                    && r.job_type.eq_ignore_ascii_case(job_type)
                    && !r.invoke_type.eq_ignore_ascii_case("Scheduled")
            });
            if let Some(run) = new.next() {
                if new.next().is_some() {
                    // Someone else started one too, and nothing says which
                    // of them is this one.
                    break;
                }
                return Ok(match lost {
                    None => StartOutcome::Accepted {
                        run_id: Some(run.id),
                    },
                    Some(_) => StartOutcome::FoundAfterLostAnswer { run: Box::new(run) },
                });
            }
        }
        Ok(match lost {
            None => StartOutcome::Accepted { run_id: None },
            Some(error) => StartOutcome::Unknown { error },
        })
    }

    /// Asks Fabric to stop a run. It is accepted, not finished, when this
    /// returns.
    pub async fn cancel_job(&self, write: ConfirmedWrite) -> Result<(), ApiError> {
        self.send_write_once(write).await.map(|_| ())
    }

    /// Spark sessions and batches of a workspace (viewer role or higher).
    pub async fn list_livy_sessions(
        &self,
        workspace_id: &str,
    ) -> Result<Listing<LivySession>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/spark/livySessions",
            self.base(),
            encode_path_segment(workspace_id)
        );
        self.list_paged(url, parse_livy_page).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::HttpReply;
    use crate::test_support::{FakeTransport, NoSleep, reply, reply_h, run};
    use crate::write_plan::Confirmation;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        }
    }

    fn start() -> ConfirmedWrite {
        plan_start(&key(), "Load", "Pipeline", &[])
            .confirm(&Confirmation::Accepted)
            .unwrap()
    }

    fn runs(ids: &[&str]) -> HttpReply {
        let value: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id":id,"itemId":"it","jobType":"Pipeline","invokeType":"Manual","status":"NotStarted"}))
            .collect();
        reply(200, &json!({ "value": value }).to_string())
    }

    fn posts(t: &FakeTransport) -> usize {
        t.requests()
            .iter()
            .filter(|r| r.method == Method::Post)
            .count()
    }

    #[test]
    fn a_started_job_reports_its_run() {
        let location =
            "https://api.fabric.microsoft.com/v1/workspaces/ws/items/it/jobs/instances/r1";
        let t = FakeTransport::new(vec![
            runs(&[]),
            reply_h(202, &[("Location", location), ("Retry-After", "60")], ""),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(
            run(client.start_job(start(), &key(), "Pipeline")),
            Ok(StartOutcome::Accepted {
                run_id: Some("r1".into())
            })
        );
        assert!(t.urls()[1].ends_with("/items/it/jobs/Pipeline/instances"));
    }

    #[test]
    fn a_lost_answer_is_looked_up_and_never_sent_again() {
        let t = FakeTransport::new(vec![
            runs(&["old"]),
            reply(504, ""),
            runs(&["old"]),
            runs(&["new", "old"]),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let Ok(StartOutcome::FoundAfterLostAnswer { run: found }) =
            run(client.start_job(start(), &key(), "Pipeline"))
        else {
            panic!("the new run was not found")
        };
        assert_eq!(found.id, "new");
        assert_eq!(posts(&t), 1);
    }

    #[test]
    fn a_lost_answer_without_a_new_run_stays_unknown() {
        let t = FakeTransport::new(vec![runs(&["old"])]);
        t.replies.borrow_mut().push_back(Err("timed out".into()));
        t.replies
            .borrow_mut()
            .extend((0..LOOKUPS).map(|_| Ok(runs(&["old"]))));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.start_job(start(), &key(), "Pipeline")),
            Ok(StartOutcome::Unknown { .. })
        ));
        assert_eq!(posts(&t), 1);
    }

    #[test]
    fn a_run_is_not_named_when_two_appeared() {
        let t = FakeTransport::new(vec![runs(&[]), reply(504, ""), runs(&["theirs", "mine"])]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.start_job(start(), &key(), "Pipeline")),
            Ok(StartOutcome::Unknown { .. })
        ));
        let t = FakeTransport::new(vec![runs(&[]), reply(202, ""), runs(&["theirs", "mine"])]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(
            run(client.start_job(start(), &key(), "Pipeline")),
            Ok(StartOutcome::Accepted { run_id: None })
        );
    }

    #[test]
    fn a_job_is_not_called_maybe_started_when_nothing_was_sent() {
        let t = FakeTransport::always(reply(503, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let error = run(client.start_job(start(), &key(), "Pipeline")).unwrap_err();
        assert!(!may_have_been_applied(&error), "{error:?}");
        assert_eq!(posts(&t), 0);
    }

    #[test]
    fn a_cancel_is_sent_once_and_its_refusal_reported() {
        let location =
            "https://api.fabric.microsoft.com/v1/workspaces/ws/items/it/jobs/instances/r1";
        let one: JobInstance = crate::rest::parse_job_instances_page(&runs(&["r1"]).body, &key())
            .unwrap()
            .items
            .remove(0);
        let cancel = || {
            plan_cancel(&one, "Load")
                .confirm(&Confirmation::Accepted)
                .unwrap()
        };
        let t = FakeTransport::always(reply_h(202, &[("Location", location)], ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(run(client.cancel_job(cancel())), Ok(()));
        assert_eq!(t.requests().len(), 1);
        let t = FakeTransport::always(reply(403, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(run(client.cancel_job(cancel())).is_err());
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn a_refused_start_is_an_error_and_not_retried() {
        let t = FakeTransport::new(vec![
            runs(&[]),
            reply(429, r#"{"errorCode":"TooManyRequestsForJobs"}"#),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.start_job(start(), &key(), "Pipeline")),
            Err(ApiError::Throttled { .. })
        ));
        assert_eq!(posts(&t), 1);
    }

    #[test]
    fn a_location_without_a_run_id_is_not_taken_for_one() {
        assert_eq!(
            run_id("https://h/v1/items/it/jobs/instances?jobType=Execute"),
            None
        );
        assert_eq!(
            run_id("https://h/v1/items/it/jobs/instances/r1?x=1"),
            Some("r1".into())
        );
    }

    #[test]
    fn parameters_keep_their_type_and_quotes_force_text() {
        let parsed =
            parse_parameters("day = 2026-01-05\nn=5\nrate=0.5\nfull=true\nzip=01234\nid=\"7\"\n")
                .unwrap();
        let plan = plan_start(&key(), "Load", "Pipeline", &parsed);
        let body: Value = serde_json::from_str(plan.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["parameters"],
            json!([
                {"name":"day","value":"2026-01-05","type":"Text"},
                {"name":"n","value":5,"type":"Integer"},
                {"name":"rate","value":0.5,"type":"Number"},
                {"name":"full","value":true,"type":"Boolean"},
                {"name":"zip","value":"01234","type":"Text"},
                {"name":"id","value":"7","type":"Text"},
            ])
        );
        assert!(parse_parameters("novalue").is_err());
        assert!(parse_parameters("a=1\na=2").is_err());
        assert!(parse_parameters("Day=1\nday=2").is_err());
    }

    #[test]
    fn reads_a_livy_session_as_documented() {
        let page = parse_livy_page(
            r#"{"value":[{"sparkApplicationId":"application_1","state":"Succeeded","livyId":"l1",
              "livyName":"n","submitter":{"id":"u1","type":"User"},
              "item":{"workspaceId":"ws","itemId":"it","referenceType":"ById"},
              "itemName":"nb","itemType":"Notebook","jobType":"SparkBatch",
              "submittedDateTime":"2025-01-31T15:32:03Z","queuedDuration":{"value":2,"timeUnit":"Minutes"},
              "runningDuration":{"value":180,"timeUnit":"Seconds"},"operationName":"Notebook run"}]}"#,
        )
        .unwrap();
        let s = &page.items[0];
        assert_eq!(s.state, JobStatus::Completed);
        assert_eq!(s.queued_secs, Some(120));
        assert_eq!(s.running_secs, Some(180));
        assert_eq!(s.item, Some(key()));
        assert_eq!(s.ended, None);
    }
}
