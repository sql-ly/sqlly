//! A report as text, JSON, SARIF 2.1.0, a pull request comment, GitHub
//! annotations and GitLab code quality.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::rules::{NOT_CHECKED, RULES};
use super::{Finding, NotChecked, Place, Report, Severity};

const INFORMATION_URI: &str = "https://sqlly.app";

/// `sqlly check`'s answer as an exit code sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    /// Findings at or above the threshold.
    Failed,
    /// Nothing that bad was found, but something was not checked.
    NotProven,
}

/// `threshold` is the least severity that fails; `None` never fails.
pub fn verdict(report: &Report, threshold: Option<Severity>, allow_unchecked: bool) -> Verdict {
    if threshold.is_some_and(|least| report.open().any(|f| f.severity >= least)) {
        Verdict::Failed
    } else if !allow_unchecked && report.unchecked() > 0 {
        Verdict::NotProven
    } else {
        Verdict::Passed
    }
}

fn engine_line(report: &Report) -> String {
    match report.version {
        Some(version) => format!("{} {version}", report.db.display_name()),
        None => format!(
            "{}, no version given: judged as the newest",
            report.db.display_name()
        ),
    }
}

/// What a reader must know before trusting a clean result.
fn caveats(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if !report.has_lock_rules() {
        out.push(format!(
            "SQLly has no rules about locks and rewrites for {}. Only lost data and broken names were checked.",
            report.db.display_name()
        ));
    }
    if report.down_skipped > 0 {
        out.push(format!(
            "{} down migrations were left out. Add --include-down to check them.",
            report.down_skipped
        ));
    }
    if report.other_engine_skipped > 0 {
        out.push(format!(
            "{} changesets for other engines were left out.",
            report.other_engine_skipped
        ));
    }
    out
}

fn totals(report: &Report) -> String {
    format!(
        "{} files, {} statements: {} errors, {} warnings, {} notes, {} not checked, {} accepted",
        report.files + report.unreadable.len(),
        report.statements,
        report.count(Severity::Error),
        report.count(Severity::Warning),
        report.count(Severity::Info),
        report.unchecked(),
        report
            .findings
            .iter()
            .filter(|f| f.allowed.is_some())
            .count()
            + report
                .not_checked
                .iter()
                .filter(|n| n.allowed.is_some())
                .count(),
    )
}

/// A path at the start of a line.
fn path_first(file: &str) -> String {
    let file = plain(file);
    if file.trim_start().starts_with(':') {
        format!("./{file}")
    } else {
        file
    }
}

/// Text from a file for a terminal or a job's log. No line ends or control
/// characters, and no `##[`: a name in quotes may hold them, and a runner obeys
/// a line that begins with `::` and `##[` anywhere in one.
pub(crate) fn plain(text: &str) -> String {
    text.replace(|c: char| c.is_control(), " ")
        .replace("##[", "## [")
}

pub fn text(report: &Report) -> String {
    let mut out = format!("{}\n", engine_line(report));
    for finding in report.open() {
        let Place {
            file, line, column, ..
        } = &finding.place;
        let _ = write!(
            out,
            "\n{file}:{line}:{column}: {} [{}]\n  {}\n  {}\n  {}",
            finding.severity.id(),
            finding.rule,
            plain(&finding.message),
            finding.advice,
            finding.applies.message(),
            file = path_first(file),
        );
        if !finding.doc.is_empty() {
            let _ = write!(out, ": {}", finding.doc);
        }
        out.push('\n');
    }
    for item in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        let Place {
            file, line, column, ..
        } = &item.place;
        let _ = writeln!(
            out,
            "\n{file}:{line}:{column}: not checked\n  > {}\n  {}",
            plain(&item.place.statement),
            plain(&item.why.message()),
            file = path_first(file),
        );
    }
    for (file, why) in &report.unreadable {
        let _ = writeln!(out, "\n{}: not checked, {}", path_first(file), plain(why));
    }
    let _ = writeln!(out, "\n{}", totals(report));
    for caveat in caveats(report) {
        let _ = writeln!(out, "{caveat}");
    }
    out
}

pub fn json(report: &Report) -> Value {
    let place = |place: &Place| {
        json!({
            "file": place.file,
            "line": place.line,
            "column": place.column,
            "end_line": place.end_line,
            "end_column": place.end_column,
            "statement": place.statement,
        })
    };
    json!({
        "engine": report.db.display_name(),
        "version": report.version.map(|v| v.to_string()),
        "lock_rules": report.has_lock_rules(),
        "files": report.files,
        "statements": report.statements,
        "errors": report.count(Severity::Error),
        "warnings": report.count(Severity::Warning),
        "infos": report.count(Severity::Info),
        "unchecked": report.unchecked(),
        "findings": report.findings.iter().map(|f| json!({
            "rule": f.rule,
            "severity": f.severity.id(),
            "place": place(&f.place),
            "message": f.message.fallback(),
            "advice": f.advice.fallback(),
            "applies_to": f.applies.message().fallback(),
            "documentation": (!f.doc.is_empty()).then_some(f.doc),
            "accepted": f.allowed,
        })).collect::<Vec<_>>(),
        "not_checked": report.not_checked.iter().map(|n| json!({
            "place": place(&n.place),
            "reason": n.why.message().into_fallback(),
            "accepted": n.allowed,
        })).collect::<Vec<_>>(),
        "unreadable": report.unreadable.iter().map(|(file, why)| json!({
            "file": file,
            "reason": why,
        })).collect::<Vec<_>>(),
        "notes": caveats(report),
    })
}

/// Names a finding by its rule, file and statement, so it stays the same when
/// lines above it move. A repeated statement is numbered.
struct Fingerprints(HashMap<String, usize>);

impl Fingerprints {
    fn of(&mut self, rule: &str, place: &Place) -> String {
        let name = format!("{rule}\0{}\0{}", place.file, place.statement);
        let seen = self.0.entry(name.clone()).or_default();
        *seen += 1;
        let digest = Sha256::digest(format!("{name}\0{seen}").as_bytes());
        digest.iter().take(16).fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }
}

/// A path as a URI reference: everything but unreserved characters escaped.
fn uri(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn finding_text(finding: &Finding) -> String {
    format!("{} {}", finding.message, finding.advice)
}

pub fn sarif(report: &Report) -> Value {
    let mut fingerprints = Fingerprints(HashMap::new());
    let level = |severity: Severity| match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "note",
    };
    let mut result = |rule: &str, level: &str, place: &Place, text: String| {
        json!({
            "ruleId": rule,
            "level": level,
            "message": { "text": text },
            "locations": [{
                "physicalLocation": {
                    "artifactLocation": { "uri": uri(&place.file), "uriBaseId": "%SRCROOT%" },
                    "region": {
                        "startLine": place.line,
                        "startColumn": place.column,
                        "endLine": place.end_line,
                        "endColumn": place.end_column,
                    },
                },
            }],
            "partialFingerprints": {
                "primaryLocationLineHash": fingerprints.of(rule, place),
            },
        })
    };
    // `suppressions` is not among the properties GitHub reads, so an accepted
    // finding would stand there as an open alert.
    let mut results: Vec<Value> = Vec::new();
    for finding in report.open() {
        results.push(result(
            finding.rule,
            level(finding.severity),
            &finding.place,
            finding_text(finding),
        ));
    }
    for NotChecked { place, why, .. } in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        results.push(result(
            NOT_CHECKED,
            "warning",
            place,
            why.message().into_fallback(),
        ));
    }
    let docs: HashMap<&str, &str> = report
        .findings
        .iter()
        .filter(|f| !f.doc.is_empty())
        .map(|f| (f.rule, f.doc))
        .collect();
    let mut rules: Vec<Value> = RULES
        .iter()
        .map(|rule| {
            let mut value = json!({
                "id": rule.id,
                "shortDescription": { "text": rule.summary },
                "fullDescription": { "text": rule.summary },
                "help": { "text": rule.summary },
                "defaultConfiguration": { "level": level(rule.severity) },
            });
            if let Some(doc) = docs.get(rule.id) {
                value["helpUri"] = json!(doc);
            }
            value
        })
        .collect();
    let unchecked = "The statement was not checked. Review it by hand.";
    rules.push(json!({
        "id": NOT_CHECKED,
        "shortDescription": { "text": unchecked },
        "fullDescription": { "text": unchecked },
        "help": { "text": unchecked },
        "defaultConfiguration": { "level": "warning" },
    }));
    // A file that could not be read has no line to point at.
    let notifications: Vec<Value> = report
        .unreadable
        .iter()
        .map(|(file, why)| {
            json!({
                "level": "error",
                "message": { "text": format!("{file} was not checked: {why}") },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": { "uri": uri(file), "uriBaseId": "%SRCROOT%" },
                    },
                }],
            })
        })
        .collect();
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": {
                "name": "SQLly",
                "informationUri": INFORMATION_URI,
                "version": env!("CARGO_PKG_VERSION"),
                "rules": rules,
            }},
            "columnKind": "unicodeCodePoints",
            "invocations": [{
                "executionSuccessful": report.unreadable.is_empty(),
                "toolExecutionNotifications": notifications,
            }],
            "results": results,
        }],
    })
}

/// Text from a file inside Markdown: no markup, mentions or line ends.
fn markdown(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\n' | '\r' => out.push(' '),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '@' => out.push_str("&#64;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '#' | '!' | '~' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Rows a comment lists, and how long they may be together. GitHub refuses a
/// comment past 65,536 characters, and a quoted name can be of any length.
const COMMENT_ROWS: usize = 60;
const COMMENT_BYTES: usize = 60_000;

/// The body of a pull or merge request comment.
pub fn comment(report: &Report) -> String {
    // The first line lets a pipeline find and replace its earlier comment.
    let mut out = String::from("<!-- sqlly-check -->\n### SQLly migration check\n\n");
    let _ = writeln!(
        out,
        "{}. {}.\n",
        markdown(&engine_line(report)),
        totals(report)
    );
    let mut rows: Vec<(u8, String)> = Vec::new();
    for f in report.open() {
        let rank = match f.severity {
            Severity::Error => 0,
            Severity::Warning => 2,
            Severity::Info => 3,
        };
        let source = if f.doc.is_empty() {
            String::new()
        } else {
            format!(" [Documentation]({})", f.doc)
        };
        rows.push((
            rank,
            format!(
                "| {} | {}:{} | {} {}{source} |",
                f.severity.id(),
                markdown(&f.place.file),
                f.place.line,
                markdown(&f.message),
                markdown(&f.advice),
            ),
        ));
    }
    for n in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        rows.push((
            1,
            format!(
                "| not checked | {}:{} | {} |",
                markdown(&n.place.file),
                n.place.line,
                markdown(&n.why.message().into_fallback())
            ),
        ));
    }
    for (file, why) in &report.unreadable {
        rows.push((
            1,
            format!("| not checked | {} | {} |", markdown(file), markdown(why)),
        ));
    }
    // Stable, so rows of one kind keep the order of the files.
    rows.sort_by_key(|(rank, _)| *rank);
    if !rows.is_empty() {
        out.push_str("| | Where | What |\n| --- | --- | --- |\n");
        let mut listed = 0;
        for (_, row) in rows.iter().take(COMMENT_ROWS) {
            if out.len() + row.len() < COMMENT_BYTES {
                out.push_str(row);
                out.push('\n');
                listed += 1;
            }
        }
        if rows.len() > listed {
            let _ = writeln!(out, "\n{} more are in the job's log.", rows.len() - listed);
        }
    }
    for caveat in caveats(report) {
        let _ = writeln!(out, "\n{}", markdown(&caveat));
    }
    out
}

/// GitHub workflow commands, one annotation each.
pub fn github(report: &Report) -> String {
    let data = |text: &str| {
        text.replace('%', "%25")
            .replace('\r', "%0D")
            .replace('\n', "%0A")
    };
    let property = |text: &str| data(text).replace(':', "%3A").replace(',', "%2C");
    let mut out = String::new();
    let mut line = |kind: &str, place: &Place, title: &str, text: &str| {
        let _ = writeln!(
            out,
            "::{kind} file={},line={},endLine={},title={}::{}",
            property(&place.file),
            place.line,
            place.end_line,
            property(title),
            data(text)
        );
    };
    for f in report.open() {
        let kind = match f.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "notice",
        };
        line(kind, &f.place, f.rule, &finding_text(f));
    }
    for n in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        line(
            "warning",
            &n.place,
            NOT_CHECKED,
            &n.why.message().into_fallback(),
        );
    }
    for (file, why) in &report.unreadable {
        let _ = writeln!(
            out,
            "::error file={},title={NOT_CHECKED}::{}",
            property(file),
            data(why)
        );
    }
    out
}

/// GitLab's code quality report.
pub fn gitlab(report: &Report) -> Value {
    let mut fingerprints = Fingerprints(HashMap::new());
    let mut item = |rule: &str, severity: &str, place: &Place, text: String| {
        json!({
            "description": text,
            "check_name": rule,
            "fingerprint": fingerprints.of(rule, place),
            "severity": severity,
            "location": { "path": place.file, "lines": { "begin": place.line } },
        })
    };
    let mut out: Vec<Value> = Vec::new();
    for f in report.open() {
        let severity = match f.severity {
            Severity::Error => "critical",
            Severity::Warning => "major",
            Severity::Info => "info",
        };
        out.push(item(f.rule, severity, &f.place, finding_text(f)));
    }
    for n in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        out.push(item(
            NOT_CHECKED,
            "major",
            &n.place,
            n.why.message().into_fallback(),
        ));
    }
    for (file, why) in &report.unreadable {
        let place = Place {
            file: file.clone(),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            start: 0,
            end: 0,
            statement: String::new(),
        };
        out.push(item(
            NOT_CHECKED,
            "critical",
            &place,
            format!("The file was not checked: {why}"),
        ));
    }
    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::super::folders::Migration;
    use super::super::{Options, check};
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn report(file: &str, sql: &str) -> Report {
        let options = Options {
            db: DatabaseType::Postgres,
            version: None,
            baseline: None,
            include_down: false,
        };
        check(&options, &[Migration::plain(file, sql)])
    }

    #[test]
    fn something_unchecked_never_passes() {
        let clean = report("a.sql", "SELECT 1;");
        assert_eq!(
            verdict(&clean, Some(Severity::Info), false),
            Verdict::Passed
        );
        let unread = report("a.sql", "FROB x;");
        assert_eq!(verdict(&unread, None, false), Verdict::NotProven);
        assert_eq!(verdict(&unread, None, true), Verdict::Passed);
        let bad = report("a.sql", "DROP TABLE t; FROB x;");
        assert_eq!(verdict(&bad, Some(Severity::Error), true), Verdict::Failed);
        let mut missing = report("a.sql", "SELECT 1;");
        missing.unreadable.push(("b.sql".into(), "gone".into()));
        assert_eq!(verdict(&missing, None, false), Verdict::NotProven);
    }

    #[test]
    fn sarif_names_known_rules_and_leaves_out_what_was_accepted() {
        let sql = "-- sqlly:allow drop-table: moved\nDROP TABLE t;\nDROP TABLE t;\nDROP TABLE t;\nDO $$ $$;";
        let log = sarif(&report("db/a b.sql", sql));
        let run = &log["runs"][0];
        let results = run["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        let location = &results[0]["locations"][0]["physicalLocation"];
        assert_eq!(location["artifactLocation"]["uri"], "db/a%20b.sql");
        assert_eq!(location["region"]["startLine"], 3);
        let hash = |i: usize| results[i]["partialFingerprints"].to_string();
        assert_ne!(hash(0), hash(1));
        let ids: Vec<&Value> = run["tool"]["driver"]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["id"])
            .collect();
        assert!(results.iter().all(|r| ids.contains(&&r["ruleId"])));
    }

    /// GitHub requires every edge of a region. `endColumn` is the column after
    /// the last character, in the unit that `columnKind` names.
    #[test]
    fn sarif_regions_end_after_the_last_character() {
        let end = |sql: &str| {
            let log = sarif(&report("a.sql", sql));
            let run = &log["runs"][0];
            assert_eq!(run["columnKind"], "unicodeCodePoints");
            let region = &run["results"][0]["locations"][0]["physicalLocation"]["region"];
            let at = |edge: &str| region[edge].as_u64().unwrap();
            (
                (at("startLine"), at("startColumn")),
                (at("endLine"), at("endColumn")),
            )
        };
        let (start, plain) = end("DROP TABLE abc");
        assert_eq!((start, plain), ((1, 1), (1, 15)));
        // Three characters: nine bytes and four UTF-16 units.
        assert_eq!(end("DROP TABLE \"é😀日\"").1, (1, 17));
        // The second line is counted from its own start.
        assert_eq!(end("DROP TABLE\r\n  abc").1, (2, 6));
        // Behind other text on the line.
        let (start, last) = end("SELECT 1; DROP TABLE abc");
        assert_eq!((start, last), ((1, 11), (1, 25)));
    }

    #[test]
    fn a_hostile_name_stays_text() {
        let sql = "DROP TABLE \"x|<img src=a>`@team\";";
        let body = comment(&report("a,b:c.sql", sql));
        assert!(!body.contains("<img"));
        assert!(!body.contains("@team"));
        let annotation = github(&report("a,b:c.sql", sql));
        assert!(annotation.starts_with("::error file=a%2Cb%3Ac.sql,line=1,"));
        assert_eq!(annotation.lines().count(), 1);
    }

    #[test]
    fn a_name_cannot_give_the_runner_a_command() {
        let sql =
            "DROP TABLE \"a\n::stop-commands::x\n##[group]\u{1b}[2J\";\nFROB \"\n::warning::x\";";
        let out = text(&report("::a.sql", sql));
        assert!(
            out.lines().all(|l| !l.trim_start().starts_with("::")),
            "{out}"
        );
        assert!(!out.contains("##[") && !out.contains('\u{1b}'));
    }

    #[test]
    fn a_long_comment_is_cut_and_says_so() {
        let sql = "DROP TABLE t;\n".repeat(COMMENT_ROWS + 5);
        assert!(comment(&report("a.sql", &sql)).contains("5 more are in the job's log."));
        let sql = format!("DROP TABLE \"{}\";", "x".repeat(70_000));
        let body = comment(&report("a.sql", &sql));
        assert!(body.len() < 65_536);
        assert!(body.contains("1 more are in the job's log."));
    }

    #[test]
    fn gitlab_gets_a_list_with_unique_fingerprints() {
        let log = gitlab(&report("a.sql", "DROP TABLE t;\nDROP TABLE t;"));
        let items = log.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_ne!(items[0]["fingerprint"], items[1]["fingerprint"]);
        assert_eq!(items[0]["location"]["lines"]["begin"], 1);
    }

    #[test]
    fn text_says_what_was_not_checked() {
        let out = text(&report("a.sql", "FROB x;"));
        assert!(out.contains("a.sql:1:1: not checked"));
        assert!(out.contains("1 not checked"));
    }
}
