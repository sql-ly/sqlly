use std::str::FromStr;

use chrono::{TimeZone, Utc};

use super::*;
use crate::audit_trail::export::{Filter, Format, export, newest};
use crate::audit_trail::verify::{Anchor, Problem, verify};
use crate::audit_trail::{AuditAction, trail_dir};

fn entry(subject: &str) -> AuditEntry {
    AuditEntry {
        at: Utc.with_ymd_and_hms(2026, 12, 27, 9, 0, 0).unwrap(),
        action: AuditAction::Export,
        actor: "dana".into(),
        connection_id: None,
        connection_name: Some("Shop".into()),
        database: None,
        sql_sha256: None,
        sql_redacted: None,
        rows: Some(3),
        subject: Some(subject.into()),
        reason: None,
    }
}

fn log_of(count: usize) -> (tempfile::TempDir, Trail) {
    let dir = tempfile::tempdir().unwrap();
    let trail = Trail::new(dir.path());
    for n in 1..=count {
        trail.append(entry(&format!("file {n}"))).unwrap();
    }
    (dir, trail)
}

fn lines(trail: &Trail) -> Vec<String> {
    std::fs::read_to_string(trail.segment_path(1))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn rewrite(trail: &Trail, lines: &[String]) {
    std::fs::write(trail.segment_path(1), lines.join("\n") + "\n").unwrap();
}

fn problems(trail: &Trail) -> Vec<Problem> {
    verify(trail, None).unwrap().problems
}

#[test]
fn an_untouched_log_verifies_and_an_empty_one_too() {
    let (_dir, trail) = log_of(5);
    let result = verify(&trail, None).unwrap();
    assert!(result.is_intact());
    assert_eq!((result.entries, result.files), (5, 1));
    let empty = tempfile::tempdir().unwrap();
    assert!(
        verify(&Trail::new(empty.path().join("none")), None)
            .unwrap()
            .is_intact()
    );
}

#[test]
fn an_edited_entry_is_found() {
    let (_dir, trail) = log_of(4);
    let mut lines = lines(&trail);
    lines[1] = lines[1].replace("file 2", "file 9");
    rewrite(&trail, &lines);
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Changed { seq: 2, .. }]
    ));
}

#[test]
fn an_edited_entry_with_a_new_hash_is_found_by_the_next_one() {
    let (_dir, trail) = log_of(4);
    let mut lines = lines(&trail);
    let mut changed: SealedEntry = serde_json::from_str(&lines[1]).unwrap();
    changed.entry.actor = "someone else".into();
    changed.hash.clear();
    lines[1] = seal(&changed).unwrap().0.trim_end().to_string();
    rewrite(&trail, &lines);
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Unlinked { seq: 3, .. }]
    ));
}

#[test]
fn removed_moved_and_cut_off_entries_are_found() {
    let (_dir, trail) = log_of(5);
    let whole = lines(&trail);

    let mut removed = whole.clone();
    removed.remove(2);
    rewrite(&trail, &removed);
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Removed {
            after: 2,
            seq: 4,
            ..
        }]
    ));

    let mut moved = whole.clone();
    moved.swap(1, 2);
    rewrite(&trail, &moved);
    assert!(
        problems(&trail)
            .iter()
            .any(|p| matches!(p, Problem::Moved { .. }))
    );

    rewrite(&trail, &whole[1..]);
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Removed {
            after: 0,
            seq: 2,
            ..
        }]
    ));

    rewrite(&trail, &whole[..3]);
    assert_eq!(problems(&trail), [Problem::CutOff { last: 3, head: 5 }]);
}

#[test]
fn a_cut_off_end_still_shows_after_more_was_written() {
    let (_dir, trail) = log_of(5);
    let whole = lines(&trail);
    rewrite(&trail, &whole[..3]);
    trail.append(entry("after the cut")).unwrap();
    trail.append(entry("and again")).unwrap();
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Removed {
            after: 3,
            seq: 6,
            ..
        }]
    ));
}

#[test]
fn removing_the_head_file_with_the_end_does_not_hide_the_cut() {
    let (_dir, trail) = log_of(5);
    let whole = lines(&trail);
    rewrite(&trail, &whole[..3]);
    std::fs::remove_file(trail.head_path()).unwrap();
    assert_eq!(problems(&trail), [Problem::HeadMissing]);
    trail.append(entry("later")).unwrap();
    assert!(matches!(
        problems(&trail)[..],
        [Problem::HeadWasMissing { seq: 4, .. }]
    ));
}

#[test]
fn deleting_every_file_but_the_head_is_found() {
    let (_dir, trail) = log_of(3);
    std::fs::remove_file(trail.segment_path(1)).unwrap();
    assert_eq!(problems(&trail), [Problem::CutOff { last: 0, head: 3 }]);
    trail.append(entry("later")).unwrap();
    assert!(matches!(
        problems(&trail)[..],
        [Problem::Removed {
            after: 0,
            seq: 4,
            ..
        }]
    ));
}

#[test]
fn a_rebuilt_chain_is_found_only_by_a_head_kept_elsewhere() {
    let (_dir, trail) = log_of(3);
    let noted = verify(&trail, None).unwrap().last.unwrap();
    let forged = tempfile::tempdir().unwrap();
    let forged = Trail::new(forged.path());
    for n in 1..=3 {
        forged.append(entry(&format!("harmless {n}"))).unwrap();
    }
    assert!(verify(&forged, None).unwrap().is_intact());
    assert_eq!(
        verify(&forged, Some(&noted)).unwrap().problems,
        [Problem::AnchorDiffers { seq: 3 }]
    );
    let honest = verify(&trail, Some(&noted)).unwrap();
    assert!(honest.is_intact() && honest.anchored);
}

#[test]
fn a_crash_inside_a_line_is_repaired_and_noted() {
    let (_dir, trail) = log_of(2);
    let mut file = open_append(&trail.segment_path(1)).unwrap();
    file.write_all(b"{\"v\":1,\"seq\":3,\"at\"").unwrap();
    drop(file);
    let before = verify(&trail, None).unwrap();
    assert!(before.is_intact());
    assert_eq!(before.crashed_writes, 1);
    trail.append(entry("next")).unwrap();
    let after = verify(&trail, None).unwrap();
    assert!(after.is_intact(), "{:?}", after.problems);
    assert_eq!((after.entries, after.crashed_writes), (3, 1));
}

#[test]
fn a_crash_before_the_head_was_written_keeps_the_entry() {
    let (_dir, trail) = log_of(2);
    let old_head = std::fs::read(trail.head_path()).unwrap();
    trail.append(entry("third")).unwrap();
    std::fs::write(trail.head_path(), old_head).unwrap();
    assert!(verify(&trail, None).unwrap().is_intact());
    let head = trail.append(entry("fourth")).unwrap();
    assert_eq!(head.seq, 4);
    assert!(verify(&trail, None).unwrap().is_intact());
}

#[test]
fn a_crash_during_the_very_first_write_is_no_problem() {
    // Before the line, inside it, and after it.
    let (_whole, whole) = log_of(1);
    let line = std::fs::read(whole.segment_path(1)).unwrap();
    for written in [0, line.len() / 2, line.len()] {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        trail.write_head(&Head::start()).unwrap();
        std::fs::write(trail.segment_path(1), &line[..written]).unwrap();
        assert!(verify(&trail, None).unwrap().is_intact(), "{written}");
        trail.append(entry("next")).unwrap();
        let after = verify(&trail, None).unwrap();
        assert!(after.is_intact(), "{written}: {:?}", after.problems);
    }
}

#[test]
fn cutting_down_to_the_first_entry_without_a_head_is_found() {
    let (_dir, trail) = log_of(5);
    rewrite(&trail, &lines(&trail)[..1]);
    std::fs::remove_file(trail.head_path()).unwrap();
    assert_eq!(problems(&trail), [Problem::HeadMissing]);
    trail.append(entry("later")).unwrap();
    assert!(matches!(
        problems(&trail)[..],
        [Problem::HeadWasMissing { seq: 2, .. }]
    ));
}

#[test]
fn writers_with_their_own_handles_keep_one_chain() {
    let dir = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let trail = Trail::new(dir.path());
            scope.spawn(move || {
                for n in 0..10 {
                    trail.append(entry(&format!("{writer}/{n}"))).unwrap();
                }
            });
        }
    });
    let result = verify(&Trail::new(dir.path()), None).unwrap();
    assert!(result.is_intact(), "{:?}", result.problems);
    assert_eq!(result.entries, 40);
}

#[test]
fn the_chain_runs_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let trail = Trail::new(dir.path()).with_segment_bytes(600);
    for n in 0..8 {
        trail.append(entry(&format!("{n}"))).unwrap();
    }
    let result = verify(&trail, None).unwrap();
    assert!(result.is_intact(), "{:?}", result.problems);
    assert!(result.files > 2);
    let page = newest(&trail, &Filter::default(), 3).unwrap();
    let seqs: Vec<u64> = page.entries.iter().map(|e| e.seq).collect();
    assert_eq!((seqs, page.more), (vec![8, 7, 6], true));
    std::fs::remove_file(trail.segment_path(2)).unwrap();
    assert!(!verify(&trail, None).unwrap().is_intact());
}

#[test]
fn a_full_copy_keeps_the_stored_lines_and_a_filter_narrows_it() {
    let (_dir, trail) = log_of(3);
    let mut copy = Vec::new();
    export(&trail, &Filter::default(), Format::JsonLines, &mut copy).unwrap();
    assert_eq!(copy, std::fs::read(trail.segment_path(1)).unwrap());
    let filter = Filter {
        text: "FILE 2".into(),
        ..Filter::default()
    };
    let mut some = Vec::new();
    let done = export(&trail, &filter, Format::JsonLines, &mut some).unwrap();
    assert_eq!(done.entries, 1);
    let refusals = Filter {
        action: Some(AuditAction::Refusal),
        ..Filter::default()
    };
    assert!(newest(&trail, &refusals, 9).unwrap().entries.is_empty());
}

#[test]
fn csv_quotes_text_and_disarms_formulas() {
    let dir = tempfile::tempdir().unwrap();
    let trail = Trail::new(dir.path());
    let mut hostile = entry("a,\"b\"\nc");
    hostile.reason = Some("=HYPERLINK(\"http://x\")".into());
    trail.append(hostile).unwrap();
    let mut csv = Vec::new();
    export(&trail, &Filter::default(), Format::Csv, &mut csv).unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert!(csv.contains("\"a,\"\"b\"\"\nc\""), "{csv}");
    assert!(csv.contains("\"'=HYPERLINK(\"\"http://x\"\")\""), "{csv}");
}

#[test]
fn an_entry_keeps_no_value_or_password_and_is_bounded() {
    let e = AuditEntry::new(AuditAction::Query).sql(
        "SELECT * FROM people WHERE email = 'ann@example.com'",
        sqlly_core::DatabaseType::Postgres,
    );
    let text = serde_json::to_string(&e).unwrap();
    assert!(!text.contains("ann@example.com"), "{text}");
    assert!(e.sql_sha256.is_some());
    let numbers = AuditEntry::new(AuditAction::Query)
        .sql(
            "SELECT c1, \"2024\" FROM t2 WHERE ssn = 123456789 AND x IN (-4.5e3, 0xFF, ARRAY[77]) AND id = $1",
            sqlly_core::DatabaseType::Postgres,
        )
        .bounded()
        .sql_redacted
        .unwrap();
    for value in ["123456789", "4.5", "FF", "77"] {
        assert!(!numbers.contains(value), "{numbers}");
    }
    for name in ["c1", "\"2024\"", "t2", "$1"] {
        assert!(numbers.contains(name), "{numbers}");
    }
    for (engine, sql) in [
        (
            sqlly_core::DatabaseType::SqlServer,
            "SELECT [5\" pipe], [a]]5\" b] FROM t2 WHERE ssn = 123456789",
        ),
        (
            sqlly_core::DatabaseType::Postgres,
            "SELECT m[\"x]\"] FROM t2 WHERE ssn = 123456789",
        ),
    ] {
        let kept = AuditEntry::new(AuditAction::Query)
            .sql(sql, engine)
            .bounded()
            .sql_redacted
            .unwrap();
        assert!(!kept.contains("123456789"), "{kept}");
        assert!(kept.contains("FROM t2 WHERE ssn = ?"), "{kept}");
    }
    let long = entry(&"é".repeat(5_000)).bounded();
    assert!(long.subject.unwrap().len() < 2_100);
}

#[test]
fn the_size_counts_every_file_of_the_log() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Trail::new(dir.path().join("none")).size_bytes(), Ok(0));
    let trail = Trail::new(dir.path()).with_segment_bytes(1);
    for n in 1..=3 {
        trail.append(entry(&format!("file {n}"))).unwrap();
    }
    std::fs::write(dir.path().join("rules.json"), "{}").unwrap();
    let files: u64 = (1..=3)
        .map(|n| std::fs::metadata(trail.segment_path(n)).unwrap().len())
        .sum();
    assert_eq!(trail.size_bytes(), Ok(files));
}

#[test]
fn a_log_that_cannot_be_written_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-folder");
    std::fs::write(&file, "x").unwrap();
    assert!(Trail::new(&file).append(entry("x")).is_err());
}

#[test]
fn a_noted_head_reads_back() {
    let anchor = Anchor {
        seq: 12,
        hash: "ab".repeat(32),
    };
    assert_eq!(Anchor::from_str(&anchor.to_string()), Ok(anchor));
    for bad in ["", "12", "0:ab", "12:xyz", "x:ab"] {
        assert!(Anchor::from_str(bad).is_err(), "{bad}");
    }
}

#[test]
fn tests_never_use_the_real_log() {
    assert!(!trail_dir().ends_with("SQLLY/audit-trail"));
}
