use std::sync::Mutex;

use tokio::net::TcpListener;

use super::*;

#[derive(Default)]
struct Memory(Mutex<HashMap<Uuid, WebhookSecret>>);

impl SecretStore for Memory {
    fn load(&self, id: Uuid) -> Result<WebhookSecret, ForwardError> {
        self.0
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| ForwardError::Secret("none".into()))
    }
    fn save(&self, id: Uuid, secret: &WebhookSecret) -> Result<(), ForwardError> {
        self.0.lock().unwrap().insert(id, secret.clone());
        Ok(())
    }
    fn remove(&self, id: Uuid) -> Result<(), ForwardError> {
        self.0.lock().unwrap().remove(&id);
        Ok(())
    }
}

fn log_of(count: usize) -> (tempfile::TempDir, Trail) {
    let dir = tempfile::tempdir().unwrap();
    let trail = Trail::new(dir.path());
    add(&trail, count);
    (dir, trail)
}

fn add(trail: &Trail, count: usize) {
    for n in 0..count {
        trail
            .append(AuditEntry::new(AuditAction::Export).subject(format!("file {n}")))
            .unwrap();
    }
}

/// Everything a target would get from `cursor` on.
fn drain(trail: &Trail, cursor: &mut Cursor) -> Vec<String> {
    let mut all = Vec::new();
    for _ in 0..1_000 {
        let Some(batch) = next_batch(trail, cursor).unwrap() else {
            return all;
        };
        all.extend(batch.lines);
        *cursor = batch.end;
    }
    panic!("the same lines are sent for ever");
}

fn syslog(port: u16) -> Target {
    Target {
        id: Uuid::new_v4(),
        kind: TargetKind::Syslog {
            host: "127.0.0.1".into(),
            port,
            tls: false,
            ca_file: None,
        },
    }
}

#[test]
fn every_line_goes_out_once_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let trail = Trail::new(dir.path()).with_segment_bytes(700);
    add(&trail, 9);
    let mut cursor = Cursor::default();
    assert_eq!(drain(&trail, &mut cursor).len(), 9);
    assert!(drain(&trail, &mut cursor).is_empty());
    add(&trail, 2);
    let more = drain(&trail, &mut cursor);
    assert_eq!(more.len(), 2);
    assert!(more[1].contains("\"seq\":11"));
}

#[test]
fn a_damaged_log_is_reported_and_the_rest_still_goes_out() {
    let (_dir, trail) = log_of(5);
    let path = trail.segment_path(1);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.remove(2);
    lines.insert(1, "nonsense");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let got = drain(&trail, &mut Cursor::default());
    let breaks = got.iter().filter(|l| l.contains("chain_break")).count();
    assert_eq!((got.len() - breaks, breaks), (4, 2), "{got:?}");
}

#[test]
fn a_log_started_anew_is_reported_and_sent_from_the_start() {
    let (_dir, trail) = log_of(4);
    let mut cursor = Cursor::default();
    drain(&trail, &mut cursor);
    std::fs::remove_file(trail.segment_path(1)).unwrap();
    std::fs::remove_file(trail.head_path()).unwrap();
    add(&trail, 2);
    let got = drain(&trail, &mut cursor);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got[0].contains("chain_break"));
}

#[tokio::test]
async fn a_dead_collector_loses_nothing() {
    let (_dir, trail) = log_of(3);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let target = syslog(port);
    let secrets: Arc<dyn SecretStore> = Arc::new(Memory::default());
    assert!(push(&trail, &target, Arc::clone(&secrets)).await.is_err());
    let down = status(&trail, target.id);
    assert_eq!(down.sent_up_to(), 0);
    assert!(down.last_error.is_some());
    let pause = Pause::after(Some(&Pause::after(None)));
    assert_eq!(pause.length, POLL * 2);
    assert!(pause.holds(&down));

    add(&trail, 1);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = target;
    if let TargetKind::Syslog { port, .. } = &mut target.kind {
        *port = listener.local_addr().unwrap().port();
    }
    let collector = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut got = String::new();
        stream.read_to_string(&mut got).await.unwrap();
        got
    });
    assert_eq!(push(&trail, &target, secrets).await, Ok(4));
    let got = collector.await.unwrap();
    assert_eq!(got.matches("<110>1 ").count(), 4, "{got}");
    let up = status(&trail, target.id);
    assert!(!pause.holds(&up), "it was reached, so nothing has to wait");
    assert_eq!((up.sent_up_to(), up.last_error), (4, None));
}

#[tokio::test]
async fn a_collector_that_hangs_up_or_hangs_has_not_taken_the_batch() {
    let (_dir, trail) = log_of(2);
    let secrets: Arc<dyn SecretStore> = Arc::new(Memory::default());
    for keeps_open in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = syslog(listener.local_addr().unwrap().port());
        let collector = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if keeps_open {
                // Accepted, never read, never closed.
                std::future::pending::<()>().await;
            }
            drop(stream);
        });
        let sent = push(&trail, &target, Arc::clone(&secrets)).await;
        collector.abort();
        assert!(sent.is_err(), "{keeps_open}: {sent:?}");
        assert_eq!(status(&trail, target.id).sent_up_to(), 0);
    }
}

#[test]
fn a_list_of_targets_that_cannot_be_read_is_reported_once() {
    let (_dir, trail) = log_of(1);
    save_targets(&trail, &[syslog(6514)]).unwrap();
    let errors = std::sync::Mutex::new(Vec::new());
    let report = |error: &AuditError| errors.lock().unwrap().push(error.to_string());
    let mut reported = false;
    assert_eq!(targets_now(&trail, &mut reported, &report).len(), 1);
    assert!(errors.lock().unwrap().is_empty());

    let path = trail.dir().join(TARGETS_FILE);
    std::fs::write(&path, "{ damaged").unwrap();
    for _ in 0..3 {
        assert!(targets_now(&trail, &mut reported, &report).is_empty());
    }
    assert_eq!(errors.lock().unwrap().len(), 1);

    // Repaired and damaged again: that is news.
    std::fs::remove_file(&path).unwrap();
    targets_now(&trail, &mut reported, &report);
    std::fs::write(&path, "{ damaged").unwrap();
    targets_now(&trail, &mut reported, &report);
    assert_eq!(errors.lock().unwrap().len(), 2);
}

#[test]
fn frames_carry_their_length_in_bytes() {
    let frames = syslog_frames(&["{\"action\":\"refusal\",\"x\":\"é\"}".into()]);
    let text = String::from_utf8(frames).unwrap();
    let (len, message) = text.split_once(' ').unwrap();
    assert_eq!(len.parse::<usize>().unwrap(), message.len());
    assert!(message.starts_with("<108>1 "));
}

#[test]
fn splunk_events_keep_the_entry_and_its_time() {
    let body = splunk_events(&["{\"at\":\"2026-12-27T00:00:00.007Z\",\"seq\":1}".into()]);
    let event: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
    assert_eq!(event["event"]["seq"], 1);
    assert!(body.contains(".007,"), "{body}");
}

#[test]
fn addresses_that_would_lose_or_leak_entries_are_refused() {
    let parse = |text: &str| parse_address(text, None, WebhookFormat::JsonLines, None);
    assert!(matches!(
        parse("tls://siem.example.com").unwrap().0,
        TargetKind::Syslog {
            port: 6514,
            tls: true,
            ..
        }
    ));
    assert!(matches!(
        parse("tcp://[::1]").unwrap().0,
        TargetKind::Syslog { port: 601, host, .. } if host == "::1"
    ));
    for bad in [
        "udp://siem",
        "http://siem/x",
        "siem:601",
        "tcp://siem/x",
        "tcp://a@b",
        "",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    assert!(
        parse_address(
            "tcp://x",
            Some("ca.pem".into()),
            WebhookFormat::JsonLines,
            None
        )
        .is_err()
    );
}

#[test]
fn a_webhook_token_is_never_in_the_settings_file() {
    let (dir, trail) = log_of(0);
    let secrets = Memory::default();
    let (kind, secret) = parse_address(
        "https://siem.example.com/in/tok3n",
        None,
        WebhookFormat::SplunkHec,
        Some("s3cret".into()),
    )
    .unwrap();
    let target = add_target(&trail, &secrets, kind, secret.as_ref()).unwrap();
    for file in std::fs::read_dir(dir.path()).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(
            !text.contains("tok3n") && !text.contains("s3cret"),
            "{text}"
        );
    }
    assert_eq!(load_targets(&trail).unwrap(), std::slice::from_ref(&target));
    let kept = secrets.load(target.id).unwrap();
    assert_eq!(kept.authorization.as_deref(), Some("Splunk s3cret"));
    remove_target(&trail, &secrets, target.id).unwrap();
    assert!(load_targets(&trail).unwrap().is_empty());
    assert!(secrets.load(target.id).is_err());
}

#[test]
fn one_receiver_is_not_added_twice() {
    let (_dir, trail) = log_of(0);
    let secrets = Memory::default();
    let add = |address: &str| {
        let (kind, secret) = parse_address(address, None, WebhookFormat::JsonLines, None).unwrap();
        add_target(&trail, &secrets, kind, secret.as_ref()).is_ok()
    };
    assert!(add("tls://siem.example.com"));
    assert!(!add("tls://siem.example.com:6514"));
    assert!(add("tls://siem.example.com:6515"));
    assert!(add("https://siem.example.com/one"));
    assert!(!add("https://siem.example.com/one"));
    assert!(add("https://siem.example.com/two"));
    assert_eq!(load_targets(&trail).unwrap().len(), 4);
}

/// The log keeps growing while offline, and nothing counts as sent.
#[tokio::test]
async fn offline_mode_stops_every_kind_of_copy_and_keeps_its_place() {
    let _offline = sqlly_ai::outbound::OfflineHere::start();
    let (_dir, trail) = log_of(2);
    let memory = Memory::default();
    let mut targets = Vec::new();
    for tls in [false, true] {
        let mut target = syslog(6514);
        if let TargetKind::Syslog { host, tls: on, .. } = &mut target.kind {
            *host = "siem.example.invalid".into();
            *on = tls;
        }
        targets.push(target);
    }
    let webhook = Target {
        id: Uuid::new_v4(),
        kind: TargetKind::Webhook {
            host: "siem.example.invalid".into(),
            format: WebhookFormat::JsonLines,
        },
    };
    memory
        .save(
            webhook.id,
            &WebhookSecret {
                url: "https://siem.example.invalid/T0K3N".into(),
                authorization: None,
            },
        )
        .unwrap();
    targets.push(webhook);
    let secrets: Arc<dyn SecretStore> = Arc::new(memory);
    let said = ForwardError::Unreachable(NotSent::Offline.to_string());
    for target in &targets {
        let result = push(&trail, target, Arc::clone(&secrets)).await;
        assert_eq!(result, Err(said.clone()), "{}", target.label());
        let after = status(&trail, target.id);
        assert_eq!(after.sent_up_to(), 0);
        assert_eq!(after.last_error, Some(said.to_string()));
    }
}
