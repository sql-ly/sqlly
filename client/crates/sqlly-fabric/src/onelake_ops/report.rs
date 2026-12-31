//! One plain table per OneLake report, for the command line, the MCP tools
//! and the app's copy buttons. English and stable: scripts read it.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use super::browse::FolderPage;
use super::mirror_limits::{LimitsReport, NOT_CHECKED};
use super::mirroring::{LagBasis, MirrorReport, MirrorVerdict};
use super::retention::{DurationSetting, MirrorSettings, TableRetention};
use super::shortcuts::{ReadOutcome, ReadTest, ShortcutBilling, ShortcutIdentity, ShortcutInfo};
use super::shown_name;
use super::storage::{Billing, StorageReport};
use super::tables_api::{DeltaDetails, IcebergDetails, TableRef};
use super::tiers::{LifecycleRule, MoveCost, OneLakeSettings, RuleClock, StoragePrices};
use crate::export::{csv_field, csv_notice, md_cell};
use crate::model::ResourceKey;
use crate::rest::ApiError;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sheet {
    pub title: String,
    /// Facts about the whole report.
    pub facts: Vec<(&'static str, Value)>,
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<Value>>,
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => shown_name(s),
        other => other.to_string(),
    }
}

impl Sheet {
    pub fn to_json(&self) -> String {
        let facts: Map<String, Value> = self
            .facts
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|r| {
                Value::Object(
                    self.columns
                        .iter()
                        .zip(r)
                        .map(|(c, v)| (c.to_string(), v.clone()))
                        .collect(),
                )
            })
            .collect();
        let v = json!({ "report": self.title, "summary": facts, "rows": rows });
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }

    /// The facts that say something is missing from the rows or the totals.
    fn gaps(&self) -> Vec<&'static str> {
        self.facts
            .iter()
            .filter(|(key, value)| match *key {
                "every_table_listed"
                | "whole_item_listed"
                | "every_shortcut_listed"
                | "every_table_read"
                | "every_entry_listed"
                | "mirror_setting_read"
                | "lifecycle_rules_read" => *value == json!(false),
                "totals_are_a_lower_bound" => *value == json!(true),
                "next_page" => !value.is_null(),
                _ => false,
            })
            .map(|(key, _)| *key)
            .collect()
    }

    /// Only the rows, except that a report with something missing says so
    /// in a first `#` line.
    pub fn to_csv(&self) -> String {
        let gaps = self.gaps();
        let mut out = if gaps.is_empty() {
            String::new()
        } else {
            csv_notice(&format!(
                "PARTIAL: see {} in the JSON report",
                gaps.join("; ")
            ))
        };
        out.push_str(&self.columns.join(","));
        out.push('\n');
        for row in &self.rows {
            let cells: Vec<String> = row.iter().map(|v| csv_field(&text(v))).collect();
            out.push_str(&cells.join(","));
            out.push('\n');
        }
        out
    }

    pub fn to_markdown(&self) -> String {
        let mut out = format!("## {}\n\n", md_cell(&shown_name(&self.title)));
        for (k, v) in &self.facts {
            out.push_str(&format!("- {}: {}\n", md_cell(k), md_cell(&text(v))));
        }
        if self.rows.is_empty() {
            return out;
        }
        let head: Vec<String> = self.columns.iter().map(|c| md_cell(c)).collect();
        out.push_str(&format!("\n| {} |\n|", head.join(" | ")));
        out.push_str(&"---|".repeat(self.columns.len()));
        out.push('\n');
        for row in &self.rows {
            let cells: Vec<String> = row.iter().map(|v| md_cell(&text(v))).collect();
            out.push_str(&format!("| {} |\n", cells.join(" | ")));
        }
        out
    }
}

fn time(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| {
        json!(t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    })
}

pub fn mirror_sheet(name: &str, r: &MirrorReport) -> Sheet {
    Sheet {
        title: format!("Mirroring: {name}"),
        facts: vec![
            ("verdict", json!(r.verdict_name())),
            (
                "verdict_note",
                match r.verdict {
                    MirrorVerdict::RunningButStalled => json!(
                        "No table synced within the accepted gap. A source without changes looks the same, so check whether it had any."
                    ),
                    _ => Value::Null,
                },
            ),
            ("reported_status", json!(r.status.api_name())),
            ("capacity_state", json!(r.capacity_state)),
            (
                "error",
                json!(
                    r.error
                        .as_ref()
                        .map(|e| format!("{} {}", e.code, e.message))
                ),
            ),
            ("tables", json!(r.tables.len())),
            ("tables_with_a_problem", json!(r.problem_tables())),
            ("every_table_listed", json!(r.complete)),
            ("accepted_gap_seconds", json!(r.max_lag_secs)),
            ("read_at", time(Some(r.read_at))),
            (
                "how_lag_is_measured",
                json!(
                    "lag_seconds is the larger of the delay the service reports and the time since the last sync, both in UTC. A long time since the last sync can also mean the source had no changes."
                ),
            ),
        ],
        columns: vec![
            "table",
            "verdict",
            "reported_status",
            "last_sync",
            "seconds_since_sync",
            "reported_delay_seconds",
            "lag_seconds",
            "lag_measured_by",
            "changes_replicated",
            "bytes_replicated",
            "error",
        ],
        rows: r
            .tables
            .iter()
            .map(|t| {
                let lag = t.lag();
                vec![
                    json!(t.table.display()),
                    json!(t.verdict.as_str()),
                    json!(t.table.status),
                    time(t.table.last_sync),
                    json!(t.since_sync_secs),
                    json!(t.table.latency_secs),
                    json!(lag.map(|l| l.0)),
                    json!(lag.map(|l| match l.1 {
                        LagBasis::ReportedDelay => "reported_delay",
                        LagBasis::SinceLastSync => "since_last_sync",
                    })),
                    json!(t.table.processed_rows),
                    json!(t.table.processed_bytes),
                    json!(t.table.error.as_ref().map(|e| e.message.clone())),
                ]
            })
            .collect(),
    }
}

pub fn limits_sheet(r: &LimitsReport) -> Sheet {
    Sheet {
        title: format!("Mirroring limits: {}", r.source.product_name()),
        facts: vec![
            ("tables", json!(r.table_count)),
            ("findings", json!(r.findings.len())),
            ("not_checked", json!(NOT_CHECKED.join("; "))),
            ("documentation", json!(r.source.docs_url())),
        ],
        columns: vec!["impact", "table", "column", "message"],
        rows: r
            .findings
            .iter()
            .map(|f| {
                vec![
                    json!(f.impact),
                    json!(f.table),
                    json!(f.column),
                    json!(f.message()),
                ]
            })
            .collect(),
    }
}

pub fn folder_sheet(page: &FolderPage) -> Sheet {
    Sheet {
        title: format!("Files: /{}", page.dir),
        facts: vec![("next_page", json!(page.next))],
        columns: vec!["name", "kind", "bytes", "modified"],
        rows: page
            .entries
            .iter()
            .map(|e| {
                vec![
                    json!(e.file_name()),
                    json!(if e.is_dir { "folder" } else { "file" }),
                    if e.is_dir { Value::Null } else { json!(e.size) },
                    time(e.last_modified),
                ]
            })
            .collect(),
    }
}

/// What the cost estimate leaves out or may hold too much of.
fn cost_note(r: &StorageReport) -> String {
    if r.billing == Billing::NotBilled {
        return "OneLake storage of a SQL database is not billed on its own: it is included in the cost of the database.".into();
    }
    let mut out = String::from(
        "Transactions are not included. Storage with disaster recovery turned on costs more than this.",
    );
    if r.is_lower_bound() {
        out.push_str(" Files are missing from the totals, so the cost is at least this.");
    }
    if !r.shortcuts_known {
        out.push_str(" The shortcuts could not be read: data behind them may be counted here although it is billed elsewhere.");
    }
    out
}

pub fn storage_sheet(name: &str, r: &StorageReport, prices: &StoragePrices) -> Sheet {
    let mut facts = vec![
        ("live_bytes", json!(r.live_bytes)),
        ("soft_deleted_bytes", json!(r.deleted_bytes)),
        ("billed_bytes", json!(r.billed_bytes())),
        ("billing", json!(r.billing)),
        ("totals_are_a_lower_bound", json!(r.is_lower_bound())),
        ("whole_item_listed", json!(r.complete)),
        (
            "stopped_because",
            json!(r.stopped.as_ref().map(ToString::to_string)),
        ),
        ("soft_deleted_folders_not_counted", json!(r.deleted_folders)),
        ("shortcut_bytes_not_counted", json!(r.shortcut_bytes)),
        ("shortcuts_known", json!(r.shortcuts_known)),
        (
            "estimated_monthly_storage_cost",
            json!(r.monthly_cost(prices)),
        ),
        ("cost_note", json!(cost_note(r))),
        ("price_source", json!(price_source(prices))),
        ("currency", json!(prices.currency)),
        ("read_at", time(Some(r.read_at))),
    ];
    for (tier, u) in &r.tiers {
        let key = match tier {
            super::tiers::Tier::Hot => "hot_bytes",
            super::tiers::Tier::Cool => "cool_bytes",
            super::tiers::Tier::Cold => "cold_bytes",
        };
        facts.push((key, json!(u.bytes)));
    }
    if r.unknown_tier.files > 0 {
        facts.push(("unknown_tier_bytes", json!(r.unknown_tier.bytes)));
    }
    Sheet {
        title: format!("Storage: {name}"),
        facts,
        columns: vec![
            "folder",
            "live_files",
            "live_bytes",
            "soft_deleted_files",
            "soft_deleted_bytes",
        ],
        rows: r
            .folders
            .iter()
            .map(|f| {
                let deleted = |n: u64| r.deleted_bytes.map(|_| n);
                vec![
                    json!(f.folder),
                    json!(f.live_files),
                    json!(f.live_bytes),
                    json!(deleted(f.deleted_files)),
                    json!(deleted(f.deleted_bytes)),
                ]
            })
            .collect(),
    }
}

pub fn price_source(prices: &StoragePrices) -> &'static str {
    if prices.is_documentation_example {
        "example prices in Microsoft's documentation, not your own"
    } else {
        "entered by you"
    }
}

pub fn move_sheet(cost: &MoveCost, prices: &StoragePrices) -> Sheet {
    Sheet {
        title: format!(
            "Estimated move from {} to {}",
            cost.from.api_name(),
            cost.to.api_name()
        ),
        facts: vec![
            ("files", json!(cost.moved.files)),
            ("bytes", json!(cost.moved.bytes)),
            ("cu_seconds_low", json!(cost.cu_seconds_low())),
            ("cu_seconds_high", json!(cost.cu_seconds_high())),
            ("retrieval_cu_seconds", json!(cost.retrieval_cu_seconds)),
            ("monthly_saving", json!(cost.monthly_saving)),
            (
                "early_deletion_fee_at_most",
                json!(cost.early_deletion_fee_max),
            ),
            ("currency", json!(prices.currency)),
            ("price_source", json!(price_source(prices))),
        ],
        ..Sheet::default()
    }
}

/// `rules` keeps a failed read apart from a workspace without rules.
pub fn lifecycle_sheet(
    settings: &OneLakeSettings,
    rules: Result<&[LifecycleRule], &ApiError>,
) -> Sheet {
    let mut facts = vec![
        ("default_tier", json!(settings.default_tier)),
        ("lifecycle_policy", json!(settings.policy)),
        ("soft_delete", json!(settings.soft_delete)),
        ("soft_delete_days", json!(settings.soft_delete_days)),
        ("empty_values", json!("the service did not send them")),
        ("lifecycle_rules_read", json!(rules.is_ok())),
    ];
    if let Err(e) = rules {
        facts.push(("lifecycle_rules_error", json!(e.to_string())));
    }
    Sheet {
        title: "OneLake settings of the workspace".into(),
        facts,
        columns: vec![
            "rule",
            "enabled",
            "moves",
            "back_to_hot_on_access",
            "applies_to",
        ],
        rows: rules
            .unwrap_or_default()
            .iter()
            .map(|r| {
                let moves: Vec<String> = r
                    .moves
                    .iter()
                    .map(|(tier, days, clock)| {
                        let since = match clock {
                            RuleClock::LastAccess => "the last read",
                            RuleClock::Modified => "the last change",
                            RuleClock::Created => "creation",
                        };
                        format!("{} after {days} days since {since}", tier.api_name())
                    })
                    .collect();
                vec![
                    json!(r.name),
                    json!(r.enabled),
                    json!(moves.join("; ")),
                    json!(r.back_to_hot_on_access),
                    json!(if r.prefixes.is_empty() {
                        "whole workspace".to_string()
                    } else {
                        r.prefixes.join("; ")
                    }),
                ]
            })
            .collect(),
    }
}

/// What a read test showed, in one stable word and the service's message.
pub fn access_words(test: Option<&ReadTest>) -> (&'static str, Option<&ApiError>) {
    match test.map(|t| &t.outcome) {
        None => ("not_tested", None),
        Some(ReadOutcome::Listed { .. }) => ("folder_listed", None),
        Some(ReadOutcome::Denied(e)) => ("denied", Some(e)),
        Some(ReadOutcome::TargetMissing(e)) => ("target_missing", Some(e)),
        Some(ReadOutcome::Inconclusive(e)) => ("inconclusive", Some(e)),
    }
}

pub fn shortcut_sheet(
    name: &str,
    home: &ResourceKey,
    shortcuts: &[(ShortcutInfo, Option<ReadTest>)],
    complete: bool,
) -> Sheet {
    Sheet {
        title: format!("Shortcuts: {name}"),
        facts: vec![
            ("every_shortcut_listed", json!(complete)),
            (
                "access",
                json!(
                    "not_tested means nobody tried; folder_listed means this account could list the target folder, not that every file in it can be read"
                ),
            ),
        ],
        columns: vec![
            "shortcut",
            "target_kind",
            "target",
            "storage_paid_by",
            "reads_paid_by",
            "identity",
            "access",
            "access_message",
            "tested_at",
        ],
        rows: shortcuts
            .iter()
            .map(|(s, test)| {
                let (storage, reads) = match s.billing(home) {
                    ShortcutBilling::OtherItem => {
                        ("target item's capacity", "this workspace's capacity")
                    }
                    ShortcutBilling::SameWorkspace => {
                        ("this workspace's capacity", "this workspace's capacity")
                    }
                    ShortcutBilling::OutsideProvider => ("outside provider", "outside provider"),
                    ShortcutBilling::Unknown => ("unknown", "unknown"),
                };
                let identity = match s.identity() {
                    ShortcutIdentity::Reader => "the account that reads",
                    ShortcutIdentity::Connection => "the shortcut's connection",
                    ShortcutIdentity::Unknown => "unknown",
                };
                let (access, message) = access_words(test.as_ref());
                vec![
                    json!(s.full_path()),
                    json!(s.kind()),
                    json!(s.target_text()),
                    json!(storage),
                    json!(reads),
                    json!(identity),
                    json!(access),
                    json!(message.map(ToString::to_string)),
                    time(test.as_ref().map(|t| t.at)),
                ]
            })
            .collect(),
    }
}

pub fn tables_sheet(name: &str, tables: &[TableRef], complete: bool) -> Sheet {
    Sheet {
        title: format!("Tables: {name}"),
        facts: vec![("every_table_listed", json!(complete))],
        columns: vec!["schema", "table", "format", "location"],
        rows: tables
            .iter()
            .map(|t| {
                vec![
                    json!(t.schema),
                    json!(t.name),
                    json!(t.format),
                    json!(t.location),
                ]
            })
            .collect(),
    }
}

const COLUMN_HEAD: [&str; 4] = ["column", "type", "nullable", "partition"];

fn column_rows(columns: &[super::tables_api::TableColumn]) -> Vec<Vec<Value>> {
    columns
        .iter()
        .map(|c| {
            vec![
                json!(c.name),
                json!(c.data_type),
                json!(c.nullable),
                json!(c.is_partition),
            ]
        })
        .collect()
}

pub fn delta_sheet(table: &str, d: &DeltaDetails) -> Sheet {
    Sheet {
        title: format!("Delta table {table}"),
        facts: vec![
            ("format", json!(d.format)),
            ("location", json!(d.location)),
            ("table_id", json!(d.table_id)),
            ("created", time(d.created)),
            ("updated", time(d.updated)),
        ],
        columns: COLUMN_HEAD.to_vec(),
        rows: column_rows(&d.columns),
    }
}

pub fn iceberg_sheet(table: &str, d: &IcebergDetails) -> Sheet {
    let current = d.snapshots.iter().find(|s| s.is_current);
    Sheet {
        title: format!("Iceberg table {table}"),
        facts: vec![
            ("format_version", json!(d.format_version)),
            ("location", json!(d.location)),
            ("metadata_location", json!(d.metadata_location)),
            ("table_id", json!(d.table_id)),
            ("updated", time(d.updated)),
            ("made_from_delta", json!(d.made_from_delta)),
            ("snapshots", json!(d.snapshots.len())),
            ("current_snapshot", json!(current.map(|s| s.id.clone()))),
            ("rows", json!(current.and_then(|s| s.total_records))),
        ],
        columns: COLUMN_HEAD.to_vec(),
        rows: column_rows(&d.columns),
    }
}

fn duration(d: &DurationSetting) -> (Value, &'static str) {
    match d {
        DurationSetting::Set { hours } => (json!(hours), "set on the table"),
        DurationSetting::Default { hours } => (json!(hours), "Delta default"),
        DurationSetting::Unreadable(raw) => (json!(raw), "not understood"),
        DurationSetting::Unknown => (Value::Null, "unknown"),
    }
}

/// `mirror` is `None` for an item that is not a mirror, and holds the reason
/// when its settings could not be read.
pub fn retention_sheet(
    name: &str,
    mirror: Option<Result<&MirrorSettings, String>>,
    tables: &[TableRetention],
    every_table_read: bool,
) -> Sheet {
    let mut facts = Vec::new();
    match mirror {
        None => {}
        Some(Err(why)) => {
            facts.push(("mirror_setting_read", json!(false)));
            facts.push(("mirror_setting_error", json!(why)));
            facts.push((
                "mirror_retention_note",
                json!(
                    "the mirror's retention setting could not be read. Times below assume 1 day."
                ),
            ));
        }
        Some(Ok(m)) => {
            facts.push(("mirror_source", json!(m.source_type)));
            facts.push(("mirror_retention_days", json!(m.retention_days)));
            if m.retention_days.is_none() {
                facts.push((
                    "mirror_retention_note",
                    json!("not set in the mirror's definition: 1 day for a mirror made in the portal since mid-June 2025, otherwise 7. Times below assume 1 day."),
                ));
            }
        }
    }
    facts.push((
        "safe_since",
        json!("queries back to this time are safe with these settings; older ones can fail after a VACUUM"),
    ));
    facts.push(("every_table_read", json!(every_table_read)));
    Sheet {
        title: format!("Retention: {name}"),
        facts,
        columns: vec![
            "table",
            "safe_since",
            "old_files_hours",
            "old_files_from",
            "history_hours",
            "history_from",
            "oldest_version",
            "last_vacuum",
        ],
        rows: tables
            .iter()
            .map(|t| {
                let (files, files_from) = duration(&t.old_files);
                let (history, history_from) = duration(&t.history);
                vec![
                    json!(t.table),
                    time(t.safe_since),
                    files,
                    json!(files_from),
                    history,
                    json!(history_from),
                    json!(t.oldest_version),
                    time(t.last_vacuum),
                ]
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostile_name_is_harmless_in_every_format() {
        let sheet = Sheet {
            title: "t".into(),
            facts: vec![("n", json!(1))],
            columns: vec!["name", "bytes"],
            rows: vec![vec![json!("=cmd|'/c calc'!A1\u{1b}[2J"), Value::Null]],
        };
        let csv = sheet.to_csv();
        assert!(csv.lines().nth(1).unwrap().contains("'=cmd"));
        assert!(!csv.contains('\u{1b}'));
        assert!(!sheet.to_markdown().contains('\u{1b}'));
        let back: Value = serde_json::from_str(&sheet.to_json()).unwrap();
        assert_eq!(back["rows"][0]["bytes"], Value::Null);
        assert_eq!(back["summary"]["n"], 1);
    }

    #[test]
    fn a_partial_report_says_so_in_its_csv() {
        let mut sheet = Sheet {
            facts: vec![("every_table_listed", json!(true))],
            columns: vec!["table"],
            ..Sheet::default()
        };
        assert_eq!(sheet.to_csv(), "table\n");
        sheet.facts = vec![("every_table_listed", json!(false))];
        assert!(
            sheet
                .to_csv()
                .starts_with("# PARTIAL: see every_table_listed")
        );
    }

    #[test]
    fn unread_rules_are_not_an_empty_list() {
        let settings = OneLakeSettings::default();
        let refused = ApiError::InvalidResponse("refused".into());
        let sheet = lifecycle_sheet(&settings, Err(&refused));
        assert!(
            sheet
                .to_csv()
                .starts_with("# PARTIAL: see lifecycle_rules_read")
        );
        assert!(sheet.to_markdown().contains("refused"));
        let none = lifecycle_sheet(&settings, Ok(&[]));
        assert!(!none.to_csv().contains("PARTIAL"));
    }

    #[test]
    fn a_retention_copy_names_what_was_not_read() {
        let sheet = retention_sheet("m", Some(Err("refused".into())), &[], false);
        assert!(
            sheet
                .to_csv()
                .starts_with("# PARTIAL: see mirror_setting_read; every_table_read")
        );
        assert!(sheet.to_markdown().contains("refused"));
        let whole = retention_sheet("m", None, &[], true);
        assert!(!whole.to_csv().contains("PARTIAL"));
    }

    #[test]
    fn an_untested_shortcut_never_reads_as_accessible() {
        assert_eq!(access_words(None).0, "not_tested");
        let listed = ReadTest {
            outcome: ReadOutcome::Listed { empty: false },
            at: DateTime::default(),
        };
        assert_eq!(access_words(Some(&listed)).0, "folder_listed");
    }
}
