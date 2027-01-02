use std::sync::Mutex;

use sqlly_core::{CellValue, ResultColumn};

use super::*;
use crate::jobs::consent::{Consent, approval, fingerprint};
use crate::jobs::install::Backend;
use crate::jobs::store::Installed;

const FILE: &str = r#"
version = 1
[channels.ops]
kind = "slack"
secret = "ops"

[jobs.watch]
connection = "Dev"
task = { kind = "query", sql = "select 1" }
condition = { kind = "rows" }
deliver = ["ops"]
retry = { attempts = 0, backoff_seconds = 0 }
schedule = { cron = "* * * * *", tz = "UTC" }

[jobs.report]
connection = "Dev"
task = { kind = "query", sql = "select 1" }
deliver = ["ops"]

[jobs.clean]
connection = "Dev"
task = { kind = "sql_file", file = "clean.sql" }
retry = { attempts = 3, backoff_seconds = 0 }
schedule = { cron = "* * * * *", tz = "UTC" }
"#;

/// Answers each run with the next of `work` and each message with the next
/// of `answers` (then "sent").
#[derive(Default)]
struct Fake {
    work: Mutex<Vec<Result<Work, Trouble>>>,
    answers: Mutex<Vec<DeliveryError>>,
    messages: Mutex<Vec<Message>>,
    worked: Mutex<u32>,
}

#[async_trait]
impl Host for Fake {
    async fn work(&self, _: &Order<'_>, _: &CancellationToken) -> Result<Work, Trouble> {
        *self.worked.lock().unwrap() += 1;
        self.work.lock().unwrap().remove(0)
    }

    async fn deliver(&self, _: &Channel, message: &Message) -> Result<(), DeliveryError> {
        self.messages.lock().unwrap().push(message.clone());
        let mut answers = self.answers.lock().unwrap();
        if answers.is_empty() {
            Ok(())
        } else {
            Err(answers.remove(0))
        }
    }

    fn audit(&self, _: AuditEntry) {}
}

fn rows(count: usize) -> Result<Work, Trouble> {
    Ok(Work {
        table: Some(ToolTable {
            columns: vec![
                ResultColumn {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                },
                ResultColumn {
                    name: "password".into(),
                    data_type: "text".into(),
                    nullable: false,
                },
            ],
            rows: (0..count)
                .map(|i| {
                    vec![
                        CellValue::I64(i as i64),
                        CellValue::String("hunter2".into()),
                    ]
                })
                .collect(),
            truncated: false,
        }),
        hidden: vec![false, true],
        rows: Some(count as u64),
        output: None,
    })
}

fn lost() -> Result<Work, Trouble> {
    Err(Trouble::Failed("connection lost".into()))
}

struct Bench {
    host: Fake,
    store: Store,
    file: JobsFile,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Bench {
    fn new(work: Vec<Result<Work, Trouble>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlly-jobs.toml");
        std::fs::write(&path, FILE).unwrap();
        std::fs::write(dir.path().join("clean.sql"), "delete from x").unwrap();
        Self {
            host: Fake {
                work: Mutex::new(work),
                ..Fake::default()
            },
            store: Store::at(dir.path().join("data")),
            file: JobsFile::load(&path).unwrap(),
            path,
            _dir: dir,
        }
    }

    async fn go(&self, name: &str, trigger: Trigger) -> Answer {
        let start = Start {
            file: &self.file,
            path: &self.path,
            name,
            given: &[],
            trigger,
        };
        run(&self.host, &self.store, &start, &CancellationToken::new())
            .await
            .unwrap()
    }

    async fn by_hand(&self, name: &str) -> Record {
        match self.go(name, Trigger::Manual).await {
            Answer::Ran(record) => record,
            Answer::NotDue => panic!("a run by hand is always due"),
        }
    }

    fn sent(&self) -> Vec<Message> {
        self.host.messages.lock().unwrap().clone()
    }

    /// As `jobs schedule` leaves it.
    fn accept(&self, name: &str, at: DateTime<Utc>) {
        let folder = self.path.parent().unwrap();
        let approved = approval(&self.file, &self.file.jobs[name], folder).unwrap();
        self.store
            .add_installed(Installed {
                id: job_id(&self.path, name),
                file: self.path.clone(),
                job: name.into(),
                cron: "* * * * *".into(),
                tz: None,
                backend: Backend::Cron,
                at,
                approved: Some(approved),
            })
            .unwrap();
    }

    fn refuse_next_message(&self) {
        let lost = DeliveryError::NotSent("no network".into());
        self.host.answers.lock().unwrap().push(lost);
    }

    fn change_state(&self, name: &str, change: impl FnOnce(&mut State)) {
        let id = job_id(&self.path, name);
        let mut state = self.store.state(&id).unwrap();
        change(&mut state);
        self.store.save_state(&id, &state).unwrap();
    }
}

#[tokio::test]
async fn a_message_goes_out_when_the_condition_starts_and_when_it_ends() {
    let bench = Bench::new(vec![rows(0), rows(2), rows(2), rows(0)]);
    assert_eq!(
        bench.by_hand("watch").await.outcome,
        Outcome::ConditionFalse
    );
    assert!(bench.sent().is_empty(), "false is silent");
    assert_eq!(bench.by_hand("watch").await.outcome, Outcome::ConditionTrue);
    bench.by_hand("watch").await;
    assert_eq!(bench.sent().len(), 1, "still true is not news");
    bench.by_hand("watch").await;
    let sent = bench.sent();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1].title.contains("no longer holds"),
        "{}",
        sent[1].title
    );
}

#[tokio::test]
async fn a_lost_read_is_unknown_and_does_not_end_the_condition() {
    let bench = Bench::new(vec![rows(2), lost(), rows(2)]);
    bench.by_hand("watch").await;
    let record = bench.by_hand("watch").await;
    assert_eq!(record.outcome, Outcome::Unknown);
    let sent = bench.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].title.contains("unknown"), "{}", sent[1].title);
    assert!(!sent[1].markdown.contains("no longer holds"));
    bench.by_hand("watch").await;
    let sent = bench.sent();
    assert_eq!(sent.len(), 3);
    assert!(sent[2].title.contains("works again"), "{}", sent[2].title);
}

#[tokio::test]
async fn work_that_cannot_tell_the_answer_is_unknown_without_a_condition_too() {
    let mut bench = Bench::new(vec![Err(Trouble::Unknown("one table was not read".into()))]);
    bench.file.jobs.get_mut("report").unwrap().retry.attempts = 0;
    let record = bench.by_hand("report").await;
    assert_eq!(record.outcome, Outcome::Unknown);
    assert_eq!(record.detail.as_deref(), Some("one table was not read"));
    assert!(bench.sent()[0].title.contains("unknown"));
}

#[tokio::test]
async fn masked_values_are_not_in_a_message_or_the_history() {
    let bench = Bench::new(vec![rows(2)]);
    bench.by_hand("report").await;
    let sent = bench.sent();
    assert!(sent[0].markdown.contains("masked"), "{}", sent[0].markdown);
    assert!(!sent[0].markdown.contains("hunter2"));
    let why = "Hidden because masking is on.";
    assert!(!sent[0].markdown.contains(why), "one column is shown");
    let mut nothing_left = rows(2).unwrap();
    nothing_left.hidden = vec![true, true];
    let all = Bench::new(vec![Ok(nothing_left)]);
    all.by_hand("report").await;
    assert!(all.sent()[0].markdown.contains(why));
    let id = job_id(&bench.path, "report");
    let history = format!("{:?}", bench.store.history(&id).unwrap());
    assert!(!history.contains("hunter2"));
}

#[tokio::test]
async fn a_message_that_was_not_sent_is_sent_by_the_next_run() {
    let bench = Bench::new(vec![rows(2), rows(2)]);
    bench
        .host
        .answers
        .lock()
        .unwrap()
        .push(DeliveryError::NotSent("no network".into()));
    let first = bench.by_hand("watch").await;
    assert_eq!(first.deliveries[0].result, "not_sent");
    let second = bench.by_hand("watch").await;
    assert_eq!(second.deliveries[0].result, "sent");
    assert!(!bench.sent()[1].markdown.contains("may repeat"));
}

#[tokio::test]
async fn a_message_that_may_have_arrived_is_repeated_only_with_a_word_about_it() {
    let bench = Bench::new(vec![rows(2), rows(2), rows(2)]);
    bench
        .host
        .answers
        .lock()
        .unwrap()
        .push(DeliveryError::Unknown("timeout".into()));
    let first = bench.by_hand("watch").await;
    assert_eq!(first.deliveries[0].result, "unknown");
    assert_eq!(bench.sent().len(), 1, "not tried again in the same run");
    bench.by_hand("watch").await;
    assert!(bench.sent()[1].markdown.contains("may repeat a message"));
    bench.by_hand("watch").await;
    assert_eq!(bench.sent().len(), 2);
}

#[tokio::test]
async fn a_change_needs_consent_and_is_never_tried_twice() {
    let mut bench = Bench::new(vec![lost(), rows(0)]);
    assert_eq!(bench.by_hand("clean").await.outcome, Outcome::Refused);
    assert_eq!(*bench.host.worked.lock().unwrap(), 0);
    let folder = bench.path.parent().unwrap().to_path_buf();
    let sha256 = fingerprint(&bench.file.jobs["clean"], &folder).unwrap();
    bench.file.jobs.get_mut("clean").unwrap().consent = Some(Consent {
        by: "ann".into(),
        at: Utc::now(),
        sha256,
    });
    assert_eq!(bench.by_hand("clean").await.outcome, Outcome::Failed);
    assert_eq!(
        *bench.host.worked.lock().unwrap(),
        1,
        "no retry of a change"
    );

    // The file's consent alone does not let the scheduler run it.
    let earlier = Utc::now() - chrono::Duration::minutes(2);
    bench.change_state("clean", |state| state.evaluated_until = Some(earlier));
    let Answer::Ran(record) = bench.go("clean", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::Refused);
    bench.accept("clean", earlier);
    bench.change_state("clean", |state| state.evaluated_until = Some(earlier));
    let Answer::Ran(record) = bench.go("clean", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::Done);
}

#[tokio::test]
async fn overlapping_runs_are_skipped_and_said_once() {
    let bench = Bench::new(vec![]);
    let id = job_id(&bench.path, "watch");
    let earlier = Utc::now() - chrono::Duration::minutes(2);
    bench.change_state("watch", |state| state.evaluated_until = Some(earlier));
    let _held = bench.store.lock(&id).unwrap().unwrap();
    for _ in 0..2 {
        let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
            panic!("it was due");
        };
        assert_eq!(record.outcome, Outcome::SkippedOverlap);
    }
    assert_eq!(*bench.host.worked.lock().unwrap(), 0);
    assert_eq!(bench.store.history(&id).unwrap().len(), 1);
}

#[tokio::test]
async fn times_slept_through_make_one_run_or_none() {
    let mut bench = Bench::new(vec![rows(0)]);
    let earlier = Utc::now() - chrono::Duration::hours(2);
    bench.change_state("watch", |state| state.evaluated_until = Some(earlier));
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::ConditionFalse);
    assert!(record.missed >= 118, "{}", record.missed);

    // Once a day, last due an hour ago or more.
    let at = Utc::now() - chrono::Duration::hours(1);
    let schedule = bench
        .file
        .jobs
        .get_mut("watch")
        .unwrap()
        .schedule
        .as_mut()
        .unwrap();
    schedule.cron = format!("{} {} * * *", at.format("%M"), at.format("%H"));
    schedule.missed = Missed::Skip;
    bench.change_state("watch", |state| state.evaluated_until = Some(earlier));
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::SkippedMissed);
}

#[tokio::test]
async fn an_interrupted_run_is_recorded_and_not_repeated() {
    let bench = Bench::new(vec![rows(0)]);
    let earlier = Utc::now() - chrono::Duration::minutes(3);
    bench.change_state("watch", |state| state.running_since = Some(earlier));
    bench.by_hand("watch").await;
    let id = job_id(&bench.path, "watch");
    let outcomes: Vec<Outcome> = bench
        .store
        .history(&id)
        .unwrap()
        .iter()
        .map(|r| r.outcome)
        .collect();
    assert_eq!(outcomes, [Outcome::Interrupted, Outcome::ConditionFalse]);
    let title = &bench.sent()[0].title;
    assert!(title.contains("stopped before it finished"), "{title}");
    assert_eq!(*bench.host.worked.lock().unwrap(), 1);
}

#[tokio::test]
async fn repeated_failures_pause_the_schedule_until_someone_runs_it() {
    let mut bench = Bench::new(vec![lost(), lost(), rows(0)]);
    bench.file.jobs.get_mut("watch").unwrap().pause_after = 2;
    bench.by_hand("watch").await;
    bench.by_hand("watch").await;
    assert!(bench.sent()[1].title.contains("paused"));
    let earlier = Utc::now() - chrono::Duration::minutes(2);
    bench.change_state("watch", |state| state.evaluated_until = Some(earlier));
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::SkippedPaused);
    bench.by_hand("watch").await;
    let id = job_id(&bench.path, "watch");
    assert!(!bench.store.state(&id).unwrap().paused);
}

#[tokio::test]
async fn every_change_is_told_and_none_of_them_ends() {
    let mut bench = Bench::new(vec![rows(1), rows(2), rows(3), rows(3)]);
    bench.file.jobs.get_mut("watch").unwrap().condition = Some(Condition::Changed);
    assert_eq!(bench.by_hand("watch").await.outcome, Outcome::Baseline);
    bench.by_hand("watch").await;
    bench.by_hand("watch").await;
    assert_eq!(bench.sent().len(), 2, "two changes in a row");
    let same = bench.by_hand("watch").await;
    assert_eq!(same.outcome, Outcome::ConditionFalse);
    assert_eq!(bench.sent().len(), 2, "no change, no message");
}

#[tokio::test]
async fn what_could_not_be_told_is_told_later_even_when_it_is_over() {
    let bench = Bench::new(vec![rows(2), rows(0), rows(0)]);
    bench.refuse_next_message();
    bench.by_hand("watch").await;
    bench.by_hand("watch").await;
    let sent = bench.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].title.contains("not delivered"), "{}", sent[1].title);
    bench.by_hand("watch").await;
    assert_eq!(bench.sent().len(), 2, "once is enough");
}

#[tokio::test]
async fn a_job_that_is_cut_off_every_time_is_told_and_paused() {
    let mut bench = Bench::new(vec![]);
    bench.file.jobs.get_mut("watch").unwrap().pause_after = 2;
    let earlier = Utc::now() - chrono::Duration::minutes(3);
    bench.change_state("watch", |state| {
        state.consecutive_failures = 1;
        state.running_since = Some(earlier);
        state.evaluated_until = Some(earlier);
    });
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::SkippedPaused);
    let sent = bench.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].title.contains("stopped before it finished"));
    assert!(sent[0].markdown.contains("paused"), "{}", sent[0].markdown);
}

#[tokio::test]
async fn a_clock_that_was_wrong_once_does_not_stop_the_job() {
    let bench = Bench::new(vec![rows(0)]);
    let far = Utc::now() + chrono::Duration::days(1500);
    bench.change_state("watch", |state| state.evaluated_until = Some(far));
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::ConditionFalse);
    let state = bench.store.state(&job_id(&bench.path, "watch")).unwrap();
    assert!(state.evaluated_until.unwrap() < far);
}

#[tokio::test]
async fn times_before_the_job_was_scheduled_are_not_due() {
    let mut bench = Bench::new(vec![]);
    let now = Utc::now();
    // Once a day, an hour ago: after the old mark, before the scheduling.
    let at = now - chrono::Duration::hours(1);
    let job = bench.file.jobs.get_mut("watch").unwrap();
    job.schedule.as_mut().unwrap().cron = format!("{} {} * * *", at.format("%M"), at.format("%H"));
    let old = now - chrono::Duration::hours(3);
    bench.change_state("watch", |state| state.evaluated_until = Some(old));
    bench.accept("watch", now);
    assert_eq!(bench.go("watch", Trigger::Scheduled).await, Answer::NotDue);
}

#[tokio::test]
async fn an_edited_read_is_refused_on_its_schedule_until_accepted() {
    let mut bench = Bench::new(vec![rows(0)]);
    let earlier = Utc::now() - chrono::Duration::minutes(2);
    bench.accept("watch", earlier);
    bench.file.jobs.get_mut("watch").unwrap().task = Task::Query {
        sql: Some("select * from salaries".into()),
        file: None,
    };
    let Answer::Ran(record) = bench.go("watch", Trigger::Scheduled).await else {
        panic!("it was due");
    };
    assert_eq!(record.outcome, Outcome::Refused);
    assert_eq!(*bench.host.worked.lock().unwrap(), 0);
    assert_eq!(
        bench.by_hand("watch").await.outcome,
        Outcome::ConditionFalse
    );
}

#[tokio::test]
async fn work_the_server_cancelled_is_a_failure() {
    let bench = Bench::new(vec![Err(Trouble::Cancelled)]);
    assert_eq!(bench.by_hand("watch").await.outcome, Outcome::Unknown);
    assert_eq!(bench.sent().len(), 1);
}
