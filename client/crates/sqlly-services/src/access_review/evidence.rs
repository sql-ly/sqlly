//! The files an auditor gets: a readable report, spreadsheets, the queries that ran, the review
//! itself, and a manifest of SHA-256 hashes.
//!
//! The hashes show that a file changed after export. They are not a signature: someone who can
//! rewrite the files can rewrite the manifest too, so the report says to keep its hash elsewhere.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::compare::Comparison;
use super::decisions::{
    COMPLETE, completeness, current_decisions, decision_sheet_csv, flags_text, people_text, stated,
    stated_csv,
};
use super::gaps::{Acceptance, Gap};
use super::model::*;
use super::notice::{Notice, english};
use super::revoke::build_revoke_script;
use crate::report::text::html_escape;

pub const MANIFEST_NAME: &str = "manifest.json";

/// Assignment rows shown per section of the report; the spreadsheets always hold everything.
const REPORT_ROWS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceFile {
    pub name: String,
    pub contents: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidencePack {
    pub files: Vec<EvidenceFile>,
    /// Hash of the manifest: one value that stands for the whole pack.
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    format: String,
    review_id: String,
    review_name: String,
    collected_at_utc: String,
    exported_at_utc: String,
    review_content_sha256: String,
    /// How long the decision log was and how it ended: a shortened log is still a valid chain.
    decision_records: u64,
    last_decision_hash: Option<String>,
    /// The same for the limits of the review somebody accepted.
    acceptance_records: u64,
    last_acceptance_hash: Option<String>,
    files: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestEntry {
    name: String,
    bytes: u64,
    sha256: String,
}

const MANIFEST_FORMAT: &str = "sqlly-access-review-manifest";

pub fn build_evidence_pack(
    review: &AccessReview,
    comparison: Option<&Comparison>,
    baseline: Option<&AccessReview>,
    exported_at_utc: &str,
) -> EvidencePack {
    let mut files = Vec::new();
    let mut add = |name: &str, contents: String| {
        files.push(EvidenceFile {
            name: name.to_string(),
            contents,
        });
    };
    add(
        "report.html",
        report_html(review, comparison, exported_at_utc),
    );
    add("access.csv", access_csv(review));
    add("effective-access.csv", effective_csv(review));
    add("group-members.csv", groups_csv(review));
    add("decisions.csv", decision_sheet_csv(review, baseline));
    add("decision-log.csv", log_csv(review));
    if let Some(c) = comparison {
        add("changes.csv", changes_csv(c));
    }
    add("completeness.csv", completeness_csv(review));
    if !review.built_in.is_empty() {
        add("built-in-rights.csv", built_in_csv(review));
    }
    add("queries.sql", queries_sql(review));
    for (n, script) in build_revoke_script(review).into_iter().enumerate() {
        add(&format!("revoke-script-{}.sql", n + 1), script.text);
    }
    add("review.json", review.to_json());

    let manifest = Manifest {
        format: MANIFEST_FORMAT.to_string(),
        review_id: review.id.clone(),
        review_name: review.name.clone(),
        collected_at_utc: review.finished_at_utc.clone(),
        exported_at_utc: exported_at_utc.to_string(),
        review_content_sha256: review.content_sha256.clone(),
        decision_records: review.decisions.len() as u64,
        last_decision_hash: review.decisions.last().map(|d| d.hash.clone()),
        acceptance_records: review.acceptances.len() as u64,
        last_acceptance_hash: review.acceptances.last().map(|a| a.hash.clone()),
        files: files
            .iter()
            .map(|f| ManifestEntry {
                name: f.name.clone(),
                bytes: f.contents.len() as u64,
                sha256: sha256_hex(f.contents.as_bytes()),
            })
            .collect(),
    };
    let contents = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    let manifest_sha256 = sha256_hex(contents.as_bytes());
    files.push(EvidenceFile {
        name: MANIFEST_NAME.to_string(),
        contents,
    });
    EvidencePack {
        files,
        manifest_sha256,
    }
}

/// Checks a pack. `read` returns a file's bytes by name. The list holds every problem found and
/// is empty when all files match.
pub fn verify_manifest(
    manifest: &str,
    read: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> Result<Vec<String>, String> {
    let manifest: Manifest =
        serde_json::from_str(manifest).map_err(|e| format!("the manifest cannot be read: {e}"))?;
    if manifest.format != MANIFEST_FORMAT {
        return Err("this is not an access review manifest".to_string());
    }
    if manifest.files.is_empty() {
        return Err("the manifest lists no files".to_string());
    }
    let mut problems = Vec::new();
    if !manifest.files.iter().any(|f| f.name == "review.json") {
        problems.push("the manifest does not list review.json".to_string());
    }
    for file in &manifest.files {
        // Packs come from other people; a name must stay inside the pack's folder.
        let plain = !file.name.is_empty()
            && !file.name.contains(['/', '\\', ':'])
            && file.name != "."
            && file.name != "..";
        if !plain {
            problems.push(format!("{}: not a valid file name", file.name));
            continue;
        }
        match read(&file.name) {
            Err(e) => problems.push(format!("{}: {e}", file.name)),
            Ok(bytes) if sha256_hex(&bytes) != file.sha256 => {
                problems.push(format!("{}: changed since it was exported", file.name));
            }
            Ok(bytes) if file.name == "review.json" => {
                match AccessReview::from_json(&String::from_utf8_lossy(&bytes)) {
                    Err(e) => problems.push(format!("review.json: {e}")),
                    Ok((review, integrity)) => {
                        if !integrity.content_matches
                            || review.content_sha256 != manifest.review_content_sha256
                        {
                            problems.push(
                                "review.json: the collected data does not match its hash"
                                    .to_string(),
                            );
                        }
                        if !integrity.decisions_match {
                            problems
                                .push("review.json: the decision log has been altered".to_string());
                        }
                        if !integrity.acceptances_match
                            || review.acceptances.len() as u64 != manifest.acceptance_records
                            || review.acceptances.last().map(|a| &a.hash)
                                != manifest.last_acceptance_hash.as_ref()
                        {
                            problems.push(
                                "review.json: the accepted limits have been altered".to_string(),
                            );
                        }
                        let last = review.decisions.last().map(|d| &d.hash);
                        if review.decisions.len() as u64 != manifest.decision_records
                            || last != manifest.last_decision_hash.as_ref()
                        {
                            problems.push(format!(
                                "review.json: the decision log does not end where it did at export ({} decision records then, {} now)",
                                manifest.decision_records,
                                review.decisions.len()
                            ));
                        }
                    }
                }
            }
            Ok(_) => {}
        }
    }
    Ok(problems)
}

/// Whether Finder or Explorer leaves a file of this name behind when someone looks at a folder.
pub fn left_by_the_system(name: &str) -> bool {
    [".DS_Store", "Thumbs.db", "desktop.ini"]
        .iter()
        .any(|left| left.eq_ignore_ascii_case(name))
}

/// Files in an evidence folder that its manifest does not list: something added later, which no
/// hash covers. `present` holds the names of everything in the folder.
pub fn unlisted_files(manifest: &str, present: &[String]) -> Vec<String> {
    let listed: Vec<String> = serde_json::from_str::<Manifest>(manifest)
        .map(|m| m.files.into_iter().map(|f| f.name).collect())
        .unwrap_or_default();
    // macOS keeps extra attributes of `x` in `._x` on drives and in archives that cannot hold them.
    let companion = |name: &str| {
        name.strip_prefix("._")
            .is_some_and(|of| of == MANIFEST_NAME || listed.iter().any(|l| l == of))
    };
    present
        .iter()
        .filter(|name| {
            *name != MANIFEST_NAME
                && !companion(name)
                && !left_by_the_system(name)
                && !listed.contains(name)
        })
        .map(|name| format!("{name}: not listed in the manifest, so nothing vouches for it"))
        .collect()
}

fn row<const N: usize>(cells: [&str; N]) -> Vec<String> {
    cells.iter().map(|c| (*c).to_string()).collect()
}

fn access_csv(review: &AccessReview) -> String {
    let header = row([
        "key",
        "server",
        "database",
        "type",
        "principal",
        "principal_type",
        "right",
        "resource",
        "columns",
        "deny",
        "columns_excepted",
        "can_grant",
        "granted_by",
        "elevated",
        "elevated_because",
        "flags",
        "people",
        "created",
        "last_login",
        "password_changed",
        "expires",
    ]);
    let rows = review.items.iter().map(|i| {
        let f = &i.facts;
        let fact = |v: &Option<String>| v.clone().unwrap_or_default();
        vec![
            i.key.clone(),
            i.server.clone(),
            fact(&i.database),
            i.kind.code().to_string(),
            i.principal.clone(),
            i.principal_kind.code().to_string(),
            i.entitlement.clone(),
            fact(&i.resource),
            i.columns.join(", "),
            i.denied.to_string(),
            i.exception.to_string(),
            i.can_grant.to_string(),
            i.grantors.join(", "),
            i.elevation.code().to_string(),
            fact(&i.elevation_source),
            flags_text(i),
            people_text(review, i),
            fact(&f.created),
            fact(&f.last_login),
            fact(&f.password_changed),
            fact(&f.expires),
        ]
    });
    stated_csv(header, rows, &completeness(review))
}

fn built_in_csv(review: &AccessReview) -> String {
    let header = row(["server", "database", "principal", "right", "on", "deny"]);
    let rows = review.built_in.iter().map(|b| {
        vec![
            b.server.clone(),
            b.database.clone().unwrap_or_default(),
            b.principal.clone(),
            b.entitlement.clone(),
            b.resource.clone().unwrap_or_default(),
            b.denied.to_string(),
        ]
    });
    stated_csv(header, rows, &completeness(review))
}

fn effective_csv(review: &AccessReview) -> String {
    let header = row([
        "server",
        "database",
        "principal",
        "right",
        "resource",
        "columns",
        "except",
        "result",
        "through",
    ]);
    let rows = review.effective.iter().map(|e| {
        vec![
            e.server.clone(),
            e.database.clone().unwrap_or_default(),
            e.principal.clone(),
            e.entitlement.clone(),
            e.resource.clone().unwrap_or_default(),
            e.columns.join(", "),
            e.except.join(", "),
            e.verdict.to_lowercase(),
            e.via.join(" > "),
        ]
    });
    stated_csv(header, rows, &completeness(review))
}

fn groups_csv(review: &AccessReview) -> String {
    let header = row([
        "server",
        "group",
        "status",
        "source",
        "member",
        "member_type",
        "through",
        "notes",
    ]);
    let rows = review.groups.iter().flat_map(|g| {
        let base = |member: &str, kind: &str, through: String| {
            vec![
                g.server.clone(),
                g.group.clone(),
                g.status.code().to_string(),
                g.source.code().to_string(),
                member.to_string(),
                kind.to_string(),
                through,
                english(&g.notes),
            ]
        };
        if g.members.is_empty() {
            // The group still gets a row: a missing one would look like nobody asked.
            return vec![base("", "", String::new())];
        }
        g.members
            .iter()
            .map(|m| {
                let kind = match m.kind {
                    MemberKind::Person => "person",
                    MemberKind::Group => "group",
                };
                base(&m.name, kind, m.path.join(" > "))
            })
            .collect()
    });
    stated_csv(header, rows, &completeness(review))
}

fn log_csv(review: &AccessReview) -> String {
    let header = row([
        "sequence",
        "decided_at",
        "reviewer",
        "decision",
        "note",
        "key",
        "server",
        "database",
        "principal",
        "access",
        "record_hash",
    ]);
    let rows = review.decisions.iter().flat_map(|d| {
        d.items.iter().map(move |key| {
            let item = review.item(key);
            vec![
                d.sequence.to_string(),
                d.decided_at_utc.clone(),
                d.reviewer.clone(),
                d.decision.code().to_string(),
                d.note.clone(),
                key.clone(),
                item.map(|i| i.server.clone()).unwrap_or_default(),
                item.and_then(|i| i.database.clone()).unwrap_or_default(),
                item.map(|i| i.principal.clone()).unwrap_or_default(),
                item.map(AccessItem::describe).unwrap_or_default(),
                d.hash.clone(),
            ]
        })
    });
    stated_csv(header, rows, &completeness(review))
}

pub fn changes_csv(comparison: &Comparison) -> String {
    let incomplete =
        |n: &Notice| matches!(n, Notice::CurrentIncomplete | Notice::EarlierIncomplete);
    let complete = match (
        comparison.notes.iter().any(incomplete),
        comparison.open_servers().is_empty(),
    ) {
        (false, true) => COMPLETE,
        (true, true) => "no: changes may be missing",
        (false, false) => "no: another server answered",
        (true, false) => "no: changes may be missing, and another server answered",
    };
    let accepted = |n: &&Notice| matches!(n, Notice::ServerChangeAccepted { .. });
    let accepted = comparison.notes.iter().filter(accepted).cloned();
    let header = row([
        "change",
        "server",
        "database",
        "principal",
        "right_or_group",
        "resource",
        "elevated",
        "detail",
        "expected_because",
        "key",
    ]);
    let rows = comparison.changes.iter().map(|c| {
        vec![
            c.kind.code().to_string(),
            c.server.clone(),
            c.database.clone().unwrap_or_default(),
            c.principal.clone(),
            c.entitlement.clone(),
            c.resource.clone().unwrap_or_default(),
            c.elevation.code().to_string(),
            english(&c.detail),
            c.expected.clone().unwrap_or_default(),
            c.item_key.clone().unwrap_or_default(),
        ]
    });
    stated_csv(header, rows, &stated(complete, accepted))
}

fn completeness_csv(review: &AccessReview) -> String {
    let header = row(["server", "database", "state", "detail", "accepted"]);
    let gaps = review.all_gaps();
    let accepted = |which: &dyn Fn(&Gap) -> bool| {
        gaps.iter()
            .find(|g| which(g))
            .and_then(|g| review.acceptance_of(g))
            .map(accepted_by)
            .unwrap_or_default()
    };
    let scopes = review.scopes.iter().map(|s| {
        vec![
            s.server.clone(),
            s.database
                .clone()
                .unwrap_or_else(|| "(server-wide)".to_string()),
            s.state.code().to_string(),
            english(&s.reasons),
            String::new(),
        ]
    });
    let groups = review
        .groups
        .iter()
        .filter(|g| g.status != GroupStatus::Expanded)
        .map(|g| {
            vec![
                g.server.clone(),
                String::new(),
                format!("group {}", g.status.code()),
                format!("{}: {}", g.group, english(&group_reasons(&gaps, g))),
                accepted(&|x| {
                    x.server.as_ref() == Some(&g.server) && x.group.as_ref() == Some(&g.group)
                }),
            ]
        });
    let warnings = review.warnings.iter().map(|w| {
        vec![
            w.server.clone().unwrap_or_default(),
            w.database.clone().unwrap_or_default(),
            match w.level {
                WarningLevel::Incomplete => "incomplete",
                WarningLevel::MayHide => "may hide access",
                WarningLevel::NotCovered => "not covered",
                WarningLevel::Information => "information",
            }
            .to_string(),
            w.message.to_string(),
            if w.level == WarningLevel::MayHide {
                accepted(&|g| g.group.is_none() && g.reasons.first() == Some(&w.message))
            } else {
                String::new()
            },
        ]
    });
    let servers = review.accepted_servers().map(|(s, a)| {
        vec![
            s.server.clone(),
            String::new(),
            "another server".to_string(),
            format!("answered as {}, before that as {}", s.now, s.before),
            accepted_by(a),
        ]
    });
    let rows = scopes.chain(groups).chain(warnings).chain(servers);
    stated_csv(header, rows, &completeness(review))
}

/// What the limit on this group says, or the notes of a group that has none.
fn group_reasons(gaps: &[Gap], group: &GroupExpansion) -> Vec<Notice> {
    gaps.iter()
        .find(|g| {
            g.server.as_ref() == Some(&group.server) && g.group.as_ref() == Some(&group.group)
        })
        .map_or_else(|| group.notes.clone(), |g| g.reasons.clone())
}

/// `Lee on 2026-12-24T10:00:00Z: checked in the directory`.
fn accepted_by(a: &Acceptance) -> String {
    let mut text = format!("{} on {}", a.accepted_by, a.accepted_at_utc);
    if !a.reason.is_empty() {
        text.push_str(": ");
        text.push_str(&a.reason);
    }
    text
}

fn queries_sql(review: &AccessReview) -> String {
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    let mut out = String::from(
        "-- Every statement SQLly ran to collect this review, with where, when and how many rows.\n",
    );
    for (n, q) in review.queries.iter().enumerate() {
        let _ = write!(out, "\n-- Query {}\n", n + 1);
        for r in &q.runs {
            let _ = writeln!(
                out,
                "--   {} {} at {}: {}",
                one_line(&r.server),
                one_line(r.database.as_deref().unwrap_or("(connection default)")),
                r.started_at_utc,
                match &r.error {
                    Some(e) => format!("FAILED: {}", one_line(e)),
                    None => format!("{} rows", r.rows),
                }
            );
        }
        out.push_str(&q.sql);
        out.push_str(";\n");
    }
    out
}

const STYLE: &str = "body{font:14px/1.5 system-ui,sans-serif;color:#1d1d1f;background:#fff;margin:2rem auto;max-width:1100px;padding:0 1rem}h1{font-size:1.6rem;margin:0 0 .25rem}h2{font-size:1.15rem;margin:2rem 0 .5rem}table{border-collapse:collapse;width:100%;margin:.5rem 0}th,td{border:1px solid #c9c9ce;padding:.35rem .5rem;text-align:left;vertical-align:top;overflow-wrap:anywhere}th{background:#f1f1f4}.warn{border:1px solid #b3261e;background:#fdf1f0;padding:.75rem 1rem;margin:1rem 0}.mono{font-family:ui-monospace,monospace;font-size:12px;overflow-wrap:anywhere}@media print{body{margin:0;max-width:none}thead{display:table-header-group}tr{break-inside:avoid}}";

struct Html(String);

impl Html {
    fn heading(&mut self, text: &str) {
        let _ = write!(self.0, "<h2>{}</h2>", html_escape(text));
    }

    fn para(&mut self, text: &str) {
        let _ = write!(self.0, "<p>{}</p>", html_escape(text));
    }

    fn table(&mut self, headers: &[&str], rows: Vec<Vec<String>>) {
        self.0.push_str("<table><thead><tr>");
        for h in headers {
            let _ = write!(self.0, "<th scope=\"col\">{}</th>", html_escape(h));
        }
        self.0.push_str("</tr></thead><tbody>");
        for r in rows {
            self.0.push_str("<tr>");
            for c in r {
                let _ = write!(self.0, "<td>{}</td>", html_escape(&c));
            }
            self.0.push_str("</tr>");
        }
        self.0.push_str("</tbody></table>");
    }

    /// A table cut to a readable length, saying where the rest is.
    fn long_table(&mut self, headers: &[&str], mut rows: Vec<Vec<String>>, file: &str) {
        let total = rows.len();
        rows.truncate(REPORT_ROWS);
        self.table(headers, rows);
        if total > REPORT_ROWS {
            self.para(&format!(
                "Showing the first {REPORT_ROWS} of {total}. All of them are in {file}."
            ));
        }
    }
}

/// The app records its version number alone. The command line has a version of its own, so it
/// records its name with it.
fn collected_with(tool_version: &str) -> String {
    if tool_version.starts_with("sqlly-cli ") {
        tool_version.to_string()
    } else {
        format!("SQLly {tool_version}")
    }
}

fn report_html(
    review: &AccessReview,
    comparison: Option<&Comparison>,
    exported_at_utc: &str,
) -> String {
    let decisions = current_decisions(review);
    let count = |d: Decision| decisions.values().filter(|r| r.decision == d).count();
    let undecided = review.items.len() - decisions.len();
    let mut h = Html(String::new());
    let title = if review.name.is_empty() {
        "Database access review"
    } else {
        &review.name
    };
    let _ = write!(
        h.0,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{0}</title><style>{STYLE}</style></head><body><h1>{0}</h1>",
        html_escape(title)
    );
    h.para(&format!(
        "Collected {} to {} (UTC). Exported {}. {}.",
        review.started_at_utc,
        review.finished_at_utc,
        exported_at_utc,
        collected_with(&review.tool_version)
    ));

    let failed: Vec<&ScopeStatus> = review
        .scopes
        .iter()
        .filter(|s| s.state != ScopeState::Complete)
        .collect();
    let gaps = review.all_gaps();
    let group_limits = gaps.iter().any(|g| g.group.is_some());
    if review.is_incomplete() {
        h.0.push_str("<div class=\"warn\"><strong>This review is incomplete.</strong> Access may exist that is not listed here. See \u{201c}What could not be read\u{201d} and \u{201c}Limits that may hide access\u{201d}.</div>");
    }
    for server in comparison.map(Comparison::open_servers).unwrap_or_default() {
        let _ = write!(
            h.0,
            "<div class=\"warn\"><strong>Another server answered</strong>, and nobody accepted it: {}. The changes may be differences between two servers.</div>",
            html_escape(&server.describe())
        );
    }
    // An acceptance from a comparison that is not in this report is on record all the same.
    let mut elsewhere = Vec::new();
    for (server, a) in review.accepted_servers() {
        if comparison.is_none_or(|c| !server.among(&c.notes)) {
            elsewhere.push(a.of_server(server).to_string());
            continue;
        }
        let _ = write!(
            h.0,
            "<div class=\"warn\"><strong>Compared with another server.</strong> {} The changes may be differences between two servers.</div>",
            html_escape(&a.of_server(server).to_string())
        );
    }
    // Acceptances of another server stand above, with both names.
    for a in review.acceptances.iter().filter(|a| a.servers.is_empty()) {
        let _ = write!(
            h.0,
            "<div class=\"warn\"><strong>Limits accepted by {}</strong> on {}: {}. {} This review may leave out access because of them.</div>",
            html_escape(&a.accepted_by),
            html_escape(&a.accepted_at_utc),
            html_escape(&a.describe()),
            if a.reason.is_empty() {
                "No reason was given.".to_string()
            } else {
                format!("Reason: {}.", html_escape(a.reason.trim_end_matches('.')))
            }
        );
    }

    h.heading("What this review does not cover");
    h.0.push_str("<ul>");
    for w in review
        .warnings
        .iter()
        .filter(|w| w.level == WarningLevel::NotCovered)
    {
        warning_line(&mut h, w);
    }
    h.0.push_str("<li>Reviewer names were typed in; SQLly does not check who the reviewer is.</li><li>This report records what the databases returned and what reviewers decided. It is not a certification or a statement of compliance.</li></ul>");

    h.heading("Summary");
    let elevated = review.items.iter().filter(|i| i.is_elevated()).count();
    h.table(
        &["Measure", "Count"],
        vec![
            vec!["Servers".into(), review.servers.len().to_string()],
            vec![
                "Databases read".into(),
                review
                    .scopes
                    .iter()
                    .filter(|s| s.database.is_some() && s.state != ScopeState::Failed)
                    .count()
                    .to_string(),
            ],
            vec!["Access assignments".into(), review.items.len().to_string()],
            vec!["Elevated assignments".into(), elevated.to_string()],
            vec!["Keep".into(), count(Decision::Keep).to_string()],
            vec!["Revoke".into(), count(Decision::Revoke).to_string()],
            vec![
                "Needs follow-up".into(),
                count(Decision::FollowUp).to_string(),
            ],
            vec!["Not decided".into(), undecided.to_string()],
        ],
    );

    h.heading("Servers in scope");
    h.table(
        &[
            "Address",
            "Name it reports",
            "Engine",
            "Version",
            "Read as",
            "Server time (UTC)",
            "Databases read",
        ],
        review
            .servers
            .iter()
            .map(|s| {
                let read: Vec<&str> = review
                    .scopes
                    .iter()
                    .filter(|x| x.server == s.address && x.state != ScopeState::Failed)
                    .filter_map(|x| x.database.as_deref())
                    .collect();
                let or_blank = |v: &Option<String>| v.clone().unwrap_or_default();
                vec![
                    s.address.clone(),
                    s.reported_name
                        .clone()
                        .unwrap_or_else(|| "not reported".into()),
                    s.engine.display_name().to_string(),
                    format!("{} {}", or_blank(&s.version), or_blank(&s.edition))
                        .trim()
                        .to_string(),
                    or_blank(&s.collector),
                    or_blank(&s.server_time_utc),
                    if read.is_empty() {
                        "server-wide".into()
                    } else {
                        read.join(", ")
                    },
                ]
            })
            .collect(),
    );

    h.heading("What could not be read");
    let incomplete: Vec<&ReviewWarning> = review
        .warnings
        .iter()
        .filter(|w| w.level == WarningLevel::Incomplete)
        .collect();
    if failed.is_empty() && incomplete.is_empty() {
        h.para(if review.groups.is_empty() || group_limits {
            "Every server and database in scope was read."
        } else {
            "Every server, database and directory group in scope was read."
        });
    } else {
        let mut rows: Vec<Vec<String>> = failed
            .iter()
            .map(|s| {
                vec![
                    s.server.clone(),
                    s.database.clone().unwrap_or_else(|| "server-wide".into()),
                    s.state.code().into(),
                    english(&s.reasons),
                ]
            })
            .collect();
        rows.extend(incomplete.iter().map(|w| {
            vec![
                w.server.clone().unwrap_or_default(),
                w.database.clone().unwrap_or_default(),
                "incomplete".into(),
                w.message.to_string(),
            ]
        }));
        h.long_table(
            &["Server", "What", "State", "Why"],
            rows,
            "completeness.csv",
        );
    }

    if !gaps.is_empty() {
        h.heading("Limits that may hide access");
        h.long_table(
            &["Where", "Limit", "How to close it", "Accepted by"],
            gaps.iter().map(|g| gap_row(review, g)).collect(),
            "completeness.csv",
        );
    }

    let notes: Vec<&ReviewWarning> = review
        .warnings
        .iter()
        .filter(|w| w.level == WarningLevel::Information)
        .collect();
    if !notes.is_empty() || !elsewhere.is_empty() {
        h.heading("Notes about this review");
        h.0.push_str("<ul>");
        for w in notes {
            warning_line(&mut h, w);
        }
        for a in elsewhere {
            let _ = write!(
                h.0,
                "<li>From a comparison that is not in this report: {}</li>",
                html_escape(&a)
            );
        }
        h.0.push_str("</ul>");
    }

    if let Some(c) = comparison {
        h.heading("Changes since the earlier review");
        h.para(&format!(
            "Compared with \u{201c}{}\u{201d}, collected {} (content SHA-256 {}). {} assignments are unchanged.",
            c.baseline.name, c.baseline.finished_at_utc, c.baseline.content_sha256, c.unchanged
        ));
        for note in &c.notes {
            h.para(&note.to_string());
        }
        if c.changes.is_empty() {
            h.para(
                &c.no_changes_but(review)
                    .map_or_else(|| "No changes.".to_string(), |n| n.to_string()),
            );
        } else {
            h.long_table(
                &[
                    "Change",
                    "Server",
                    "Database",
                    "Account",
                    "Right or group",
                    "On",
                    "Elevated",
                    "Detail",
                    "Expected because",
                ],
                c.changes
                    .iter()
                    .map(|x| {
                        vec![
                            x.kind.code().replace('_', " "),
                            x.server.clone(),
                            x.database.clone().unwrap_or_default(),
                            x.principal.clone(),
                            x.entitlement.clone(),
                            x.resource.clone().unwrap_or_default(),
                            x.elevation.code().into(),
                            english(&x.detail),
                            x.expected.clone().unwrap_or_default(),
                        ]
                    })
                    .collect(),
                "changes.csv",
            );
        }
        let outstanding: Vec<Vec<String>> = c
            .outstanding_revokes
            .iter()
            .filter_map(|k| review.item(k))
            .map(|i| {
                vec![
                    i.server.clone(),
                    i.database.clone().unwrap_or_default(),
                    i.principal.clone(),
                    i.describe(),
                ]
            })
            .collect();
        if !outstanding.is_empty() {
            h.heading("Marked for revoking last time and still present");
            h.long_table(
                &["Server", "Database", "Account", "Access"],
                outstanding,
                "decisions.csv",
            );
        }
    }

    let own = own_access_decisions(review);
    if !own.is_empty() {
        h.heading("Reviewers who decided on their own access");
        h.para("These names match. Consider asking someone else to confirm the decisions.");
        h.long_table(
            &["Reviewer", "Account", "Access", "Decision"],
            own,
            "decision-log.csv",
        );
    }

    h.heading("Elevated access");
    let mut rows: Vec<&AccessItem> = review.items.iter().filter(|i| i.is_elevated()).collect();
    rows.sort_by_key(|i| std::cmp::Reverse(i.elevation));
    if rows.is_empty() {
        h.para("None found.");
    } else {
        h.long_table(
            ASSIGNMENT_HEADERS,
            assignment_rows(review, &rows),
            "access.csv",
        );
    }

    h.heading("People behind directory groups");
    if review.groups.is_empty() {
        h.para("No directory groups hold access.");
    } else {
        h.long_table(
            &["Server", "Group", "State", "Source", "People"],
            review
                .groups
                .iter()
                .map(|g| {
                    let people: Vec<&str> = g.people().map(|m| m.name.as_str()).collect();
                    vec![
                        g.server.clone(),
                        g.group.clone(),
                        g.status.code().replace('_', " "),
                        g.source.code().replace('_', " "),
                        match (people.is_empty(), g.status) {
                            (true, GroupStatus::Expanded) => "no members".into(),
                            (true, _) => "not known".into(),
                            (false, GroupStatus::Partial) => {
                                format!("{}; others could not be read", people.join(", "))
                            }
                            (false, _) => people.join(", "),
                        },
                    ]
                })
                .collect(),
            "group-members.csv",
        );
    }

    h.heading("All access assignments");
    let all: Vec<&AccessItem> = review.items.iter().collect();
    h.long_table(
        ASSIGNMENT_HEADERS,
        assignment_rows(review, &all),
        "access.csv",
    );

    h.heading("Checking these files");
    let _ = write!(
        h.0,
        "<p>Content SHA-256 of the collected data:</p><p class=\"mono\">{}</p>",
        html_escape(&review.content_sha256)
    );
    h.para("manifest.json lists a SHA-256 hash for every file here. Keep the hash of manifest.json somewhere else, such as the ticket for this review: anyone able to change these files could also rewrite the manifest. Without that hash, matching files only show that nothing was changed by accident. queries.sql holds every statement that was run.");
    h.0.push_str("</body></html>\n");
    h.0
}

fn warning_line(h: &mut Html, w: &ReviewWarning) {
    let place = [w.server.as_deref(), w.database.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" / ");
    let place = if place.is_empty() {
        place
    } else {
        format!("{place}: ")
    };
    let line = html_escape(&format!("{place}{}", w.message)).to_string();
    let _ = write!(h.0, "<li>{line}</li>");
}

fn gap_row(review: &AccessReview, gap: &Gap) -> Vec<String> {
    vec![
        gap.place(),
        english(&gap.reasons),
        gap.kind.way_out().to_string(),
        review
            .acceptance_of(gap)
            .map_or_else(|| "nobody".to_string(), accepted_by),
    ]
}

const ASSIGNMENT_HEADERS: &[&str] = &[
    "Server", "Database", "Account", "Access", "Elevated", "Flags", "People", "Decision",
    "Reviewer", "Note",
];

fn assignment_rows(review: &AccessReview, items: &[&AccessItem]) -> Vec<Vec<String>> {
    let decisions = current_decisions(review);
    items
        .iter()
        .map(|i| {
            let d = decisions.get(&i.key);
            vec![
                i.server.clone(),
                i.database.clone().unwrap_or_else(|| "server-wide".into()),
                i.principal.clone(),
                i.describe(),
                match (&i.elevation_source, i.denied) {
                    (_, true) => String::new(),
                    (Some(source), _) => format!("{} ({source})", i.elevation.code()),
                    (None, _) => i.elevation.code().into(),
                },
                flags_text(i).replace('_', " "),
                people_text(review, i),
                d.map_or_else(
                    || "not decided".into(),
                    |d| d.decision.code().replace('_', " "),
                ),
                d.map(|d| d.reviewer.clone()).unwrap_or_default(),
                d.map(|d| d.note.clone()).unwrap_or_default(),
            ]
        })
        .collect()
}

/// Decisions where the reviewer's name matches the account, or someone in the group.
fn own_access_decisions(review: &AccessReview) -> Vec<Vec<String>> {
    let decisions = current_decisions(review);
    review
        .items
        .iter()
        .filter_map(|i| {
            let d = decisions.get(&i.key)?;
            let own = same_account(&i.principal, &d.reviewer)
                || review
                    .group(&i.server, &i.principal)
                    .is_some_and(|g| g.people().any(|m| same_account(&m.name, &d.reviewer)));
            own.then(|| {
                vec![
                    d.reviewer.clone(),
                    i.principal.clone(),
                    i.describe(),
                    d.decision.code().replace('_', " "),
                ]
            })
        })
        .collect()
}
