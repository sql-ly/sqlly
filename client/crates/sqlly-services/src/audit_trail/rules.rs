//! What Production mode adds on top of read-only: a row limit, no whole-table
//! exports, a reason for seeing a masked value, and statements on record. The
//! first two are off until someone turns them on.
//!
//! Kept in `rules.json` beside the log, so the app and the command line go by
//! the same rules. They guard against mistakes and leave a trace; whoever
//! owns this computer can change them, and every change is recorded first.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{AuditAction, AuditEntry, AuditError, Trail};
use crate::notebook_security::messages::private_fs;

const FILE: &str = "rules.json";
pub const DEFAULT_ROW_LIMIT: u64 = 10_000;
pub const UNMASK_SECONDS: std::ops::RangeInclusive<u32> = 10..=900;

/// Which connections a rule covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Production,
    Everywhere,
}

/// A field a rules file does not name has its default: a file from before a
/// limit existed did not turn it on. [`Origin::Incomplete`] tells the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// Rows one result may hold on a production connection.
    pub row_limit: Option<u64>,
    /// Refuse table exports and database dumps from production.
    pub block_table_export: bool,
    /// Where seeing a masked value needs a reason.
    pub unmask_reason: Scope,
    /// How long an unmasked value stays readable.
    pub unmask_seconds: u32,
    /// Where statements are recorded. On those connections a statement that
    /// cannot be recorded is not run.
    pub record_statements: Scope,
}

/// Where the rules in force come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Nobody saved any.
    Unsaved,
    Saved,
    /// Saved, but the file does not name every rule; those are the defaults.
    Incomplete,
    /// The file cannot be read, so the strict rules apply.
    Unreadable,
}

/// The rules of someone who never saved any: statements on production are
/// recorded and unmasking there needs a reason, but nothing is limited. A file
/// that cannot be read means [`Rules::strict`] instead.
impl Default for Rules {
    fn default() -> Self {
        Self {
            row_limit: None,
            block_table_export: false,
            unmask_reason: Scope::Production,
            unmask_seconds: 60,
            record_statements: Scope::Production,
        }
    }
}

impl Rules {
    /// Every protection on.
    pub fn strict() -> Self {
        Self {
            row_limit: Some(DEFAULT_ROW_LIMIT),
            block_table_export: true,
            unmask_reason: Scope::Everywhere,
            unmask_seconds: 60,
            record_statements: Scope::Production,
        }
    }

    /// The rules in force: the saved ones, [`Rules::default`] when none were
    /// saved, and the strict ones when the file cannot be read. A release
    /// without the trail limits nothing: its page is the only way to a change.
    pub fn load() -> Self {
        if !super::is_on() {
            return Self::default();
        }
        Self::load_from(&Trail::default_location())
    }

    pub fn load_from(trail: &Trail) -> Self {
        Self::load_with_origin(trail).0
    }

    pub fn load_with_origin(trail: &Trail) -> (Self, Origin) {
        let (rules, origin) = match std::fs::read(trail.dir().join(FILE)) {
            Ok(bytes) => match named_rules(&bytes) {
                Some((rules, true)) => (rules, Origin::Saved),
                Some((rules, false)) => (rules, Origin::Incomplete),
                None => (Self::strict(), Origin::Unreadable),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (Self::default(), Origin::Unsaved)
            }
            Err(_) => (Self::strict(), Origin::Unreadable),
        };
        (rules.sane(), origin)
    }

    fn sane(mut self) -> Self {
        self.row_limit = self.row_limit.map(|limit| limit.max(1));
        self.unmask_seconds = self
            .unmask_seconds
            .clamp(*UNMASK_SECONDS.start(), *UNMASK_SECONDS.end());
        self
    }

    /// Record the change with its `reason`, then save it. Nothing changes
    /// when it cannot be recorded.
    pub fn save_to(self, trail: &Trail, reason: &str) -> Result<Self, AuditError> {
        let rules = self.sane();
        let text = serde_json::to_string(&rules).unwrap_or_default();
        trail.append(
            AuditEntry::new(AuditAction::Approval)
                .subject(format!("Production rules changed to {text}"))
                .reason(reason),
        )?;
        let path = trail.dir().join(FILE);
        private_fs::write_atomic(&path, text.as_bytes()).map_err(|e| AuditError::io(&path, &e))?;
        Ok(rules)
    }

    pub fn row_limit_for(&self, production: bool) -> Option<u64> {
        self.row_limit.filter(|_| production)
    }

    pub fn blocks_table_export(&self, production: bool) -> bool {
        production && self.block_table_export
    }

    pub fn records_statements(&self, production: bool) -> bool {
        production || self.record_statements == Scope::Everywhere
    }

    pub fn needs_unmask_reason(&self, production: bool) -> bool {
        production || self.unmask_reason == Scope::Everywhere
    }

    pub fn unmask_time(&self) -> Duration {
        Duration::from_secs(u64::from(self.unmask_seconds))
    }
}

/// The rules in `file`, and whether it names every one. Every version writes
/// all it knows, so a missing one is newer than the file or was taken out by
/// hand. Only a JSON object counts: serde would also read `[]`, as all defaults.
fn named_rules(file: &[u8]) -> Option<(Rules, bool)> {
    let file: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(file).ok()?;
    let known = serde_json::to_value(Rules::default()).ok()?;
    let complete = known
        .as_object()?
        .keys()
        .all(|rule| file.contains_key(rule));
    let rules = serde_json::from_value(serde_json::Value::Object(file)).ok()?;
    Some((rules, complete))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_trail::export::{Filter, newest};

    /// The rules read back from a file with `text` in it.
    fn from_text(text: &str) -> (Rules, Origin) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), text).unwrap();
        Rules::load_with_origin(&Trail::new(dir.path()))
    }

    #[test]
    fn without_a_file_production_is_recorded_but_not_limited() {
        let dir = tempfile::tempdir().unwrap();
        let (rules, origin) = Rules::load_with_origin(&Trail::new(dir.path()));
        assert_eq!((&rules, origin), (&Rules::default(), Origin::Unsaved));
        assert_eq!(rules.row_limit_for(true), None);
        assert!(!rules.blocks_table_export(true));
        assert!(rules.records_statements(true) && !rules.records_statements(false));
        assert!(rules.needs_unmask_reason(true) && !rules.needs_unmask_reason(false));
    }

    #[test]
    fn a_damaged_file_means_the_strict_rules() {
        for damaged in ["", "{ not json", "[]", r#"{"row_limit":"many"}"#] {
            let (rules, origin) = from_text(damaged);
            assert_eq!(origin, Origin::Unreadable, "{damaged}");
            assert_eq!(rules, Rules::strict(), "{damaged}");
        }
        let rules = Rules::strict();
        assert_eq!(rules.row_limit_for(true), Some(DEFAULT_ROW_LIMIT));
        assert_eq!(rules.row_limit_for(false), None);
        assert!(rules.blocks_table_export(true) && !rules.blocks_table_export(false));
        assert!(rules.needs_unmask_reason(false));

        // Something is there, but it is not a file.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        let (rules, origin) = Rules::load_with_origin(&Trail::new(dir.path()));
        assert_eq!((rules, origin), (Rules::strict(), Origin::Unreadable));
    }

    #[test]
    fn a_partial_file_keeps_what_it_names_and_turns_no_limit_on() {
        for (text, wanted) in [
            ("{}", Rules::default()),
            (
                r#"{"row_limit":500}"#,
                Rules {
                    row_limit: Some(500),
                    ..Rules::default()
                },
            ),
            (
                r#"{"block_table_export":true}"#,
                Rules {
                    block_table_export: true,
                    ..Rules::default()
                },
            ),
            (
                r#"{"unmask_reason":"everywhere"}"#,
                Rules {
                    unmask_reason: Scope::Everywhere,
                    ..Rules::default()
                },
            ),
            (
                r#"{"unmask_seconds":30}"#,
                Rules {
                    unmask_seconds: 30,
                    ..Rules::default()
                },
            ),
            (
                r#"{"record_statements":"everywhere"}"#,
                Rules {
                    record_statements: Scope::Everywhere,
                    ..Rules::default()
                },
            ),
        ] {
            assert_eq!(from_text(text), (wanted, Origin::Incomplete), "{text}");
        }
    }

    #[test]
    fn saved_rules_come_back_as_they_were() {
        for rules in [Rules::default(), Rules::strict()] {
            let dir = tempfile::tempdir().unwrap();
            let trail = Trail::new(dir.path());
            rules.clone().save_to(&trail, "test").unwrap();
            assert_eq!(Rules::load_with_origin(&trail), (rules, Origin::Saved));
        }
    }

    #[test]
    fn a_change_is_recorded_with_its_reason_and_kept_in_range() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        let loose = Rules {
            row_limit: Some(0),
            unmask_seconds: 86_400,
            unmask_reason: Scope::Production,
            record_statements: Scope::Everywhere,
            ..Rules::default()
        };
        loose.save_to(&trail, "quarter end").unwrap();
        let rules = Rules::load_from(&trail);
        assert_eq!((rules.row_limit, rules.unmask_seconds), (Some(1), 900));
        assert!(rules.needs_unmask_reason(true) && !rules.needs_unmask_reason(false));
        assert!(rules.records_statements(false));
        let page = newest(&trail, &Filter::default(), 5).unwrap();
        assert_eq!(page.entries[0].entry.reason.as_deref(), Some("quarter end"));
    }

    #[test]
    fn a_change_that_cannot_be_recorded_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(Rules::default().save_to(&Trail::new(&file), "x").is_err());
    }
}
