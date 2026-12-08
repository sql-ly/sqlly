//! `GRAPH.EXPLAIN` / `GRAPH.PROFILE` replies as plan steps.
//!
//! FalkorDB answers both with one text line per operation, indented four
//! spaces per level under its parent:
//!
//! ```text
//! Project | Records produced: 2, Execution time: 0.004666 ms
//!     Conditional Traverse | (a)->(b) | Records produced: 2, Execution time: 0.511083 ms
//!         Node By Label Scan | (a:Person) | Records produced: 3, Execution time: 0.004334 ms
//! ```
//!
//! `EXPLAIN` lines carry only the operation and its detail.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    /// Nesting level (0 = root).
    pub depth: usize,
    pub operation: String,
    /// The operation's argument (`(a)->(b)`, `(a:Person)`), when shown.
    pub detail: Option<String>,
    /// `PROFILE` only.
    pub records: Option<i64>,
    /// `PROFILE` only, milliseconds.
    pub time_ms: Option<f64>,
}

/// Spaces per plan level.
const INDENT: usize = 4;

/// Parse the reply lines (one element per line, as the server sends them).
pub fn parse_plan<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<PlanStep> {
    let mut out = Vec::new();
    for raw in lines {
        // A reply may also arrive as one newline-joined text.
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            let mut parts: Vec<&str> = line.trim().split(" | ").map(str::trim).collect();
            let mut records = None;
            let mut time_ms = None;
            if let Some(last) = parts.last()
                && last.starts_with("Records produced")
            {
                for field in last.split(',') {
                    let field = field.trim();
                    if let Some(n) = field.strip_prefix("Records produced:") {
                        records = n.trim().parse().ok();
                    } else if let Some(t) = field.strip_prefix("Execution time:") {
                        time_ms = t.trim().trim_end_matches("ms").trim().parse().ok();
                    }
                }
                parts.pop();
            }
            let operation = parts.first().copied().unwrap_or_default().to_string();
            let detail = (parts.len() > 1).then(|| parts[1..].join(" | "));
            out.push(PlanStep {
                depth: indent / INDENT,
                operation,
                detail,
                records,
                time_ms,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_lines() {
        let steps = parse_plan([
            "Project",
            "    Conditional Traverse | (a)->(b)",
            "        Filter",
            "            Node By Label Scan | (a:Person)",
        ]);
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[1].operation, "Conditional Traverse");
        assert_eq!(steps[1].detail.as_deref(), Some("(a)->(b)"));
        assert_eq!(
            steps.iter().map(|s| s.depth).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert!(steps.iter().all(|s| s.records.is_none()));
    }

    #[test]
    fn profile_lines() {
        let steps = parse_plan([
            "Project | Records produced: 2, Execution time: 0.004666 ms",
            "    Conditional Traverse | (a)->(b) | Records produced: 2, Execution time: 0.511083 ms",
        ]);
        assert_eq!(steps[0].operation, "Project");
        assert_eq!(steps[0].detail, None);
        assert_eq!(steps[0].records, Some(2));
        assert_eq!(steps[1].detail.as_deref(), Some("(a)->(b)"));
        assert!((steps[1].time_ms.unwrap() - 0.511083).abs() < 1e-9);
        // One newline-joined text reads the same.
        assert_eq!(parse_plan(["Project\n    Filter"]).len(), 2);
        assert!(parse_plan(["", "  "]).is_empty());
    }
}
