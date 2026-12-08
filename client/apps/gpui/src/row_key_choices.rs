//! Row keys the user picked for tables without a primary key, remembered per
//! connection, database, schema and table and saved across sessions.
//!
//! Every row-edit open request carries the choices for its connection and
//! database ([`chosen_keys_for`]); the service uses one only when the resolved
//! table really has no primary key.

use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use sqlly_core::ConnectionProfile;
use sqlly_services::row_editing::{
    ChosenRowKey, RowEditColumn, RowEditOpenOutcome, RowEditSession, RowKeyChoice, TableTarget,
};

use crate::host_storage::StorageArea;

const FILE: &str = "row-key-choices.json";
/// Oldest choices fall off past this many tables.
const CAP: usize = 512;

/// Which connection and database a choice belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowKeyScope {
    pub connection_id: String,
    pub database: String,
}

impl RowKeyScope {
    pub fn from_profile(profile: &ConnectionProfile) -> Self {
        Self {
            connection_id: profile.id.0.to_string(),
            database: profile.database.clone().unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowKeyEntry {
    pub scope: RowKeyScope,
    pub target: TableTarget,
    pub columns: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RowKeyChoiceStore {
    #[serde(default)]
    pub entries: Vec<RowKeyEntry>,
}

impl RowKeyChoiceStore {
    /// The choices that apply to requests on this connection and database.
    pub fn chosen_for(&self, scope: &RowKeyScope) -> Vec<ChosenRowKey> {
        self.entries
            .iter()
            .filter(|entry| &entry.scope == scope)
            .map(|entry| ChosenRowKey {
                target: entry.target.clone(),
                columns: entry.columns.clone(),
            })
            .collect()
    }

    pub fn get(&self, scope: &RowKeyScope, target: &TableTarget) -> Option<&[String]> {
        self.entries
            .iter()
            .find(|entry| &entry.scope == scope && &entry.target == target)
            .map(|entry| entry.columns.as_slice())
    }

    /// Records (or replaces) the choice for one table; newest first.
    pub fn remember(&mut self, scope: RowKeyScope, key: ChosenRowKey) {
        self.entries
            .retain(|entry| !(entry.scope == scope && entry.target == key.target));
        self.entries.insert(
            0,
            RowKeyEntry {
                scope,
                target: key.target,
                columns: key.columns,
            },
        );
        self.entries.truncate(CAP);
    }
}

struct Loaded {
    store: RowKeyChoiceStore,
    /// False when the saved file exists but could not be parsed: keep the
    /// choices for this session only and never overwrite the user's file.
    writable: bool,
}

fn global() -> &'static Mutex<Loaded> {
    static STORE: OnceLock<Mutex<Loaded>> = OnceLock::new();
    STORE.get_or_init(|| {
        let loaded = match crate::host_storage::load_text(StorageArea::Data, FILE) {
            None => Loaded {
                store: RowKeyChoiceStore::default(),
                writable: true,
            },
            Some(text) => match serde_json::from_str(&text) {
                Ok(store) => Loaded {
                    store,
                    writable: true,
                },
                Err(err) => {
                    tracing::warn!("row key choices unreadable, not saving over them: {err}");
                    Loaded {
                        store: RowKeyChoiceStore::default(),
                        writable: false,
                    }
                }
            },
        };
        Mutex::new(loaded)
    })
}

/// The user's row-key choices for this profile's connection and database.
pub fn chosen_keys_for(profile: &ConnectionProfile) -> Vec<ChosenRowKey> {
    let scope = RowKeyScope::from_profile(profile);
    global()
        .lock()
        .map(|loaded| loaded.store.chosen_for(&scope))
        .unwrap_or_default()
}

/// The columns the user picked for `target`, when they picked any.
pub fn chosen_columns(profile: &ConnectionProfile, target: &TableTarget) -> Option<Vec<String>> {
    let scope = RowKeyScope::from_profile(profile);
    global()
        .lock()
        .ok()?
        .store
        .get(&scope, target)
        .map(<[String]>::to_vec)
}

/// Remembers a choice and saves it. A failed save keeps the choice for this
/// session and returns the error for the status bar.
pub fn remember(profile: &ConnectionProfile, key: ChosenRowKey) -> Result<(), String> {
    let scope = RowKeyScope::from_profile(profile);
    let Ok(mut loaded) = global().lock() else {
        return Ok(());
    };
    loaded.store.remember(scope, key);
    if !loaded.writable {
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&loaded.store).map_err(|err| err.to_string())?;
    crate::host_storage::store_text(StorageArea::Data, FILE, &text)
}

/// Whether an open outcome means "ask the user for a row key": the picker
/// payload plus the localized reason to show above it. `None` for an
/// editable session or a plain refusal.
pub fn key_request(outcome: &RowEditOpenOutcome) -> Option<(RowKeyChoice, String)> {
    match outcome {
        RowEditOpenOutcome::NotEditable {
            reason,
            message,
            key_choice: Some(choice),
        } => Some((
            (**choice).clone(),
            crate::localization::stored_message_or(message.as_ref(), reason.clone()),
        )),
        _ => None,
    }
}

/// A result's base table that has no primary key, learned from the result
/// slot's metadata read. The grid's row menu offers Change Row Key Columns…
/// for it once the user has picked a key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeylessTable {
    pub target: TableTarget,
    /// The table's columns, with the result ordinals the picker needs.
    pub columns: Vec<RowEditColumn>,
}

impl KeylessTable {
    /// The session's table when it has no primary key; `None` for a table
    /// with one, so a real key is never offered for change.
    pub fn from_session(session: &RowEditSession) -> Option<Self> {
        let has_primary_key = !session.key_columns.is_empty()
            || session.columns.iter().any(|column| column.is_primary_key);
        (!has_primary_key).then(|| Self {
            target: session.target.clone(),
            columns: session.columns.clone(),
        })
    }

    /// The picker payload with `current` (the remembered key) ticked.
    pub fn change_choice(&self, current: Vec<String>) -> RowKeyChoice {
        sqlly_services::row_editing::key_choice_for(&self.target, &self.columns, &[], current)
    }
}

/// One result slot's keyless table, filled in the background and read each
/// time the grid menu opens.
pub type SharedKeylessTable = std::rc::Rc<std::cell::RefCell<Option<KeylessTable>>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(connection: &str, database: &str) -> RowKeyScope {
        RowKeyScope {
            connection_id: connection.into(),
            database: database.into(),
        }
    }

    fn key(schema: &str, table: &str, columns: &[&str]) -> ChosenRowKey {
        ChosenRowKey {
            target: TableTarget {
                schema: schema.into(),
                table: table.into(),
            },
            columns: columns.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn choices_are_scoped_to_connection_and_database() {
        let mut store = RowKeyChoiceStore::default();
        store.remember(scope("c1", "sales"), key("dbo", "tag", &["code"]));
        store.remember(scope("c1", "hr"), key("dbo", "tag", &["id2"]));
        store.remember(scope("c2", "sales"), key("dbo", "tag", &["other"]));

        let chosen = store.chosen_for(&scope("c1", "sales"));
        assert_eq!(chosen, vec![key("dbo", "tag", &["code"])]);
        assert!(store.chosen_for(&scope("c3", "sales")).is_empty());
    }

    #[test]
    fn remembering_again_replaces_the_tables_previous_choice() {
        let mut store = RowKeyChoiceStore::default();
        let s = scope("c1", "db");
        store.remember(s.clone(), key("dbo", "tag", &["code"]));
        store.remember(s.clone(), key("dbo", "other", &["x"]));
        store.remember(s.clone(), key("dbo", "tag", &["grp", "code"]));
        let target = key("dbo", "tag", &[]).target;
        assert_eq!(
            store.get(&s, &target),
            Some(&["grp".to_string(), "code".to_string()][..])
        );
        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].target, target, "newest first");
    }

    #[test]
    fn store_round_trips_through_json() {
        let mut store = RowKeyChoiceStore::default();
        store.remember(scope("c1", "db"), key("public", "t", &["a", "b"]));
        let text = serde_json::to_string(&store).unwrap();
        let back: RowKeyChoiceStore = serde_json::from_str(&text).unwrap();
        assert_eq!(back, store);
        let empty: RowKeyChoiceStore = serde_json::from_str("{}").unwrap();
        assert!(empty.entries.is_empty());
    }

    #[test]
    fn store_is_capped() {
        let mut store = RowKeyChoiceStore::default();
        for n in 0..(CAP + 5) {
            store.remember(scope("c", "d"), key("s", &format!("t{n}"), &["a"]));
        }
        assert_eq!(store.entries.len(), CAP);
        assert_eq!(store.entries[0].target.table, format!("t{}", CAP + 4));
    }

    fn choice() -> RowKeyChoice {
        RowKeyChoice {
            target: key("dbo", "tag", &[]).target,
            columns: Vec::new(),
            suggested: vec!["code".into()],
            previous: Vec::new(),
        }
    }

    #[test]
    fn a_refusal_carrying_a_key_choice_opens_the_picker() {
        let outcome = RowEditOpenOutcome::NotEditable {
            reason: "[dbo].[tag] has no primary key; rows cannot be identified safely".into(),
            message: None,
            key_choice: Some(Box::new(choice())),
        };
        let (picked, notice) = key_request(&outcome).expect("asks for a key");
        assert_eq!(picked, choice());
        assert!(notice.contains("no primary key"));
    }

    fn session(key_columns: &[&str], primary: &[&str]) -> RowEditSession {
        let column = |name: &str, ordinal: usize| RowEditColumn {
            name: name.into(),
            data_type: "int".into(),
            char_max_length: None,
            precision: None,
            scale: None,
            nullable: false,
            is_primary_key: primary.contains(&name),
            is_identity: false,
            is_computed: false,
            is_rowversion: false,
            default_definition: None,
            result_ordinal: Some(ordinal),
            enum_values: Vec::new(),
        };
        RowEditSession {
            target: key("dbo", "tag", &[]).target,
            key_columns: key_columns.iter().map(|c| c.to_string()).collect(),
            rowversion_column: None,
            columns: vec![column("grp", 0), column("code", 1)],
            original_row: Vec::new(),
            foreign_keys: Vec::new(),
            fk_display: Vec::new(),
            check_constraints: Vec::new(),
            incoming_foreign_keys: Vec::new(),
        }
    }

    #[test]
    fn only_a_table_without_a_primary_key_is_keyless() {
        assert!(KeylessTable::from_session(&session(&["grp"], &["grp"])).is_none());
        assert!(KeylessTable::from_session(&session(&[], &["grp"])).is_none());
        let keyless = KeylessTable::from_session(&session(&[], &[])).expect("no primary key");
        assert_eq!(keyless.target, key("dbo", "tag", &[]).target);
    }

    #[test]
    fn changing_the_key_preloads_the_current_choice() {
        let keyless = KeylessTable::from_session(&session(&[], &[])).unwrap();
        let choice = keyless.change_choice(vec!["code".into()]);
        let offered: Vec<&str> = choice.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(offered, vec!["grp", "code"]);
        assert_eq!(choice.preselected(), vec!["code".to_string()]);
    }

    #[test]
    fn a_plain_refusal_does_not_open_the_picker() {
        let outcome = RowEditOpenOutcome::NotEditable {
            reason: "views are read-only".into(),
            message: None,
            key_choice: None,
        };
        assert!(key_request(&outcome).is_none());
    }
}
