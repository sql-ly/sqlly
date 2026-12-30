//! `sqlly-cli access-review …`: collect, compare and document who can reach what.
//!
//! Exit codes for schedulers and CI: 0 no access was added or widened in the rows
//! compared, and nothing was unclear about the rows that are gone. 4 an unexpected change, 5 something
//! could not be read or may be hidden and nobody accepted that. 4 wins when both apply; `--json`
//! always reports both.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_services::access_review::{
    Acceptance, AccessReview, ChangeKind, CollectError, CollectOptions, CollectTarget, Comparison,
    DatabaseChoice, ExpectedChange, GapKind, MANIFEST_NAME, ReviewWarning, ScopeState,
    WarningLevel, accept_gaps, apply_decision_sheet, build_evidence_pack, build_revoke_script,
    collect, compare_reviews, decision_sheet_csv, english, left_by_the_system, open_unread_groups,
    parse_expected_changes, parse_group_file, similar_groups, unlisted_files, verify_manifest,
};
use sqlly_services::private_file;
use sqlly_services::query::QueryExecutor;
use sqlly_services::security_simulator::CancelToken;

use crate::agent::connections::{load_store, resolve_connection, store_path};
use crate::agent::{CliError, ExitCode, emit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// An account that gained power, or a DENY or closed column that no longer holds someone back.
    Escalated,
    /// Any other access that was not there before.
    Added,
    /// A person who joined a directory group that holds access.
    MemberAdded,
    /// A grant that is gone while the review has a hint of access another way.
    StillHasAccess,
    /// Access marked for revoking in the earlier review that is still there.
    NotRevoked,
    /// Any other grant that is gone. This does not say what the account can still do.
    Removed,
    MemberRemoved,
    /// Report changes but never exit with 4.
    None,
}

#[derive(Debug, Clone, Args)]
pub struct CompareArgs {
    /// Changes that make the command exit with 4.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "escalated,added,member-added,still-has-access,not-revoked"
    )]
    pub fail_on: Vec<FailOn>,
    /// CSV of approved changes: server,database,principal,entitlement,resource,reason,expires,change.
    /// change is added (the default), escalated, member_added,
    /// still_has_access, removed or member_removed.
    #[arg(long)]
    pub expected: Option<PathBuf>,
    /// Write the changes to this CSV file. An existing file needs --force.
    #[arg(long)]
    pub changes: Option<PathBuf>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AccessReviewAction {
    /// Read who has access on one or more servers and save it as a review file. Runs only reads.
    #[command(group(clap::ArgGroup::new("accepting").args(["accept", "accept_unread_group"]).multiple(true)))]
    Collect {
        /// Saved connection name or id. Repeat for more servers.
        #[arg(long, required = true)]
        connection: Vec<String>,
        /// Only these databases. Without it, every database the login can open.
        #[arg(long)]
        database: Vec<String>,
        /// Name of the review, for example "2026 Q4".
        #[arg(long)]
        name: String,
        /// Review file to write.
        #[arg(long)]
        output: PathBuf,
        /// Replace the output file and the --changes file if they exist.
        #[arg(long)]
        force: bool,
        /// CSV of directory group members (group,member,member_type), used instead of asking the server.
        #[arg(long)]
        groups: Option<PathBuf>,
        /// Leave out the server's own databases, such as master and msdb, or postgres and template1.
        /// Access given there is then not listed.
        #[arg(long, conflicts_with = "database")]
        skip_system_databases: bool,
        /// Accept limits that may hide access, so that they no longer end in exit code 5:
        /// unverified-groups, system-databases, azure-server-level, unlisted-rights. Applies to this
        /// run only and is recorded in the review with the name given.
        #[arg(long, value_delimiter = ',', value_parser = parse_gap_kind, requires = "accepted_by")]
        accept: Vec<GapKind>,
        /// Accept one directory group whose members cannot be read, written as the output shows it:
        /// "SERVER / GROUP", in the same case. Repeat for more. Any other unread group still ends in exit
        /// code 5.
        #[arg(long, value_name = "SERVER / GROUP", requires = "accepted_by")]
        accept_unread_group: Vec<String>,
        /// Who accepts those limits.
        #[arg(long, requires = "accepting")]
        accepted_by: Option<String>,
        /// Why they are acceptable. Shown in the report.
        #[arg(long, requires = "accepting", default_value = "")]
        accept_reason: String,
        /// Flag accounts with no sign-in for this many days, where the server reports it.
        #[arg(long, default_value_t = 90)]
        stale_days: u32,
        /// Earlier review file to compare with.
        #[arg(long)]
        baseline: Option<PathBuf>,
        #[command(flatten)]
        compare: CompareArgs,
    },
    /// Show which rows changed between two review files. This does not say who can still get in.
    ///
    /// Exit code 0: no access was added or widened in the rows compared, and SQLly found nothing
    /// unclear about the rows that are gone. It is not proof that a person lost access.
    ///
    /// Row security policies are compared by what they say. The code of functions a policy calls is
    /// not followed.
    Compare {
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        current: PathBuf,
        /// Replace the --changes file if it exists.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        compare: CompareArgs,
    },
    /// List what one person can reach, including through directory groups.
    Who {
        #[arg(long)]
        review: PathBuf,
        #[arg(long)]
        person: String,
    },
    /// Write a spreadsheet for reviewers to fill in: keep, revoke or follow_up.
    ExportDecisions {
        #[arg(long)]
        review: PathBuf,
        /// Earlier review, to show last time's decisions beside each row.
        #[arg(long)]
        baseline: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Add a filled-in spreadsheet's decisions to the review file. One bad row stops the import.
    ImportDecisions {
        #[arg(long)]
        review: PathBuf,
        #[arg(long)]
        sheet: PathBuf,
        /// Used for rows whose reviewer column is blank.
        #[arg(long, default_value = "")]
        reviewer: String,
        /// Also record reviewers and notes that differ from the ones on record only in a way a
        /// spreadsheet program changes by itself, such as 00123 to 123.
        #[arg(long)]
        take_changed_notes: bool,
    },
    /// Write the evidence files into a new folder.
    Evidence {
        #[arg(long)]
        review: PathBuf,
        #[arg(long)]
        baseline: Option<PathBuf>,
        #[arg(long)]
        expected: Option<PathBuf>,
        /// Folder to create. It must be new or empty.
        #[arg(long)]
        output: PathBuf,
    },
    /// Print the statements for everything marked revoke, as comments. A person checks and runs them.
    RevokeScript {
        #[arg(long)]
        review: PathBuf,
        /// Write to this file instead of printing.
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// Check that a review file or an evidence folder has not changed since it was written.
    Verify {
        /// A review file, or a folder holding manifest.json.
        path: PathBuf,
        /// Expected SHA-256 of manifest.json, from wherever you kept it.
        #[arg(long)]
        manifest_sha256: Option<String>,
    },
}

fn parse_gap_kind(raw: &str) -> Result<GapKind, String> {
    match GapKind::parse(raw) {
        Some(GapKind::UnreadGroups) => Err(
            "name each group you accept instead, as the output shows it: --accept-unread-group \"SERVER / GROUP\""
                .to_string(),
        ),
        Some(GapKind::OtherServer) => Err(
            "accept another server in the app: open both reviews and use the Evidence page".to_string(),
        ),
        Some(kind) => Ok(kind),
        None => {
            let known: Vec<&str> = GapKind::ALL
                .iter()
                .filter(|k| !matches!(k, GapKind::UnreadGroups | GapKind::OtherServer))
                .map(|k| k.code())
                .collect();
            Err(format!("use one of {}", known.join(", ")))
        }
    }
}

struct Outcome {
    text: String,
    /// The text is a file somebody may redirect, so it must stay as it is.
    is_file: bool,
    data: Value,
    exit: ExitCode,
}

impl Outcome {
    fn ok(text: impl Into<String>, data: Value) -> Self {
        Self {
            text: text.into(),
            is_file: false,
            data,
            exit: ExitCode::Ok,
        }
    }
}

pub async fn dispatch(action: &AccessReviewAction, json_envelope: bool) -> ExitCode {
    let services = sqlly_services::Services::new();
    match run(action, services.queries.as_ref()).await {
        Ok(outcome) => {
            let text = if outcome.is_file && !std::io::stdout().is_terminal() {
                outcome.text
            } else {
                visible_lines(&outcome.text)
            };
            match emit(json_envelope, Some(text), Ok(outcome.data)) {
                ExitCode::Ok => outcome.exit,
                failed => failed,
            }
        }
        Err(mut err) => {
            if !json_envelope {
                err.body.message = visible_lines(&err.body.message);
            }
            emit(json_envelope, None, Err(err))
        }
    }
}

/// One line with every character spelled out that a terminal would act on. Whoever may create an
/// account chooses its name, and that name must not hide or forge a line of the report.
fn visible(line: &str) -> String {
    let acts = |c: char| {
        c.is_control()
            // Line breaks, and marks that change the direction of the text after them.
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if acts(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The same for text that has lines of its own.
fn visible_lines(text: &str) -> String {
    text.split('\n').map(visible).collect::<Vec<_>>().join("\n")
}

fn joined(lines: &[String]) -> String {
    let lines: Vec<String> = lines.iter().map(|l| visible(l)).collect();
    lines.join("\n")
}

fn read_text(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path)
        .map_err(|e| CliError::io(format!("cannot read {}: {e}", path.display())))
}

/// Reads a review, refusing one whose data no longer matches its hash.
fn read_review(path: &Path) -> Result<AccessReview, CliError> {
    let (review, integrity) = AccessReview::from_json(&read_text(path)?)
        .map_err(|e| CliError::usage(format!("{}: {e}", path.display())))?;
    if !integrity.is_intact() {
        return Err(CliError::usage(format!(
            "{} was changed after it was written; run `access-review verify` on it for details",
            path.display()
        )));
    }
    Ok(review)
}

/// Readable only by this user: a review lists every account.
fn write_private(path: &Path, contents: &str, replace: bool) -> Result<(), CliError> {
    use std::io::ErrorKind;
    private_file::write_private(path, contents.as_bytes(), replace).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists if !replace => CliError::usage(format!(
            "{} already exists; choose another name or pass --force",
            path.display()
        )),
        ErrorKind::InvalidInput => {
            CliError::usage(format!("{} is not a file name", path.display()))
        }
        _ => CliError::io(format!("cannot write {}: {e}", path.display())),
    })
}

/// Found before any server is read, not after an hour of reading.
fn refuse_existing(path: &Path, force: bool) -> Result<(), CliError> {
    if !force && path.exists() {
        return Err(CliError::usage(format!(
            "{} already exists; choose another name or pass --force",
            path.display()
        )));
    }
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn read_expected(path: Option<&Path>) -> Result<Vec<ExpectedChange>, CliError> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    parse_expected_changes(&read_text(path)?)
        .map_err(|e| CliError::usage(format!("{}: {e}", path.display())))
}

fn compare_files(
    baseline: &AccessReview,
    current: &AccessReview,
    expected: &[ExpectedChange],
) -> Comparison {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    compare_reviews(baseline, current, expected, &today)
}

fn fail_kinds(fail_on: &[FailOn]) -> Vec<ChangeKind> {
    if fail_on.contains(&FailOn::None) {
        return Vec::new();
    }
    fail_on
        .iter()
        .filter_map(|f| match f {
            FailOn::Escalated => Some(ChangeKind::Escalated),
            FailOn::Added => Some(ChangeKind::Added),
            FailOn::MemberAdded => Some(ChangeKind::MemberAdded),
            FailOn::Removed => Some(ChangeKind::Removed),
            FailOn::MemberRemoved => Some(ChangeKind::MemberRemoved),
            FailOn::StillHasAccess => Some(ChangeKind::AccessStays),
            // Not a change: `verdict` looks at it.
            FailOn::NotRevoked | FailOn::None => None,
        })
        .collect()
}

fn placed(w: &ReviewWarning) -> String {
    let place: Vec<&str> = [w.server.as_deref(), w.database.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    match place.is_empty() {
        true => w.message.to_string(),
        false => format!("{}: {}", place.join(" "), w.message),
    }
}

fn warnings(review: &AccessReview, level: WarningLevel) -> Vec<String> {
    review
        .warnings
        .iter()
        .filter(|w| w.level == level)
        .map(placed)
        .collect()
}

/// What could not be read, one line each.
fn gaps(review: &AccessReview) -> Vec<String> {
    let scopes = review
        .scopes
        .iter()
        .filter(|s| s.state != ScopeState::Complete)
        .map(|s| {
            format!(
                "{} {}: {}. {}",
                s.server,
                s.database.as_deref().unwrap_or("(server-wide)"),
                s.state.code(),
                english(&s.reasons)
            )
        });
    let warnings = warnings(review, WarningLevel::Incomplete);
    scopes.chain(warnings).collect()
}

/// Limits that may hide access and that nobody accepted, with how to close or accept each.
fn open_gaps(review: &AccessReview) -> Vec<String> {
    review
        .open_gaps()
        .iter()
        .map(|g| {
            format!(
                "[{}] {}: {} {}",
                g.kind.code(),
                g.place(),
                english(&g.reasons),
                g.kind.way_out()
            )
        })
        .collect()
}

/// For commands that do their work and exit 0 whatever the review is like: the text has to say
/// that it is incomplete, or that another server was accepted for it.
fn if_limited(review: &AccessReview) -> String {
    let mut text = String::new();
    if review.is_incomplete() {
        text.push_str("\nThis review is incomplete: something could not be read, so access may be missing from it.");
    }
    for line in accepted_servers(review) {
        text.push('\n');
        text.push_str(&visible(&line));
    }
    text
}

fn accepted_servers(review: &AccessReview) -> Vec<String> {
    (review.acceptances.iter())
        .filter(|a| !a.servers.is_empty())
        .map(Acceptance::line)
        .collect()
}

/// The options that accept every limit still open. Unread groups go by name.
fn accept_flags(review: &AccessReview) -> String {
    let open = review.open_gaps();
    let mut kinds: Vec<&str> = open
        .iter()
        .filter(|g| g.kind != GapKind::UnreadGroups)
        .map(|g| g.kind.code())
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    let mut flags = Vec::new();
    if !kinds.is_empty() {
        flags.push(format!("--accept {}", kinds.join(",")));
    }
    flags.extend(
        open.iter()
            .filter(|g| g.kind == GapKind::UnreadGroups)
            .map(|g| format!("--accept-unread-group \"{}\"", g.place())),
    );
    flags.join(" ")
}

/// The exit contract, in one place for `collect` and `compare`.
fn verdict(
    review: &AccessReview,
    comparison: Option<&Comparison>,
    fail_on: &[FailOn],
) -> (ExitCode, usize) {
    let unexpected = comparison.map_or(0, |c| c.unexpected(&fail_kinds(fail_on)).len());
    let not_revoked = comparison.is_some_and(|c| !c.outstanding_revokes.is_empty())
        && fail_on.contains(&FailOn::NotRevoked)
        && !fail_on.contains(&FailOn::None);
    let exit = if unexpected > 0 || not_revoked {
        ExitCode::AssertionFailed
    } else if review.is_incomplete() || comparison.is_some_and(|c| c.has_unconfirmed(review)) {
        ExitCode::NotProven
    } else {
        ExitCode::Ok
    };
    (exit, unexpected)
}

fn report(
    review: &AccessReview,
    comparison: Option<&Comparison>,
    args: &CompareArgs,
    force: bool,
) -> Result<Outcome, CliError> {
    let (exit, unexpected) = verdict(review, comparison, &args.fail_on);
    let elevated = review.items.iter().filter(|i| i.is_elevated()).count();
    let (gaps, open) = (gaps(review), open_gaps(review));
    let not_covered = warnings(review, WarningLevel::NotCovered);
    let about = warnings(review, WarningLevel::Information);
    let mut lines = vec![format!(
        "{}: {} access assignments on {} server(s), {elevated} elevated.",
        review.name,
        review.items.len(),
        review.servers.len()
    )];
    if !not_covered.is_empty() {
        lines.push("What this review does not cover:".to_string());
        lines.extend(not_covered.iter().map(|n| format!("  {n}")));
    }
    if !about.is_empty() {
        lines.push("Notes about this review:".to_string());
        lines.extend(about.iter().map(|n| format!("  {n}")));
    }
    if let Some(c) = comparison {
        for kind in ChangeKind::ALL {
            let n = c.count(kind);
            if n > 0 {
                lines.push(format!("{}: {n}", kind.code().replace('_', " ")));
            }
        }
        if c.changes.is_empty() {
            let but = c.no_changes_but(review);
            lines.push(but.map_or_else(|| "No changes.".to_string(), |n| n.to_string()));
        }
        for x in &c.changes {
            let named = |kind: ChangeKind| kind.code().replace('_', " ");
            let counts = if x.counts_as() == x.kind {
                String::new()
            } else {
                format!(", counts as {}", named(x.counts_as()))
            };
            lines.push(format!(
                "  [{}{counts}] {} {}: {} {}{}{}{}",
                named(x.kind),
                x.server,
                x.database.as_deref().unwrap_or("(server-wide)"),
                x.principal,
                x.entitlement,
                x.resource
                    .as_deref()
                    .map(|r| format!(" on {r}"))
                    .unwrap_or_default(),
                x.expected
                    .as_deref()
                    .map(|r| format!(" (expected: {r})"))
                    .unwrap_or_default(),
                if x.detail.is_empty() {
                    String::new()
                } else {
                    format!(". {}", english(&x.detail))
                },
            ));
        }
        if !c.outstanding_revokes.is_empty() {
            lines.push(format!(
                "Marked for revoking last time and still there: {}",
                c.outstanding_revokes.len()
            ));
            for i in c.outstanding_revokes.iter().filter_map(|k| review.item(k)) {
                lines.push(format!(
                    "  [not revoked] {} {}: {} {}",
                    i.server,
                    i.database.as_deref().unwrap_or("(server-wide)"),
                    i.principal,
                    i.describe()
                ));
            }
        }
        lines.extend(c.notes.iter().map(|n| format!("note: {n}")));
        lines.push(format!("{unexpected} unexpected change(s)."));
        if let Some(path) = &args.changes {
            write_private(path, &sqlly_services::access_review::changes_csv(c), force)?;
        }
    }
    if !gaps.is_empty() {
        lines.push("Incomplete: access may exist that is not listed.".to_string());
        lines.extend(gaps.iter().map(|g| format!("  {g}")));
    }
    if !open.is_empty() {
        lines.push("Limits that may hide access:".to_string());
        lines.extend(open.iter().map(|g| format!("  {g}")));
        lines.push(format!(
            "  To accept them for this review instead, collect with: {} --accepted-by \"YOUR NAME\"",
            accept_flags(review)
        ));
    }
    if comparison.is_some_and(|c| !c.open_servers().is_empty()) {
        lines.push(
            "To accept another server for this review, open both reviews in SQLly, use the Evidence page and save the review file again."
                .to_string(),
        );
    }
    lines.extend(review.acceptances.iter().map(|a| {
        let here = comparison.is_none_or(|c| c.concerns(a));
        let other = if here {
            ""
        } else {
            " (not about this comparison)"
        };
        format!("{}{other}", a.line())
    }));
    // An accepted group is still one nobody could look into, so it is named every time.
    let accepted_groups: Vec<String> = review
        .all_gaps()
        .iter()
        .filter(|g| g.kind == GapKind::UnreadGroups && review.acceptance_of(g).is_some())
        .map(|g| format!("{}: {}", g.place(), english(&g.reasons)))
        .collect();
    lines.extend(accepted_groups.iter().map(|g| format!("  {g}")));
    let data = json!({
        "review_id": review.id,
        "name": review.name,
        "collected_at_utc": review.finished_at_utc,
        "content_sha256": review.content_sha256,
        "assignments": review.items.len(),
        "elevated": elevated,
        "incomplete": review.is_incomplete(),
        "not_read": gaps,
        "may_hide_access": open,
        "accepted": review.acceptances,
        "accepted_unread_groups": accepted_groups,
        "not_covered": not_covered,
        "notes": about,
        "unexpected_changes": unexpected,
        "comparison": comparison,
        "exit_code": exit as i32,
    });
    Ok(Outcome {
        text: joined(&lines),
        is_file: false,
        data,
        exit,
    })
}

async fn run(
    action: &AccessReviewAction,
    executor: &dyn QueryExecutor,
) -> Result<Outcome, CliError> {
    match action {
        AccessReviewAction::Collect {
            connection,
            database,
            name,
            output,
            force,
            groups,
            skip_system_databases,
            accept,
            accept_unread_group,
            accepted_by,
            accept_reason,
            stale_days,
            baseline,
            compare,
        } => {
            // Everything that can be wrong with the arguments is found before the servers are read.
            if accepted_by.as_deref().is_some_and(|n| n.trim().is_empty()) {
                return Err(CliError::usage("--accepted-by needs a name"));
            }
            refuse_existing(output, *force)?;
            if let Some(changes) = &compare.changes {
                refuse_existing(changes, *force)?;
                if changes == output {
                    return Err(CliError::usage(
                        "--changes and --output must be different files",
                    ));
                }
            }
            let imported_groups = groups
                .as_deref()
                .map(|p| {
                    parse_group_file(&read_text(p)?)
                        .map_err(|e| CliError::usage(format!("{}: {e}", p.display())))
                })
                .transpose()?;
            let earlier = baseline.as_deref().map(read_review).transpose()?;
            let expected = read_expected(compare.expected.as_deref())?;
            let store = load_store(&store_path())?;
            let mut targets = Vec::new();
            for name in connection {
                let profile = resolve_connection(&store, name)?;
                // Better now than as a server that could not be read.
                sqlly_core::saved_tunnel::saved_tunnel(&profile)
                    .map_err(|e| CliError::usage(format!("{}: {e}", profile.name)))?;
                targets.push(CollectTarget {
                    profile,
                    databases: if database.is_empty() {
                        DatabaseChoice::All
                    } else {
                        DatabaseChoice::Named(database.clone())
                    },
                });
            }
            let options = CollectOptions {
                name: name.clone(),
                skip_system_databases: *skip_system_databases,
                stale_after_days: *stale_days,
                imported_groups,
                tool_version: concat!("sqlly-cli ", env!("CARGO_PKG_VERSION")).to_string(),
            };
            let cancel = CancelToken::new();
            let on_signal = cancel.clone();
            let signal = tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    on_signal.cancel();
                }
            });
            let collected = collect(executor, &targets, &options, &cancel, &|p| {
                let database = p.database.as_deref().unwrap_or("");
                let line = format!("[{}/{}] {} {database}", p.done, p.total, p.server);
                eprintln!("{}", visible(&line));
            })
            .await;
            signal.abort();
            let mut review = match collected {
                Ok(review) => review,
                Err(CollectError::Cancelled) => {
                    let mut e =
                        CliError::cancelled("collection was cancelled; nothing was written");
                    e.exit = ExitCode::Cancelled;
                    return Err(e);
                }
                Err(e) => return Err(CliError::usage(e.to_string())),
            };
            let mut unused: Vec<String> = Vec::new();
            let mut not_accepted = Vec::new();
            if let Some(who) = accepted_by {
                let unread = open_unread_groups(&review);
                // Only what this run found counts; a baseline's acceptances stay with the baseline.
                let recorded = accept_gaps(
                    &mut review,
                    accept,
                    accept_unread_group,
                    who,
                    accept_reason,
                    &now(),
                )
                .unwrap_or_default();
                unused.extend(
                    accept
                        .iter()
                        .filter(|k| !recorded.contains(k))
                        .map(|k| k.code().to_string()),
                );
                for name in accept_unread_group.iter().filter(|g| !unread.contains(g)) {
                    unused.push(name.clone());
                    let mut line = format!(
                        "Nothing accepted for {name}: no unread group in this review has exactly this name."
                    );
                    for near in similar_groups(name, &unread) {
                        line.push_str(&format!(
                            " There is one written \"{near}\", which is not accepted."
                        ));
                    }
                    not_accepted.push(line);
                }
            }
            let comparison = earlier
                .as_ref()
                .map(|b| compare_files(b, &review, &expected));
            review.baseline = comparison.as_ref().map(|c| c.baseline.clone());
            write_private(output, &review.to_json(), *force)?;
            let mut outcome =
                report(&review, comparison.as_ref(), compare, *force).map_err(|mut e| {
                    e.body.message = format!(
                        "{}\nThe review itself was saved to {}",
                        e.body.message,
                        output.display()
                    );
                    e
                })?;
            if !unused.is_empty() {
                let mut lines = Vec::new();
                lines.extend(
                    unused
                        .iter()
                        .filter(|u| GapKind::parse(u).is_some())
                        .map(|u| {
                            format!("Nothing to accept for {u}: this review has no such limit.")
                        }),
                );
                lines.extend(not_accepted);
                outcome.text = format!("{}\n{}", outcome.text, joined(&lines));
                outcome.data["accept_unused"] = json!(unused);
            }
            outcome.text = format!("{}\nSaved {}", outcome.text, output.display());
            Ok(outcome)
        }
        AccessReviewAction::Compare {
            baseline,
            current,
            force,
            compare,
        } => {
            if let Some(changes) = &compare.changes {
                refuse_existing(changes, *force)?;
            }
            let (before, after) = (read_review(baseline)?, read_review(current)?);
            let expected = read_expected(compare.expected.as_deref())?;
            let comparison = compare_files(&before, &after, &expected);
            report(&after, Some(&comparison), compare, *force)
        }
        AccessReviewAction::Who { review, person } => {
            let review = read_review(review)?;
            let (access, unread) = review.access_for_person(person);
            let mut lines: Vec<String> = access
                .iter()
                .map(|a| {
                    format!(
                        "{} {}: {}{}{} ({}) through {}",
                        a.server,
                        a.database.as_deref().unwrap_or("(server-wide)"),
                        a.entitlement,
                        a.resource
                            .as_deref()
                            .map(|r| format!(" on {r}"))
                            .unwrap_or_default(),
                        a.columns_text(),
                        a.verdict.to_lowercase(),
                        a.via.join(" > ")
                    )
                })
                .collect();
            if lines.is_empty() {
                lines.push(format!("No access found for {person}."));
            }
            if !unread.is_empty() {
                lines.push(format!(
                    "{person} may also have access through groups that may not be fully listed: {}",
                    unread.join(", ")
                ));
            }
            if review.is_incomplete() {
                lines.push("This review is incomplete, so there may be more.".to_string());
            }
            lines.extend(accepted_servers(&review));
            // A group that was not read makes the review incomplete; one accepted as it is does not.
            let exit = if !review.is_incomplete() {
                ExitCode::Ok
            } else {
                ExitCode::NotProven
            };
            Ok(Outcome {
                text: joined(&lines),
                is_file: false,
                data: json!({
                    "person": person,
                    "access": access,
                    "groups_not_read": unread,
                    "incomplete": review.is_incomplete(),
                    "accepted": review.acceptances,
                }),
                exit,
            })
        }
        AccessReviewAction::ExportDecisions {
            review,
            baseline,
            output,
            force,
        } => {
            let review = read_review(review)?;
            let baseline = baseline.as_deref().map(read_review).transpose()?;
            write_private(
                output,
                &decision_sheet_csv(&review, baseline.as_ref()),
                *force,
            )?;
            Ok(Outcome::ok(
                format!(
                    "Wrote {} rows to {}{}",
                    review.items.len(),
                    output.display(),
                    if_limited(&review)
                ),
                json!({
                    "rows": review.items.len(),
                    "output": output,
                    "incomplete": review.is_incomplete(),
                    "accepted": review.acceptances,
                }),
            ))
        }
        AccessReviewAction::ImportDecisions {
            review: path,
            sheet,
            reviewer,
            take_changed_notes,
        } => {
            let mut review = read_review(path)?;
            // Bytes, not text: Excel saves in the regional code page unless told otherwise.
            let bytes = std::fs::read(sheet)
                .map_err(|e| CliError::io(format!("cannot read {}: {e}", sheet.display())))?;
            let import =
                apply_decision_sheet(&mut review, &bytes, reviewer, *take_changed_notes, &now())
                    .map_err(|e| CliError::usage(format!("{}: {e}", sheet.display())))?;
            let applied = import.applied;
            if applied > 0 {
                write_private(path, &review.to_json(), true)?;
            }
            let undecided = review.items.len()
                - sqlly_services::access_review::current_decisions(&review).len();
            let mut lines = vec![format!(
                "Recorded {applied} decision(s); {undecided} item(s) still undecided."
            )];
            if !import.questions.is_empty() {
                lines.push(
                    "Not recorded: these reviewers or notes differ only as if the spreadsheet program had changed them. Run again with --take-changed-notes if the changes are meant."
                        .to_string(),
                );
            }
            lines.extend(import.questions.iter().map(|q| {
                format!(
                    "  {} ({}): on record {:?} {:?}, in the spreadsheet {:?} {:?}",
                    q.principal, q.access, q.recorded.0, q.recorded.1, q.in_sheet.0, q.in_sheet.1
                )
            }));
            let to_confirm: Vec<Value> = import
                .questions
                .iter()
                .map(|q| {
                    json!({
                        "principal": q.principal,
                        "access": q.access,
                        "recorded": { "reviewer": q.recorded.0, "note": q.recorded.1 },
                        "in_sheet": { "reviewer": q.in_sheet.0, "note": q.in_sheet.1 },
                    })
                })
                .collect();
            Ok(Outcome::ok(
                joined(&lines),
                json!({ "recorded": applied, "undecided": undecided, "to_confirm": to_confirm }),
            ))
        }
        AccessReviewAction::Evidence {
            review,
            baseline,
            expected,
            output,
        } => {
            let review = read_review(review)?;
            let baseline = baseline.as_deref().map(read_review).transpose()?;
            let expected = read_expected(expected.as_deref())?;
            let comparison = baseline
                .as_ref()
                .map(|b| compare_files(b, &review, &expected));
            if let Ok(mut entries) = std::fs::read_dir(output)
                && entries.any(|entry| {
                    entry.map_or(true, |e| {
                        !left_by_the_system(&e.file_name().to_string_lossy())
                    })
                })
            {
                return Err(CliError::usage(format!(
                    "{} is not empty; evidence goes into a new folder",
                    output.display()
                )));
            }
            std::fs::create_dir_all(output)
                .map_err(|e| CliError::io(format!("cannot create {}: {e}", output.display())))?;
            let pack = build_evidence_pack(&review, comparison.as_ref(), baseline.as_ref(), &now());
            for (n, file) in pack.files.iter().enumerate() {
                if let Err(e) = write_private(&output.join(&file.name), &file.contents, false) {
                    // Part of the evidence must not be mistaken for all of it, nor block a retry.
                    for written in &pack.files[..n] {
                        let _ = private_file::remove_file(&output.join(&written.name));
                    }
                    return Err(e);
                }
            }
            let open: Vec<String> = (comparison.iter())
                .flat_map(Comparison::open_servers)
                .map(|s| s.describe())
                .collect();
            let other_server: String = (open.iter())
                .map(|s| {
                    let line = format!("Another server answered, and nobody accepted it: {s}.");
                    format!("\n{}", visible(&line))
                })
                .collect();
            Ok(Outcome::ok(
                format!(
                    "Wrote {} files to {}\nSHA-256 of manifest.json (keep this somewhere else): {}{}{other_server}",
                    pack.files.len(),
                    output.display(),
                    pack.manifest_sha256,
                    if_limited(&review)
                ),
                json!({
                    "output": output,
                    "files": pack.files.iter().map(|f| &f.name).collect::<Vec<_>>(),
                    "manifest_sha256": pack.manifest_sha256,
                    "incomplete": review.is_incomplete(),
                    "other_server_answered": open,
                    "accepted": review.acceptances,
                }),
            ))
        }
        AccessReviewAction::RevokeScript {
            review,
            output,
            force,
        } => {
            let review = read_review(review)?;
            let scripts = build_revoke_script(&review);
            let data = json!(
                scripts
                    .iter()
                    .map(|s| json!({
                        "server": s.server,
                        "statements": s.statements,
                        "by_hand": s.by_hand,
                        "sql": s.text,
                    }))
                    .collect::<Vec<_>>()
            );
            if scripts.is_empty() {
                return Ok(Outcome::ok(
                    format!("Nothing is marked revoke.{}", if_limited(&review)),
                    data,
                ));
            }
            let text = scripts
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let Some(path) = output else {
                return Ok(Outcome {
                    is_file: true,
                    ..Outcome::ok(text, data)
                });
            };
            write_private(path, &text, *force)?;
            Ok(Outcome::ok(
                format!(
                    "Wrote {}. Nothing was run.{}",
                    path.display(),
                    if_limited(&review)
                ),
                data,
            ))
        }
        AccessReviewAction::Verify {
            path,
            manifest_sha256,
        } => {
            let problems = if path.is_dir() {
                let manifest = read_text(&path.join(MANIFEST_NAME))?;
                let mut problems = verify_manifest(&manifest, &|name| {
                    std::fs::read(path.join(name)).map_err(|e| format!("cannot be read: {e}"))
                })
                .map_err(CliError::usage)?;
                if let Some(expected) = manifest_sha256
                    && !expected.trim().eq_ignore_ascii_case(
                        &sqlly_services::access_review::sha256_hex(manifest.as_bytes()),
                    )
                {
                    problems.push("manifest.json does not match the given SHA-256".to_string());
                }
                let present: Vec<String> = std::fs::read_dir(path)
                    .map_err(|e| CliError::io(format!("cannot read {}: {e}", path.display())))?
                    .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect::<Result<_, _>>()
                    .map_err(|e| CliError::io(format!("cannot read {}: {e}", path.display())))?;
                problems.extend(unlisted_files(&manifest, &present));
                problems
            } else {
                if manifest_sha256.is_some() {
                    return Err(CliError::usage(
                        "--manifest-sha256 needs an evidence folder",
                    ));
                }
                let (_, integrity) = AccessReview::from_json(&read_text(path)?)
                    .map_err(|e| CliError::usage(format!("{}: {e}", path.display())))?;
                let mut problems = Vec::new();
                if !integrity.content_matches {
                    problems.push("the collected data does not match its hash".to_string());
                }
                if !integrity.decisions_match {
                    problems.push("the decision log has been altered".to_string());
                }
                if !integrity.acceptances_match {
                    problems.push("the accepted limits have been altered".to_string());
                }
                problems
            };
            let ok = problems.is_empty();
            Ok(Outcome {
                text: if !ok {
                    joined(&problems)
                } else if manifest_sha256.is_some() {
                    "Every hash matches, and so does the manifest: the files are the ones exported."
                        .to_string()
                } else {
                    "Every hash matches. Hashes alone cannot rule out that someone rewrote the files and the hashes together; for that, check an evidence folder with the --manifest-sha256 you kept elsewhere."
                        .to_string()
                },
                is_file: false,
                data: json!({ "matches": ok, "problems": problems }),
                exit: if ok {
                    ExitCode::Ok
                } else {
                    ExitCode::AssertionFailed
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::access_review::{
        Elevation, Notice, ReviewWarning, ScopeStatus, WarningLevel, accept_other_servers,
    };

    /// A review as `collect` would save it, written by hand so no server is needed.
    fn review(principals: &[&str], state: ScopeState) -> AccessReview {
        let item = |p: &str| {
            json!({
                "key": "", "server": "db:1433", "database": "Sales", "kind": "role_membership",
                "principal": p, "principal_id": p, "principal_kind": "database_user",
                "entitlement": "db_owner", "entitlement_id": "db_owner",
                "elevation": "elevated",
            })
        };
        let mut review: AccessReview = serde_json::from_value(json!({
            "format": "sqlly-access-review", "format_version": sqlly_services::access_review::REVIEW_VERSION,
            "id": uuid::Uuid::new_v4().to_string(), "name": "Q4",
            "started_at_utc": "2026-12-24T10:00:00Z", "finished_at_utc": "2026-12-24T10:00:01Z",
            "tool_version": "t",
            "servers": [], "scopes": [],
            "items": principals.iter().map(|p| item(p)).collect::<Vec<_>>(),
            "effective": [], "groups": [], "warnings": [], "queries": [],
            "content_sha256": "", "decisions": [],
        }))
        .expect("review shape");
        for i in &mut review.items {
            i.key = i.compute_key();
            assert_eq!(i.elevation, Elevation::Elevated);
        }
        review.scopes = vec![ScopeStatus {
            server: "db:1433".to_string(),
            database: Some("Sales".to_string()),
            state,
            reasons: Vec::new(),
            collected_at_utc: String::new(),
            row_policies: Some(Vec::new()),
            row_policies_sha256: Some(String::new()),
        }];
        review.seal();
        review
    }

    struct NoServer;

    #[async_trait::async_trait]
    impl QueryExecutor for NoServer {
        async fn execute(
            &self,
            _: &sqlly_core::ConnectionProfile,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<sqlly_services::query::QueryHandle> {
            panic!("file commands never contact a server")
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    fn save(dir: &Path, name: &str, review: &AccessReview) -> PathBuf {
        let path = dir.join(name);
        write_private(&path, &review.to_json(), false).expect("write");
        path
    }

    fn compare_args(fail_on: Vec<FailOn>, expected: Option<PathBuf>) -> CompareArgs {
        CompareArgs {
            fail_on,
            expected,
            changes: None,
        }
    }

    #[tokio::test]
    async fn exit_codes_tell_a_change_from_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let one = save(
            dir.path(),
            "1.json",
            &review(&["ann"], ScopeState::Complete),
        );
        let two = save(
            dir.path(),
            "2.json",
            &review(&["ann", "bob"], ScopeState::Complete),
        );
        let gap = save(dir.path(), "3.json", &review(&["ann"], ScopeState::Partial));
        let both = save(
            dir.path(),
            "4.json",
            &review(&["ann", "bob"], ScopeState::Partial),
        );
        let approved = dir.path().join("approved.csv");
        std::fs::write(
            &approved,
            "server,database,principal,entitlement,resource,reason,expires\n*,Sales,bob,db_owner,*,CHG-7,\n",
        )
        .unwrap();
        let default = vec![
            FailOn::Escalated,
            FailOn::Added,
            FailOn::MemberAdded,
            FailOn::StillHasAccess,
            FailOn::NotRevoked,
        ];
        let cases = [
            (&one, default.clone(), None, ExitCode::Ok),
            (&two, default.clone(), None, ExitCode::AssertionFailed),
            (&two, vec![FailOn::Removed], None, ExitCode::Ok),
            (&two, vec![FailOn::None], None, ExitCode::Ok),
            (&two, default.clone(), Some(approved), ExitCode::Ok),
            (&gap, default.clone(), None, ExitCode::NotProven),
            (&both, default.clone(), None, ExitCode::AssertionFailed),
        ];
        for (current, fail_on, expected, exit) in cases {
            let outcome = run(
                &AccessReviewAction::Compare {
                    baseline: one.clone(),
                    current: current.clone(),
                    force: false,
                    compare: compare_args(fail_on, expected),
                },
                &NoServer,
            )
            .await
            .unwrap();
            assert_eq!(outcome.exit, exit, "{}", outcome.text);
        }

        // Marked for revoking, and nobody did it.
        let mut marked = review(&["ann"], ScopeState::Complete);
        let keys = [marked.items[0].key.clone()];
        sqlly_services::access_review::record_decision(
            &mut marked,
            &keys,
            sqlly_services::access_review::Decision::Revoke,
            "Kim",
            "",
            "2026-12-24T10:00:02Z",
        )
        .unwrap();
        let marked = save(dir.path(), "5.json", &marked);
        for (fail_on, exit) in [
            (default, ExitCode::AssertionFailed),
            (vec![FailOn::Escalated], ExitCode::Ok),
        ] {
            let compare = AccessReviewAction::Compare {
                baseline: marked.clone(),
                current: one.clone(),
                force: false,
                compare: compare_args(fail_on, None),
            };
            let outcome = run(&compare, &NoServer).await.unwrap();
            assert_eq!(outcome.exit, exit, "{}", outcome.text);
            assert!(outcome.text.contains("[not revoked]"), "{}", outcome.text);
        }
    }

    /// These do their work and exit 0 on an incomplete review, so the text has to say it.
    #[tokio::test]
    async fn commands_that_exit_0_still_say_the_review_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        for (state, incomplete) in [(ScopeState::Failed, true), (ScopeState::Complete, false)] {
            let mut r = review(&["ann"], state);
            let key = r.items[0].key.clone();
            sqlly_services::access_review::record_decision(
                &mut r,
                &[key],
                sqlly_services::access_review::Decision::Revoke,
                "Lee",
                "",
                "2026-12-24T11:00:00Z",
            )
            .unwrap();
            let name = format!("{incomplete}");
            let review = save(dir.path(), &format!("{name}.json"), &r);
            let at = |file: &str| dir.path().join(format!("{name}-{file}"));
            for action in [
                AccessReviewAction::ExportDecisions {
                    review: review.clone(),
                    baseline: None,
                    output: at("sheet.csv"),
                    force: false,
                },
                AccessReviewAction::Evidence {
                    review: review.clone(),
                    baseline: None,
                    expected: None,
                    output: at("evidence"),
                },
                AccessReviewAction::RevokeScript {
                    review: review.clone(),
                    output: Some(at("revoke.sql")),
                    force: false,
                },
            ] {
                let outcome = run(&action, &NoServer).await.unwrap();
                assert_eq!(outcome.exit, ExitCode::Ok, "{}", outcome.text);
                let said = outcome.text.contains("This review is incomplete");
                assert_eq!(said, incomplete, "{}", outcome.text);
            }
        }
    }

    #[tokio::test]
    async fn exit_5_always_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut gap = review(&["ann"], ScopeState::Complete);
        gap.warnings.push(ReviewWarning {
            level: WarningLevel::Incomplete,
            server: Some("db:1433".to_string()),
            database: None,
            message: Notice::DatabaseListPartial,
        });
        gap.seal();
        let file = save(dir.path(), "r.json", &gap);
        let action = AccessReviewAction::Compare {
            baseline: file.clone(),
            current: file,
            force: false,
            compare: compare_args(vec![FailOn::Added], None),
        };
        let outcome = run(&action, &NoServer).await.unwrap();
        assert_eq!(outcome.exit, ExitCode::NotProven);
        let why = Notice::DatabaseListPartial.to_string();
        assert!(outcome.text.contains(&why), "{}", outcome.text);
        assert_eq!(outcome.data["not_read"].as_array().unwrap().len(), 1);
    }

    /// A note that changes no exit code is still printed, not only kept in the file.
    #[tokio::test]
    async fn a_note_about_the_review_is_printed() {
        let dir = tempfile::tempdir().unwrap();
        let mut noted = review(&["ann"], ScopeState::Complete);
        let note = Notice::DatabaseNamedTwice {
            name: "SALES".to_string(),
        };
        noted.warnings.push(ReviewWarning {
            level: WarningLevel::Information,
            server: Some("db:1433".to_string()),
            database: None,
            message: note.clone(),
        });
        noted.seal();
        let file = save(dir.path(), "r.json", &noted);
        let action = AccessReviewAction::Compare {
            baseline: file.clone(),
            current: file,
            force: false,
            compare: compare_args(vec![FailOn::Added], None),
        };
        let outcome = run(&action, &NoServer).await.unwrap();
        assert_eq!(outcome.exit, ExitCode::Ok, "{}", outcome.text);
        assert!(outcome.text.contains("Notes about this review:"));
        assert!(outcome.text.contains(&note.to_string()), "{}", outcome.text);
        assert_eq!(outcome.data["notes"].as_array().unwrap().len(), 1);
    }

    /// A limit gives exit 5 with the way out, until the review itself holds an acceptance.
    #[tokio::test]
    async fn a_limit_nobody_accepted_ends_in_exit_5() {
        let dir = tempfile::tempdir().unwrap();
        let mut skipped = review(&["ann"], ScopeState::Complete);
        let warn = |level, message| ReviewWarning {
            level,
            server: Some("db:1433".to_string()),
            database: None,
            message,
        };
        skipped.warnings = vec![
            warn(
                WarningLevel::MayHide,
                Notice::SystemDatabasesSkipped {
                    names: vec!["master".to_string()],
                },
            ),
            warn(WarningLevel::NotCovered, Notice::OracleOsGroups),
        ];
        skipped.seal();
        let mut accepted = skipped.clone();
        accept_gaps(
            &mut accepted,
            &[GapKind::SystemDatabases],
            &[],
            "Lee",
            "reviewed by hand",
            "2026-12-24T11:00:00Z",
        )
        .unwrap();
        let (open, closed) = (
            save(dir.path(), "open.json", &skipped),
            save(dir.path(), "closed.json", &accepted),
        );
        let compare = |baseline: &PathBuf, current: &PathBuf| AccessReviewAction::Compare {
            baseline: baseline.clone(),
            current: current.clone(),
            force: false,
            compare: compare_args(vec![FailOn::Added], None),
        };

        // An acceptance in the baseline does not count for the current review.
        let outcome = run(&compare(&closed, &open), &NoServer).await.unwrap();
        assert_eq!(outcome.exit, ExitCode::NotProven);
        assert!(outcome.text.contains("[system-databases]"));
        assert!(
            outcome
                .text
                .contains("--accept system-databases --accepted-by")
        );

        let outcome = run(&compare(&open, &closed), &NoServer).await.unwrap();
        assert_eq!(outcome.exit, ExitCode::Ok, "{}", outcome.text);
        assert!(outcome.text.contains(
            "Accepted by Lee on 2026-12-24T11:00:00Z: system-databases. Reason: reviewed by hand"
        ));
        let boundary = outcome.text.find("OSDBA").expect("what is not covered");
        assert!(outcome.text.find("does not cover").unwrap() < boundary);
    }

    #[tokio::test]
    async fn an_unread_group_is_named_even_when_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let mut open = review(&["ann"], ScopeState::Complete);
        open.groups = serde_json::from_value(json!([{
            "server": "db:1433", "group": "BUILTIN\\Administrators", "status": "not_expanded",
            "source": "unread", "members": [],
            "notes": [{ "code": "server_text", "text": "Msg 15404" }],
        }]))
        .unwrap();
        open.seal();
        let at = "2026-12-24T11:00:00Z";
        let mut closed = open.clone();
        let place = "db:1433 / BUILTIN\\Administrators".to_string();
        accept_gaps(&mut closed, &[], &[place], "Lee", "", at).unwrap();
        // A second unread group is not covered by accepting the first.
        let mut second = closed.clone();
        let mut group = second.groups[0].clone();
        group.group = "CORP\\Ops".to_string();
        second.groups.push(group);
        second.acceptances.clear();
        second.seal();
        let place = "db:1433 / BUILTIN\\Administrators".to_string();
        accept_gaps(&mut second, &[], &[place], "Lee", "", at).unwrap();
        for (r, name, exit) in [
            (&open, "open.json", ExitCode::NotProven),
            (&closed, "closed.json", ExitCode::Ok),
            (&second, "second.json", ExitCode::NotProven),
        ] {
            let file = save(dir.path(), name, r);
            let action = AccessReviewAction::Compare {
                baseline: file.clone(),
                current: file,
                force: false,
                compare: compare_args(vec![FailOn::Added], None),
            };
            let outcome = run(&action, &NoServer).await.unwrap();
            assert_eq!(outcome.exit, exit, "{}", outcome.text);
            let flag = |group: &str| {
                let flag = format!("--accept-unread-group \"db:1433 / {group}\"");
                outcome.text.contains(&flag)
            };
            assert_eq!(flag("BUILTIN\\Administrators"), name == "open.json");
            assert_eq!(flag("CORP\\Ops"), name == "second.json");
            for part in [
                "db:1433 / BUILTIN\\Administrators",
                "anyone could be",
                "15404",
                "No changes in what was read.",
            ] {
                assert!(outcome.text.contains(part), "{part}: {}", outcome.text);
            }
        }
    }

    #[test]
    fn an_acceptance_needs_a_known_kind_and_a_name() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            action: AccessReviewAction,
        }
        let parse = |more: &[&str]| {
            let base = [
                "x",
                "collect",
                "--connection",
                "c",
                "--name",
                "n",
                "--output",
                "o",
            ];
            Cli::try_parse_from(base.iter().chain(more).copied()).map(|c| c.action)
        };
        assert!(parse(&["--accept", "unverified-groups"]).is_err());
        assert!(parse(&["--accepted-by", "Lee"]).is_err());
        let refused = parse(&["--accept", "unread-groups", "--accepted-by", "Lee"]);
        let refused = refused.expect_err("it needs a name").to_string();
        assert!(refused.contains("--accept-unread-group \"SERVER / GROUP\""));
        assert!(parse(&["--accept-unread-group", "db / G"]).is_err());
        assert!(parse(&["--accept-unread-group", "db / G", "--accepted-by", "Lee"]).is_ok());
        assert!(parse(&["--accept", "everything", "--accepted-by", "Lee"]).is_err());
        let refused = parse(&["--accept", "other-server", "--accepted-by", "Lee"]);
        let refused = refused.expect_err("nobody has looked at it").to_string();
        assert!(refused.contains("in the app"), "{refused}");
        let kinds = "unverified-groups,azure-server-level";
        let Ok(AccessReviewAction::Collect { accept, .. }) =
            parse(&["--accept", kinds, "--accepted-by", "Lee"])
        else {
            panic!("a valid acceptance");
        };
        assert_eq!(
            accept,
            [GapKind::UnverifiedGroups, GapKind::AzureServerLevel]
        );
    }

    /// A listener answers as whichever node is active. A person can say that it may.
    #[tokio::test]
    async fn another_server_passes_only_when_the_review_says_who_accepted_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut before = review(&["ann"], ScopeState::Complete);
        before.servers = serde_json::from_value(json!([{
            "address": "db:1433", "connection_name": "Prod",
            "engine": sqlly_core::DatabaseType::SqlServer,
            "reported_name": "SQL01", "databases_seen": ["Sales"],
        }]))
        .unwrap();
        // The server's own lists were read too, or nothing that is gone could be confirmed.
        let mut whole = before.scopes[0].clone();
        whole.database = None;
        before.scopes.push(whole);
        // Not a fixed role: what leaving one of those does is never known.
        let row = &mut before.items[0];
        row.kind = sqlly_services::access_review::AssignmentKind::Permission;
        row.entitlement = "SELECT".to_string();
        row.entitlement_id = "SELECT".to_string();
        row.resource = Some("hr.pay".to_string());
        row.resource_id = Some("hr.pay".to_string());
        row.elevation = Elevation::None;
        row.key = row.compute_key();
        before.seal();
        let mut after = before.clone();
        after.items.clear();
        after.servers[0].reported_name = Some("SQL02".to_string());
        after.seal();
        let comparison = sqlly_services::access_review::compare_reviews(&before, &after, &[], "");
        let mut accepted = after.clone();
        let (who, why, at) = ("Lee", "planned failover", "2026-12-24T11:00:00Z");
        accept_other_servers(&mut accepted, &comparison, who, why, at).unwrap();
        // The same listener on a third node is another question.
        let mut third = accepted.clone();
        third.servers[0].reported_name = Some("SQL03".to_string());
        third.acceptances.clear();
        third.seal();
        let line = "Accepted by Lee on 2026-12-24T11:00:00Z: other-server (db:1433: SQL01 before, now SQL02). Reason: planned failover";
        let old = save(dir.path(), "old.json", &before);
        for (r, name, exit) in [
            (&after, "open.json", ExitCode::NotProven),
            (&accepted, "accepted.json", ExitCode::Ok),
            (&third, "third.json", ExitCode::NotProven),
        ] {
            let current = save(dir.path(), name, r);
            let action = AccessReviewAction::Compare {
                baseline: old.clone(),
                current: current.clone(),
                force: false,
                compare: compare_args(vec![FailOn::Added], None),
            };
            let outcome = run(&action, &NoServer).await.unwrap();
            assert_eq!(outcome.exit, exit, "{name}: {}", outcome.text);
            assert_eq!(outcome.text.contains(line), exit == ExitCode::Ok);
            assert_eq!(
                outcome.text.contains("use the Evidence page"),
                exit != ExitCode::Ok
            );
            let row = match exit {
                ExitCode::Ok => "[unconfirmed removal, counts as removed]",
                _ => "[unconfirmed removal]",
            };
            assert!(outcome.text.contains(row), "{}", outcome.text);
            // Accepted, the row that is gone is a removal for whoever asks about removals.
            let action = AccessReviewAction::Compare {
                baseline: old.clone(),
                current: current.clone(),
                force: false,
                compare: compare_args(vec![FailOn::Removed], None),
            };
            let removed = run(&action, &NoServer).await.unwrap().exit;
            if exit != ExitCode::Ok {
                assert_eq!(removed, ExitCode::NotProven);
                let action = AccessReviewAction::Evidence {
                    review: current.clone(),
                    baseline: Some(old.clone()),
                    expected: None,
                    output: dir.path().join(format!("evidence-{name}")),
                };
                let outcome = run(&action, &NoServer).await.unwrap();
                assert!(
                    outcome
                        .text
                        .contains("nobody accepted it: db:1433: SQL01 before")
                );
                assert!(
                    !outcome.data["other_server_answered"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
                continue;
            }
            assert_eq!(removed, ExitCode::AssertionFailed);
            // Against the review it came from, nothing changed and the acceptance is not about it.
            let action = AccessReviewAction::Compare {
                baseline: current.clone(),
                current: current.clone(),
                force: false,
                compare: compare_args(vec![FailOn::Added], None),
            };
            let same = run(&action, &NoServer).await.unwrap().text;
            assert!(
                same.contains(&format!("{line} (not about this comparison)")),
                "{same}"
            );
            let person = "ann".to_string();
            let baseline = Some(old.clone());
            for action in [
                AccessReviewAction::Who {
                    review: current.clone(),
                    person,
                },
                AccessReviewAction::Evidence {
                    review: current.clone(),
                    baseline,
                    expected: None,
                    output: dir.path().join("evidence"),
                },
            ] {
                let outcome = run(&action, &NoServer).await.unwrap();
                assert!(outcome.text.contains(line), "{}", outcome.text);
            }
        }
    }

    /// The reason a change is listed as it is must not be in `--json` only.
    #[tokio::test]
    async fn text_output_gives_the_detail_of_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let old = save(
            dir.path(),
            "old.json",
            &review(&["ann"], ScopeState::Partial),
        );
        let new = save(
            dir.path(),
            "new.json",
            &review(&["ann", "bob"], ScopeState::Complete),
        );
        let action = AccessReviewAction::Compare {
            baseline: old,
            current: new,
            force: false,
            compare: compare_args(vec![FailOn::Added], None),
        };
        let outcome = run(&action, &NoServer).await.unwrap();
        let comparison: Comparison =
            serde_json::from_value(outcome.data["comparison"].clone()).unwrap();
        let detail = english(&comparison.changes[0].detail);
        assert!(
            !detail.is_empty() && outcome.text.contains(&detail),
            "{}",
            outcome.text
        );
    }

    #[tokio::test]
    async fn decisions_evidence_and_verify_work_on_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = save(
            dir.path(),
            "r.json",
            &review(&["ann"], ScopeState::Complete),
        );
        let sheet = dir.path().join("sheet.csv");
        let export = AccessReviewAction::ExportDecisions {
            review: file.clone(),
            baseline: None,
            output: sheet.clone(),
            force: false,
        };
        run(&export, &NoServer).await.unwrap();
        assert!(
            run(&export, &NoServer).await.is_err(),
            "never overwrites a sheet silently"
        );
        let filled = std::fs::read_to_string(&sheet)
            .unwrap()
            .replace("elevated,,,,,,,", "elevated,,,,revoke,Lee,,");
        std::fs::write(&sheet, filled).unwrap();
        let imported = run(
            &AccessReviewAction::ImportDecisions {
                review: file.clone(),
                sheet,
                reviewer: String::new(),
                take_changed_notes: false,
            },
            &NoServer,
        )
        .await
        .unwrap();
        assert_eq!(imported.data["recorded"], 1, "{}", imported.text);

        let folder = dir.path().join("evidence");
        let evidence = AccessReviewAction::Evidence {
            review: file.clone(),
            baseline: None,
            expected: None,
            output: folder.clone(),
        };
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("notes.txt"), "mine").unwrap();
        assert!(run(&evidence, &NoServer).await.is_err());
        std::fs::remove_file(folder.join("notes.txt")).unwrap();
        for name in ["Desktop.ini", "THUMBS.DB"] {
            std::fs::write(folder.join(name), "left by Explorer").unwrap();
        }
        let written = run(&evidence, &NoServer).await.unwrap();
        assert!(run(&evidence, &NoServer).await.is_err());
        let verify = |sha: Option<String>| AccessReviewAction::Verify {
            path: folder.clone(),
            manifest_sha256: sha,
        };
        let sha = written.data["manifest_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            run(&verify(Some(sha)), &NoServer).await.unwrap().exit,
            ExitCode::Ok
        );
        let wrong = run(&verify(Some("00".to_string())), &NoServer)
            .await
            .unwrap();
        assert_eq!(wrong.exit, ExitCode::AssertionFailed);
        std::fs::write(folder.join(".DS_Store"), "left by Finder").unwrap();
        assert_eq!(
            run(&verify(None), &NoServer).await.unwrap().exit,
            ExitCode::Ok
        );
        std::fs::write(folder.join("extra.csv"), "added later").unwrap();
        let extra = run(&verify(None), &NoServer).await.unwrap();
        assert_eq!(extra.exit, ExitCode::AssertionFailed);
        assert!(extra.text.contains("extra.csv"), "{}", extra.text);
        std::fs::remove_file(folder.join("extra.csv")).unwrap();
        std::fs::write(folder.join("access.csv"), "edited").unwrap();
        let changed = run(&verify(None), &NoServer).await.unwrap();
        assert_eq!(changed.exit, ExitCode::AssertionFailed);

        let edited = std::fs::read_to_string(&file)
            .unwrap()
            .replace("\"ann\"", "\"bob\"");
        std::fs::write(&file, edited).unwrap();
        let script = AccessReviewAction::RevokeScript {
            review: file,
            output: None,
            force: false,
        };
        assert!(
            run(&script, &NoServer).await.is_err(),
            "an edited review is refused"
        );
    }

    /// Whoever can create an account chooses its name.
    #[tokio::test]
    async fn a_name_cannot_forge_or_hide_a_line_of_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let name = "eve\u{1b}[2K\r\nNo changes.\u{202e}\u{9b}8m\u{7f}";
        let old = save(dir.path(), "old.json", &review(&[], ScopeState::Complete));
        let new = review(&[name], ScopeState::Complete);
        let new = save(dir.path(), "new.json", &new);
        for action in [
            AccessReviewAction::Compare {
                baseline: old,
                current: new.clone(),
                force: false,
                compare: compare_args(vec![FailOn::Added], None),
            },
            AccessReviewAction::Who {
                review: new,
                person: name.to_string(),
            },
        ] {
            let outcome = run(&action, &NoServer).await.unwrap();
            let shown = visible_lines(&outcome.text);
            assert_eq!(shown, outcome.text, "each line was made safe by itself");
            assert!(
                !shown.contains(|c: char| c.is_control() && c != '\n' || c == '\u{202e}'),
                "{shown:?}"
            );
            assert!(!shown.lines().any(|l| l.starts_with("No changes.")));
            assert!(shown.contains(r"eve\u{1b}[2K\r\nNo changes."), "{shown}");
            // Programs get the name as it is.
            assert!(outcome.data.to_string().contains(r"eve\u001b[2K\r\n"));
        }
        assert_eq!(visible("Zoë  日本 user@host"), "Zoë  日本 user@host");
    }

    #[tokio::test]
    async fn the_changes_file_is_not_replaced_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let one = save(
            dir.path(),
            "1.json",
            &review(&["ann"], ScopeState::Complete),
        );
        let gap = save(dir.path(), "2.json", &review(&["ann"], ScopeState::Partial));
        let changes = dir.path().join("changes.csv");
        std::fs::write(&changes, "last quarter").unwrap();
        let compare = |force: bool, current: &PathBuf| AccessReviewAction::Compare {
            baseline: one.clone(),
            current: current.clone(),
            force,
            compare: CompareArgs {
                changes: Some(changes.clone()),
                ..compare_args(vec![FailOn::Added], None)
            },
        };
        let written = || std::fs::read_to_string(&changes).unwrap();
        let refused = run(&compare(false, &one), &NoServer).await;
        assert!(refused.err().unwrap().body.message.contains("--force"));
        assert_eq!(written(), "last quarter");

        run(&compare(true, &one), &NoServer).await.unwrap();
        assert_eq!(written().lines().count(), 1, "{}", written());
        // No rows, and not because nothing changed.
        run(&compare(true, &gap), &NoServer).await.unwrap();
        assert!(written().contains("no: changes may be missing"));
    }
}
