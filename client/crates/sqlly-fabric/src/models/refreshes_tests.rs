use super::*;
use crate::rest::HttpReply;
use crate::test_support::{FakeTransport, NoSleep, reply, reply_h, run};
use crate::write_plan::Confirmation;

fn key() -> ResourceKey {
    ResourceKey {
        workspace_id: "ws".into(),
        item_id: "model".into(),
    }
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}

const HISTORY: &str = r#"{"value":[
 {"refreshType":"ViaApi","startTime":"2026-12-26T02:00:00Z","endTime":"2026-12-26T02:10:00.5Z","status":"Failed","requestId":"r1",
  "serviceExceptionJson":"{\"errorCode\":\"ModelRefreshFailed_CredentialsNotSpecified\"}",
  "refreshAttempts":[
   {"attemptId":1,"startTime":"2026-12-26T02:00:00","endTime":"2026-12-26T02:04:00","type":"Data","serviceExceptionJson":"{\"errorCode\":\"X\",\"errorDescription\":\"timeout\"}"},
   {"attemptId":2,"startTime":"2026-12-26T02:05:00","endTime":"2026-12-26T02:10:00","type":"Data"},
   {"attemptId":2,"startTime":"2026-12-26T02:09:00","type":"Query"}]},
 {"refreshType":"ViaEnhancedApi","startTime":"2026-12-27T01:00:00Z","status":"Unknown","extendedStatus":"InProgress","requestId":"r2"},
 {"refreshType":"Scheduled","startTime":"2026-12-25T02:00:00Z","endTime":"2026-12-25T02:01:00Z","status":"Completed","requestId":"r0"}]}"#;

#[test]
fn history_is_newest_first_with_attempts_and_errors() {
    let now = at("2026-12-27T01:30:00Z");
    let history = parse_refresh_history(HISTORY).unwrap();
    let ids: Vec<_> = history
        .iter()
        .filter_map(|r| r.request_id.as_deref())
        .collect();
    assert_eq!(ids, ["r2", "r1", "r0"]);

    let running = &history[0];
    assert_eq!(running.state, RefreshState::InProgress);
    assert_eq!(running.duration_secs(now), Some(1800));
    assert!(running.can_cancel());

    let failed = &history[1];
    assert_eq!(failed.duration_secs(now), Some(600));
    assert!(!failed.can_cancel());
    assert_eq!(failed.attempts.len(), 3, "a repeated number is kept");
    assert_eq!(failed.attempts[2].end, None);
    assert_eq!(
        failed.failure().unwrap().text(),
        "ModelRefreshFailed_CredentialsNotSpecified"
    );
    assert_eq!(
        failed.attempts[0].error.as_ref().unwrap().text(),
        "X: timeout"
    );
}

#[test]
fn a_bare_array_is_read_and_other_bodies_are_errors() {
    let bare = r#"[{"requestId":"a","refreshType":"ViaEnhancedApi","status":"Completed"}]"#;
    assert_eq!(parse_refresh_history(bare).unwrap().len(), 1);
    assert!(parse_refresh_history("{}").is_err());
    assert!(parse_refresh_history("<html>").is_err());
}

#[test]
fn an_unfinished_refresh_never_reads_as_finished() {
    let one = |json: &str| {
        parse_refresh_history(&format!("[{json}]"))
            .unwrap()
            .remove(0)
    };
    let unknown = one(r#"{"status":"Unknown","startTime":"2026-12-26T02:00:00Z"}"#);
    assert_eq!(unknown.state, RefreshState::InProgress);
    let ended = one(
        r#"{"status":"Unknown","startTime":"2026-12-26T02:00:00Z","endTime":"2026-12-26T02:01:00Z"}"#,
    );
    assert_eq!(ended.state, RefreshState::Unknown("Unknown".into()));
    let no_end = one(r#"{"status":"Failed","startTime":"2026-12-26T02:00:00Z"}"#);
    assert_eq!(no_end.duration_secs(at("2026-12-27T00:00:00Z")), None);
    let text = one(r#"{"status":"Failed","serviceExceptionJson":"plain words"}"#);
    assert_eq!(text.failure().unwrap().text(), "plain words");
}

#[test]
fn only_scheduled_and_api_refreshes_of_the_last_day_count() {
    let entry = |kind: &str, start: &str| {
        format!(r#"{{"refreshType":"{kind}","status":"Completed","startTime":"{start}"}}"#)
    };
    let body = format!(
        "[{},{},{},{}]",
        entry("Scheduled", "2026-12-27T02:00:00Z"),
        entry("ViaApi", "2026-12-26T13:00:00Z"),
        entry("OnDemand", "2026-12-27T03:00:00Z"),
        entry("Scheduled", "2026-12-26T11:00:00Z")
    );
    let history = parse_refresh_history(&body).unwrap();
    assert_eq!(counted_last_day(&history, at("2026-12-27T12:00:00Z")), 2);
}

#[test]
fn the_limit_follows_the_capacity_and_is_not_guessed() {
    let capacity = Capacity {
        id: "ABC".into(),
        display_name: "Main".into(),
        sku: "F64".into(),
        region: String::new(),
        state: "Active".into(),
    };
    let all = [capacity];
    assert_eq!(refresh_limit(None, &all), RefreshLimit::Shared);
    assert_eq!(refresh_limit(Some("abc"), &all), RefreshLimit::Dedicated);
    assert_eq!(refresh_limit(Some("other"), &all), RefreshLimit::Unknown);
    // Shared capacity refuses anything but the notify option.
    for limit in [RefreshLimit::Shared, RefreshLimit::Unknown] {
        let plan = refresh_plan(&key(), "Sales", &RefreshRequest::for_limit(limit));
        assert_eq!(
            plan.body.as_deref(),
            Some(r#"{"notifyOption":"NoNotification"}"#)
        );
    }
}

#[test]
fn an_enhanced_refresh_is_transactional_and_names_its_tables() {
    let request = RefreshRequest::Enhanced {
        scope: RefreshScope::DataOnly,
        tables: vec!["Fact Sales".into()],
    };
    let body: Value = serde_json::from_str(
        refresh_plan(&key(), "Sales", &request)
            .body
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["type"], "dataOnly");
    assert_eq!(body["commitMode"], "transactional");
    assert_eq!(body["objects"], json!([{ "table": "Fact Sales" }]));
    assert!(body.get("notifyOption").is_none());
}

fn start(replies: Vec<HttpReply>) -> (Result<Option<String>, StartError>, usize) {
    let transport = FakeTransport::new(replies);
    let client = FabricClient::for_plane(Plane::PowerBi, &transport, &NoSleep, "token");
    let write = refresh_plan(&key(), "Sales", &RefreshRequest::Standard)
        .confirm(&Confirmation::Accepted)
        .unwrap();
    let result = run(client.start_model_refresh(write));
    (result, transport.requests().len())
}

#[test]
fn a_started_refresh_is_sent_once_and_not_polled() {
    let location = "https://api.powerbi.com/v1.0/myorg/groups/ws/datasets/model/refreshes/abc";
    let (result, sent) = start(vec![reply_h(202, &[("Location", location)], "")]);
    assert_eq!(result, Ok(Some("abc".into())));
    assert_eq!(sent, 1);
    let (result, _) = start(vec![reply_h(202, &[("x-ms-request-id", "xyz")], "")]);
    assert_eq!(result, Ok(Some("xyz".into())));
}

#[test]
fn a_lost_answer_is_reported_as_maybe_started_and_never_sent_again() {
    for replies in [Vec::new(), vec![reply(504, "")]] {
        let (result, sent) = start(replies);
        assert!(
            matches!(result, Err(StartError::MaybeStarted(_))),
            "{result:?}"
        );
        assert_eq!(sent, 1);
    }
    for status in [400, 403, 429] {
        let (result, sent) = start(vec![reply(status, "{}")]);
        assert!(matches!(result, Err(StartError::Refused(_))), "{status}");
        assert_eq!(sent, 1, "{status}");
    }
}

#[test]
fn a_refresh_is_not_sent_with_another_services_token() {
    let transport = FakeTransport::always(reply(202, ""));
    let client = FabricClient::for_plane(Plane::Fabric, &transport, &NoSleep, "token");
    let write = refresh_plan(&key(), "Sales", &RefreshRequest::Standard)
        .confirm(&Confirmation::Accepted)
        .unwrap();
    assert!(run(client.start_model_refresh(write)).is_err());
    assert!(transport.requests().is_empty());
}

#[test]
fn refreshables_are_paged_until_a_short_page() {
    let entry = r#"{"id":"m","name":"Sales","refreshCount":22,"refreshFailures":1,"averageDuration":289.3,"refreshesPerDay":11,"group":{"id":"g","name":"WS"},"lastRefresh":{"refreshType":"ViaApi","status":"Completed","startTime":"2026-12-26T02:00:00Z","endTime":"2026-12-26T02:01:00Z"},"configuredBy":["a@b.example"]}"#;
    let page = |n: usize| {
        reply(
            200,
            &format!(r#"{{"value":[{}]}}"#, vec![entry; n].join(",")),
        )
    };
    let transport = FakeTransport::new(vec![page(REFRESHABLES_PAGE), page(1)]);
    let client = FabricClient::for_plane(Plane::PowerBi, &transport, &NoSleep, "token");
    let listing = run(client.capacity_refreshables("cap")).unwrap();
    assert!(listing.complete);
    assert_eq!(listing.items.len(), REFRESHABLES_PAGE + 1);
    assert_eq!(listing.items[0].workspace_name.as_deref(), Some("WS"));
    assert!(transport.urls()[1].ends_with("$skip=100"));
}

#[test]
fn an_error_cannot_start_a_formula_in_a_spreadsheet() {
    let body = r#"[{"status":"Failed","serviceExceptionJson":"=HYPERLINK(\"x\")"}]"#;
    let history = parse_refresh_history(body).unwrap();
    let csv = refreshes_to_csv("=Sales", &history, at("2026-12-27T00:00:00Z"));
    assert!(csv.contains("'=HYPERLINK"));
}
