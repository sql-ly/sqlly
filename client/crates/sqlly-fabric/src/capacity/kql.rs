//! KQL over an eventhouse table that receives capacity events.
//!
//! A client cannot subscribe to capacity events itself: they go to an
//! eventstream or an activator. The supported way to read them is an
//! eventstream that writes to a KQL database, so every reader here is a
//! query over that table.
//!
//! The event's fields arrive as columns, or inside a `data` column when the
//! whole event is stored. The queries accept both.

/// Longest history a query may ask for. A week of Summary events is about
/// 20,000 rows for each capacity.
pub const MAX_HOURS: u32 = 24 * 31;
/// Rows a query may return.
pub const MAX_ROWS: u32 = 50_000;

const SUMMARY: &str = "Microsoft.Fabric.Capacity.Summary";
const STATE: &str = "Microsoft.Fabric.Capacity.State";
const OPERATION: &str = "Microsoft.Fabric.CapacityOperationEvents.Operation";

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Number,
    Time,
}

/// `['name']`, with quotes and backslashes escaped; line breaks end the
/// name so nothing after them can run.
pub fn table_ref(name: &str) -> String {
    let line = name.lines().next().unwrap_or_default().trim();
    format!("['{}']", line.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn text_literal(value: &str) -> String {
    let clean: String = value.chars().filter(|c| !c.is_control()).collect();
    format!("'{}'", clean.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The table's events of one type, each field read from its own column or
/// from `data`.
fn source(table: &str, event: &str, fields: &[(&str, Kind)]) -> String {
    let columns: Vec<String> = fields
        .iter()
        .map(|(name, kind)| {
            let both = format!(
                "coalesce(tostring(column_ifexists('{name}', '')), tostring(event_data['{name}']))"
            );
            match kind {
                Kind::Text => format!("{name} = {both}"),
                Kind::Number => format!("{name} = todouble({both})"),
                Kind::Time => format!("{name} = todatetime({both})"),
            }
        })
        .collect();
    format!(
        "{}\n| extend event_data = todynamic(tostring(column_ifexists('data', ''))), event_type = tostring(column_ifexists('type', ''))\n| where isempty(event_type) or event_type == '{event}'\n| project {}",
        table_ref(table),
        columns.join(",\n    ")
    )
}

fn hours(hours: u32) -> u32 {
    hours.clamp(1, MAX_HOURS)
}

fn only_capacity(capacity_id: Option<&str>) -> String {
    capacity_id
        .map(|id| format!("\n| where capacityId =~ {}", text_literal(id)))
        .unwrap_or_default()
}

/// Summary events of the last `last_hours`, duplicates removed.
pub fn summary_windows(table: &str, capacity_id: Option<&str>, last_hours: u32) -> String {
    use Kind::{Number, Text, Time};
    let fields = [
        ("capacityId", Text),
        ("capacityName", Text),
        ("capacitySku", Text),
        ("windowStartTime", Time),
        ("windowEndTime", Time),
        ("baseCapacityUnits", Number),
        ("capacityUnitMs", Number),
        ("interactiveDelayThresholdPercentage", Number),
        ("interactiveRejectionThresholdPercentage", Number),
        ("backgroundRejectionThresholdPercentage", Number),
        ("overageTotalCapacityUnitMs", Number),
        ("utilizationInteractive", Number),
        ("utilizationBackground", Number),
    ];
    format!(
        "{}{}\n| where windowStartTime > ago({}h) and isnotempty(capacityId)\n| summarize take_any(*) by windowStartTime, windowEndTime, capacityId\n| top {MAX_ROWS} by windowStartTime desc",
        source(table, SUMMARY, &fields),
        only_capacity(capacity_id),
        hours(last_hours),
    )
}

/// The newest state change of each capacity.
pub fn latest_states(table: &str) -> String {
    use Kind::{Text, Time};
    let fields = [
        ("capacityId", Text),
        ("capacityName", Text),
        ("transitionTime", Time),
        ("capacityState", Text),
        ("stateChangeReason", Text),
    ];
    format!(
        "{}\n| where isnotempty(capacityId) and isnotempty(capacityState)\n| summarize arg_max(transitionTime, *) by capacityId",
        source(table, STATE, &fields),
    )
}

/// Usage by day, workspace and item from operation events, for chargeback.
/// An event delivered twice counts once. The CU of an event is that of its
/// window, so two windows of one operation are two amounts and both count.
pub fn usage(table: &str, capacity_id: Option<&str>, last_hours: u32) -> String {
    use Kind::{Number, Text, Time};
    let fields = [
        ("capacityId", Text),
        ("capacityName", Text),
        ("workspaceId", Text),
        ("workspaceName", Text),
        ("workspaceDomain", Text),
        ("itemId", Text),
        ("itemName", Text),
        ("itemKind", Text),
        ("billingMode", Text),
        ("releaseType", Text),
        ("operationId", Text),
        ("operationName", Text),
        ("operationStartTime", Time),
        ("windowStartTime", Time),
        ("windowEndTime", Time),
        ("capacityUnitMs", Number),
        ("throttlingDelayMs", Number),
    ];
    format!(
        "{}{}\n| where operationStartTime > ago({}h)\n| summarize take_any(*) by operationId, operationName, operationStartTime, itemId, windowStartTime, windowEndTime\n| summarize capacityUnitMs = sum(capacityUnitMs), operations = count_distinct(operationId), throttledOperations = count_distinctif(operationId, throttlingDelayMs > 0) by usageDate = startofday(operationStartTime), capacityId, capacityName, workspaceId, workspaceName, workspaceDomain, itemId, itemName, itemKind, billingMode, releaseType\n| top {MAX_ROWS} by capacityUnitMs desc",
        source(table, OPERATION, &fields),
        only_capacity(capacity_id),
        hours(last_hours),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_values_cannot_leave_their_quotes() {
        assert_eq!(table_ref("a'] | b"), "['a\\'] | b']");
        assert_eq!(table_ref("a\\"), "['a\\\\']");
        assert_eq!(table_ref("a\n.drop table x"), "['a']");
        assert!(summary_windows("t", Some("x' or 1"), 1).contains("=~ 'x\\' or 1'"));
    }

    #[test]
    fn queries_drop_duplicates_and_stay_bounded() {
        let q = summary_windows("capacity", None, 0);
        assert!(q.starts_with("['capacity']"));
        assert!(q.contains("ago(1h)"));
        assert!(q.contains("take_any(*) by windowStartTime, windowEndTime, capacityId"));
        assert!(!q.contains("=~"));
        assert!(usage("ops", None, u32::MAX).contains("ago(744h)"));
        assert!(
            usage("ops", None, 1).contains("itemId, windowStartTime, windowEndTime\n"),
            "two windows of one operation are not duplicates"
        );
        assert!(latest_states("s").contains("arg_max(transitionTime, *) by capacityId"));
    }
}
