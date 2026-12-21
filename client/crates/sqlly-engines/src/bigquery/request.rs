//! What is sent to the BigQuery REST API. Pure: every function here returns
//! an [`ApiRequest`] and nothing touches the network.
//!
//! int64 values travel as JSON strings in both directions.

use std::time::Duration;

use serde_json::{Map, Value, json};

/// `ISO8601_STRING` keeps every digit, picosecond columns included; the
/// service's default is a float64, which loses microseconds.
const TIMESTAMP_FORMAT: &str = "ISO8601_STRING";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One call, relative to `https://<host>/bigquery/v2/`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest {
    pub method: Method,
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub body: Option<Value>,
}

impl ApiRequest {
    fn get(path: String) -> Self {
        Self {
            method: Method::Get,
            path,
            query: Vec::new(),
            body: None,
        }
    }

    fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    fn with_location(self, location: Option<&str>) -> Self {
        match location {
            Some(location) => self.with("location", location),
            None => self,
        }
    }

    /// The same call for the page after `token`.
    pub fn next_page(&self, token: &str) -> Self {
        let mut next = self.clone();
        next.query.retain(|(name, _)| *name != "pageToken");
        next.with("pageToken", token)
    }
}

/// A job as later calls must name it. A single-region job is not found
/// without its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRef {
    pub project: String,
    pub job_id: String,
    pub location: Option<String>,
}

/// Everything that decides how one query job runs.
#[derive(Debug, Clone, Default)]
pub struct QuerySpec {
    /// Runs and pays for the job.
    pub billing_project: String,
    /// Owns unqualified datasets.
    pub data_project: String,
    /// `dataset` or `project.dataset`.
    pub default_dataset: Option<String>,
    pub location: Option<String>,
    pub maximum_bytes_billed: Option<u64>,
    pub timeout: Option<Duration>,
    /// Whether BigQuery may serve cached results; `None` defaults to `true`.
    pub use_query_cache: Option<bool>,
    /// Custom job labels merged with `{"client": "sqlly"}`.
    pub labels: Vec<(String, String)>,
    /// Request a new BigQuery session (`createSession: true`) when `session_id`
    /// is not set yet.
    pub create_session: bool,
    /// Active BigQuery session id carried across runs in the same tab.
    pub session_id: Option<String>,
}

/// Percent-encode one path segment. A name may hold spaces and any Unicode
/// letter, and must never be able to add a segment or climb out of its own.
fn segment(name: &str) -> String {
    if matches!(name, "." | "..") {
        return name.replace('.', "%252E");
    }
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Split `project.dataset`; a bare dataset belongs to `data_project`. The
/// last dot separates, because legacy project ids contain dots
/// (`example.com:proj`).
pub fn split_dataset<'a>(dataset: &'a str, data_project: &'a str) -> (&'a str, &'a str) {
    dataset
        .rsplit_once('.')
        .filter(|(project, name)| !project.is_empty() && !name.is_empty())
        .unwrap_or((data_project, dataset))
}

fn query_configuration(spec: &QuerySpec, sql: &str) -> Map<String, Value> {
    let mut query = Map::new();
    query.insert("query".into(), json!(sql));
    // The service default is legacy SQL.
    query.insert("useLegacySql".into(), json!(false));
    query.insert(
        "useQueryCache".into(),
        json!(spec.use_query_cache.unwrap_or(true)),
    );
    query.insert("priority".into(), json!("INTERACTIVE"));
    let mut connection_properties = Vec::new();
    if let Some(dataset) = &spec.default_dataset {
        let (project, dataset) = split_dataset(dataset, &spec.data_project);
        query.insert(
            "defaultDataset".into(),
            json!({ "projectId": project, "datasetId": dataset }),
        );
    } else if !spec.data_project.is_empty() && spec.data_project != spec.billing_project {
        connection_properties
            .push(json!({ "key": "dataset_project_id", "value": spec.data_project }));
    }
    if let Some(session_id) = spec
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        connection_properties.push(json!({ "key": "session_id", "value": session_id }));
    }
    if !connection_properties.is_empty() {
        query.insert(
            "connectionProperties".into(),
            Value::Array(connection_properties),
        );
    }
    query
}

fn job_labels(spec: &QuerySpec) -> Map<String, Value> {
    let mut labels = Map::new();
    for (key, value) in &spec.labels {
        let key = key.trim();
        if !key.is_empty() {
            labels.insert(key.to_string(), json!(value.trim()));
        }
    }
    labels.insert("client".into(), json!("sqlly"));
    labels
}

/// Submit `sql` as job `job_id`. The id is ours, so a repeated send is
/// refused as a duplicate instead of running twice.
pub fn insert_job(spec: &QuerySpec, job_id: &str, sql: &str) -> ApiRequest {
    let mut query = query_configuration(spec, sql);
    if let Some(limit) = spec.maximum_bytes_billed {
        query.insert("maximumBytesBilled".into(), json!(limit.to_string()));
    }
    if spec.create_session
        && spec
            .session_id
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        query.insert("createSession".into(), json!(true));
    }
    let mut configuration = Map::new();
    configuration.insert("query".into(), Value::Object(query));
    configuration.insert("labels".into(), Value::Object(job_labels(spec)));
    if let Some(timeout) = spec.timeout {
        configuration.insert(
            "jobTimeoutMs".into(),
            json!(timeout.as_millis().to_string()),
        );
    }
    let mut reference = json!({ "projectId": spec.billing_project, "jobId": job_id });
    if let Some(location) = &spec.location {
        reference["location"] = json!(location);
    }
    ApiRequest {
        method: Method::Post,
        path: format!("projects/{}/jobs", segment(&spec.billing_project)),
        query: Vec::new(),
        body: Some(json!({
            "jobReference": reference,
            "configuration": configuration,
        })),
    }
}

/// Validate and estimate `sql` without running it: no slots, no charge. The
/// byte cap is left out so a query over the cap still reports its size.
pub fn dry_run(spec: &QuerySpec, sql: &str) -> ApiRequest {
    let mut reference = json!({ "projectId": spec.billing_project });
    if let Some(location) = &spec.location {
        reference["location"] = json!(location);
    }
    ApiRequest {
        method: Method::Post,
        path: format!("projects/{}/jobs", segment(&spec.billing_project)),
        query: Vec::new(),
        body: Some(json!({
            "jobReference": reference,
            "configuration": {
                "dryRun": true,
                "labels": Value::Object(job_labels(spec)),
                "query": query_configuration(spec, sql),
            },
        })),
    }
}

fn job_path(job: &JobRef) -> String {
    format!(
        "projects/{}/jobs/{}",
        segment(&job.project),
        segment(&job.job_id)
    )
}

pub fn get_job(job: &JobRef) -> ApiRequest {
    ApiRequest::get(job_path(job)).with_location(job.location.as_deref())
}

pub fn cancel_job(job: &JobRef) -> ApiRequest {
    ApiRequest {
        method: Method::Post,
        path: format!("{}/cancel", job_path(job)),
        query: Vec::new(),
        body: None,
    }
    .with_location(job.location.as_deref())
}

/// A script's statements, newest first.
pub fn child_jobs(job: &JobRef) -> ApiRequest {
    ApiRequest::get(format!("projects/{}/jobs", segment(&job.project)))
        .with("parentJobId", job.job_id.as_str())
        .with("projection", "full")
        .with("maxResults", "1000")
}

/// Wait up to `timeout_ms` for the job and return no rows.
pub fn wait_for_job(job: &JobRef, timeout_ms: u32) -> ApiRequest {
    results(job)
        .with("maxResults", "0")
        .with("timeoutMs", timeout_ms.to_string())
}

/// The first page of a finished job's rows; the rest follow
/// [`ApiRequest::next_page`].
pub fn result_page(job: &JobRef, max_results: u32) -> ApiRequest {
    results(job).with("maxResults", max_results.to_string())
}

fn results(job: &JobRef) -> ApiRequest {
    ApiRequest::get(format!(
        "projects/{}/queries/{}",
        segment(&job.project),
        segment(&job.job_id)
    ))
    .with_location(job.location.as_deref())
    .with("formatOptions.timestampOutputFormat", TIMESTAMP_FORMAT)
}

pub fn list_projects() -> ApiRequest {
    ApiRequest::get("projects".to_string()).with("maxResults", "1000")
}

pub fn list_datasets(project: &str) -> ApiRequest {
    ApiRequest::get(format!("projects/{}/datasets", segment(project))).with("maxResults", "1000")
}

fn dataset_path(project: &str, dataset: &str) -> String {
    format!(
        "projects/{}/datasets/{}",
        segment(project),
        segment(dataset)
    )
}

pub fn get_dataset(project: &str, dataset: &str) -> ApiRequest {
    ApiRequest::get(dataset_path(project, dataset))
}

pub fn list_tables(project: &str, dataset: &str) -> ApiRequest {
    ApiRequest::get(format!("{}/tables", dataset_path(project, dataset))).with("maxResults", "1000")
}

/// `with_storage` adds row and byte counts, which the service documents as
/// the slower form.
pub fn get_table(project: &str, dataset: &str, table: &str, with_storage: bool) -> ApiRequest {
    ApiRequest::get(format!(
        "{}/tables/{}",
        dataset_path(project, dataset),
        segment(table)
    ))
    .with(
        "view",
        if with_storage {
            "STORAGE_STATS"
        } else {
            "BASIC"
        },
    )
}

/// Free table preview via `tabledata.list`: reads up to `max_results` rows
/// directly from storage with zero billed bytes, even when
/// `require_partition_filter = true`.
pub fn tabledata_list(project: &str, dataset: &str, table: &str, max_results: u32) -> ApiRequest {
    ApiRequest::get(format!(
        "{}/tables/{}/data",
        dataset_path(project, dataset),
        segment(table)
    ))
    .with("maxResults", max_results.to_string())
    .with("formatOptions.useInt64Timestamp", "true")
}

pub fn list_routines(project: &str, dataset: &str) -> ApiRequest {
    ApiRequest::get(format!("{}/routines", dataset_path(project, dataset)))
        .with("maxResults", "1000")
}

pub fn get_routine(project: &str, dataset: &str, routine: &str) -> ApiRequest {
    ApiRequest::get(format!(
        "{}/routines/{}",
        dataset_path(project, dataset),
        segment(routine)
    ))
}

pub fn list_models(project: &str, dataset: &str) -> ApiRequest {
    ApiRequest::get(format!("{}/models", dataset_path(project, dataset))).with("maxResults", "1000")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> QuerySpec {
        QuerySpec {
            billing_project: "bill".into(),
            data_project: "data".into(),
            default_dataset: Some("sales".into()),
            location: Some("EU".into()),
            maximum_bytes_billed: Some(10_737_418_240),
            timeout: Some(Duration::from_secs(600)),
            use_query_cache: None,
            labels: Vec::new(),
            create_session: false,
            session_id: None,
        }
    }

    #[test]
    fn a_run_names_its_job_location_dialect_and_byte_cap() {
        let request = insert_job(&spec(), "sqlly_1", "SELECT 1");
        assert_eq!(request.path, "projects/bill/jobs");
        let body = request.body.unwrap();
        assert_eq!(
            body["jobReference"],
            json!({"projectId": "bill", "jobId": "sqlly_1", "location": "EU"})
        );
        let configuration = &body["configuration"];
        assert_eq!(configuration["jobTimeoutMs"], "600000");
        assert_eq!(configuration["query"]["useLegacySql"], false);
        assert_eq!(configuration["query"]["maximumBytesBilled"], "10737418240");
        assert_eq!(
            configuration["query"]["defaultDataset"],
            json!({"projectId": "data", "datasetId": "sales"})
        );
        assert!(configuration.get("dryRun").is_none());
    }

    #[test]
    fn no_cap_is_sent_only_when_the_profile_has_none() {
        let mut spec = spec();
        spec.maximum_bytes_billed = None;
        let body = insert_job(&spec, "j", "SELECT 1").body.unwrap();
        assert!(
            body["configuration"]["query"]
                .get("maximumBytesBilled")
                .is_none()
        );
    }

    #[test]
    fn a_dry_run_can_never_run() {
        let body = dry_run(&spec(), "SELECT 1").body.unwrap();
        assert_eq!(body["configuration"]["dryRun"], true);
        assert!(body["jobReference"].get("jobId").is_none());
    }

    #[test]
    fn a_separate_data_project_resolves_unqualified_datasets() {
        let mut spec = spec();
        spec.default_dataset = None;
        let body = dry_run(&spec, "SELECT 1").body.unwrap();
        assert_eq!(
            body["configuration"]["query"]["connectionProperties"],
            json!([{"key": "dataset_project_id", "value": "data"}])
        );
        assert_eq!(split_dataset("p.d", "x"), ("p", "d"));
        assert_eq!(
            split_dataset("example.com:p.d", "x"),
            ("example.com:p", "d")
        );
        assert_eq!(split_dataset("d", "x"), ("x", "d"));
    }

    #[test]
    fn names_cannot_change_the_path() {
        assert_eq!(
            get_table("p", "d", "a/../b?x=1#é", false).path,
            "projects/p/datasets/d/tables/a%2F..%2Fb%3Fx%3D1%23%C3%A9"
        );
        assert_eq!(
            get_dataset("..", "d").path,
            "projects/%252E%252E/datasets/d"
        );
    }

    #[test]
    fn every_job_call_carries_the_location() {
        let job = JobRef {
            project: "bill".into(),
            job_id: "j".into(),
            location: Some("EU".into()),
        };
        for request in [
            get_job(&job),
            cancel_job(&job),
            wait_for_job(&job, 1),
            result_page(&job, 5),
            result_page(&job, 5).next_page("t").next_page("u"),
        ] {
            assert!(request.query.contains(&("location", "EU".to_string())));
        }
        let page = result_page(&job, 5).next_page("t").next_page("u");
        let tokens: Vec<_> = page.query.iter().filter(|q| q.0 == "pageToken").collect();
        assert_eq!(tokens, [&("pageToken", "u".to_string())]);
    }

    #[test]
    fn use_query_cache_and_custom_labels_are_sent_in_insert_job() {
        let mut spec = spec();
        spec.use_query_cache = Some(false);
        spec.labels = vec![
            ("team".into(), "analytics".into()),
            ("env".into(), "prod".into()),
        ];
        let body = insert_job(&spec, "j1", "SELECT 1").body.unwrap();
        assert_eq!(body["configuration"]["query"]["useQueryCache"], false);
        assert_eq!(
            body["configuration"]["labels"],
            json!({"client": "sqlly", "team": "analytics", "env": "prod"})
        );
    }

    #[test]
    fn tabledata_list_builds_zero_cost_preview_request() {
        let req = tabledata_list("p", "d", "orders", 50);
        assert_eq!(req.method, Method::Get);
        assert_eq!(req.path, "projects/p/datasets/d/tables/orders/data");
        assert!(req.query.contains(&("maxResults", "50".to_string())));
        assert!(
            req.query
                .contains(&("formatOptions.useInt64Timestamp", "true".to_string()))
        );
    }

    #[test]
    fn session_requests_create_then_reuse_session_id() {
        let mut first = spec();
        first.create_session = true;
        let first_body = insert_job(&first, "j1", "CREATE TEMP TABLE t AS SELECT 1")
            .body
            .unwrap();
        assert_eq!(first_body["configuration"]["query"]["createSession"], true);
        assert!(
            first_body["configuration"]["query"]
                .get("connectionProperties")
                .is_none()
        );
        // Dry runs never request createSession.
        let dry_body = dry_run(&first, "SELECT 1").body.unwrap();
        assert!(
            dry_body["configuration"]["query"]
                .get("createSession")
                .is_none()
        );

        let mut second = spec();
        second.default_dataset = None;
        second.create_session = true;
        second.session_id = Some("sess-abc-123".into());
        let second_body = insert_job(&second, "j2", "SELECT * FROM t").body.unwrap();
        assert!(
            second_body["configuration"]["query"]
                .get("createSession")
                .is_none()
        );
        assert_eq!(
            second_body["configuration"]["query"]["connectionProperties"],
            json!([
                {"key": "dataset_project_id", "value": "data"},
                {"key": "session_id", "value": "sess-abc-123"}
            ])
        );
    }
}
