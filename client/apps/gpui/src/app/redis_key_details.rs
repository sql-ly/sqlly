//! The lookups behind what is inside a Redis key: the fields, members,
//! recent entry IDs or JSON paths an argument slot offers, a key's hover
//! card (type, TTL, size, memory, encoding and a short preview) and the
//! server's function names. Each runs one bounded read-only command on the
//! active profile and files the answer into its catalog
//! (`sqlly_intel::redis_complete::contents`), then refreshes an open popup
//! or hover card in place.

use std::sync::Arc;

use gpui::Context;
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::redis_complete::contents::{
    MAX_CONTENT_ITEMS, PREVIEW_ITEMS, clip_preview, json_paths, parse_function_list,
    preview_columns, preview_command,
};
use sqlly_intel::redis_complete::{
    ContentKind, DetailRequest, KeyDetail, KeyPeek, ValueCatalog, ValueRequest, written_keys,
};

use super::AppView;
use crate::tool_dialog::{ToolDialogContext, ToolQueryOutcome, ToolQuerySet};

/// Libraries `FUNCTION LIST` reports at most for completion.
const FUNCTION_LIBRARY_CAP: usize = 500;

/// A cell as plain text; `None` for a missing value.
fn cell_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

/// The cells of `column` in one set, `None` per missing value; empty when
/// the column is not there.
fn column_cells(set: &ToolQuerySet, column: &str) -> Vec<Option<String>> {
    let Some(index) = set.columns.iter().position(|c| c.name == column) else {
        return Vec::new();
    };
    set.rows
        .iter()
        .map(|row| row.get(index).and_then(cell_text))
        .collect()
}

/// What a contents lookup found: the names in the first set (and, for a
/// JSON document, the nested names in the second). A refusal or an answer
/// for a key of another type is an empty list.
pub(super) fn contents_from_outcome(kind: ContentKind, outcome: &ToolQueryOutcome) -> Vec<String> {
    let Some(first) = outcome.sets.first() else {
        return Vec::new();
    };
    let names: Vec<String> = column_cells(first, kind.lookup_column())
        .into_iter()
        .flatten()
        .collect();
    let mut names = if kind == ContentKind::JsonPath {
        let nested = outcome
            .sets
            .get(1)
            .map(|set| column_cells(set, "value"))
            .unwrap_or_default();
        json_paths(&names, &nested)
    } else {
        names
    };
    names.dedup();
    names.truncate(MAX_CONTENT_ITEMS);
    names
}

/// The hover details in a `SQLLY.KEYINFO` answer; `Unavailable` with the
/// server's text when it refused.
pub(super) fn key_detail_from_outcome(outcome: &ToolQueryOutcome) -> KeyDetail {
    let Some(set) = outcome.sets.first().filter(|set| !set.rows.is_empty()) else {
        return KeyDetail::Unavailable(outcome.error.clone().unwrap_or_default());
    };
    let cell = |name: &str| column_cells(set, name).into_iter().next().flatten();
    let number = |name: &str| cell(name).and_then(|text| text.parse::<i64>().ok());
    let kind = cell("type").unwrap_or_else(|| "none".to_string());
    KeyDetail::Ready(Arc::new(KeyPeek {
        preview_pending: kind != "none" && preview_command(&kind, "k").is_some(),
        kind,
        ttl_seconds: number("ttl_seconds"),
        encoding: cell("encoding"),
        memory_bytes: number("memory_bytes"),
        length: number("length"),
        preview: Vec::new(),
    }))
}

/// The preview rows of a [`preview_command`] answer as (name, value).
pub(super) fn preview_from_outcome(
    kind: &str,
    outcome: &ToolQueryOutcome,
) -> Vec<(String, String)> {
    let Some(set) = outcome.sets.first() else {
        return Vec::new();
    };
    let (name_column, value_column) = preview_columns(kind);
    let names = name_column.map(|c| column_cells(set, c));
    let values = value_column.map(|c| column_cells(set, c));
    let rows = names
        .as_ref()
        .or(values.as_ref())
        .map_or(0, Vec::len)
        .min(PREVIEW_ITEMS);
    let at = |cells: &Option<Vec<Option<String>>>, row: usize| {
        cells
            .as_ref()
            .and_then(|cells| cells.get(row).cloned().flatten())
    };
    (0..rows)
        .filter_map(|row| {
            let name = at(&names, row);
            let value = at(&values, row);
            if name.is_none() && value.is_none() {
                // An empty scan page answers one row of NULLs.
                return None;
            }
            Some((
                clip_preview(&name.unwrap_or_default()),
                clip_preview(&value.unwrap_or_default()),
            ))
        })
        .collect()
}

impl AppView {
    /// Run one lookup behind key contents, a key hover or function names.
    pub(super) fn run_redis_detail_request(
        &mut self,
        detail: DetailRequest,
        profile: ConnectionProfile,
        catalog: Arc<ValueCatalog>,
        cx: &mut Context<Self>,
    ) {
        let request = ValueRequest::Detail(detail.clone());
        let services = self.services_for_profile(&profile);
        let context = ToolDialogContext::new(profile, services);
        match detail {
            DetailRequest::Contents {
                database,
                key,
                kind,
            } => {
                crate::tool_dialog::run_query_with_cap(
                    &context,
                    kind.lookup_command(&key),
                    MAX_CONTENT_ITEMS,
                    cx,
                    move |this, outcome, cx| {
                        catalog.request_finished(&request);
                        catalog.set_contents(
                            &database,
                            &key,
                            kind,
                            contents_from_outcome(kind, &outcome),
                        );
                        this.refresh_redis_popups(cx);
                    },
                );
            }
            DetailRequest::Peek { database, key } => {
                let sql = format!(
                    "SQLLY.KEYINFO {}",
                    sqlly_intel::query::safety::redis::quote_argument(key.as_bytes())
                );
                let preview_context = context.clone();
                crate::tool_dialog::run_query_with_cap(
                    &context,
                    sql,
                    1,
                    cx,
                    move |this, outcome, cx| {
                        catalog.request_finished(&request);
                        let detail = key_detail_from_outcome(&outcome);
                        let preview = match &detail {
                            KeyDetail::Ready(peek) if peek.preview_pending => {
                                preview_command(&peek.kind, &key)
                                    .map(|sql| (peek.kind.clone(), sql))
                            }
                            _ => None,
                        };
                        catalog.set_key_detail(&database, &key, detail);
                        this.refresh_redis_key_hovers(cx);
                        if let Some((kind, sql)) = preview {
                            this.run_redis_key_preview(
                                &preview_context,
                                catalog,
                                database,
                                key,
                                kind,
                                sql,
                                cx,
                            );
                        }
                    },
                );
            }
            DetailRequest::Functions => {
                crate::tool_dialog::run_query_with_cap(
                    &context,
                    "FUNCTION LIST".to_string(),
                    FUNCTION_LIBRARY_CAP,
                    cx,
                    move |this, outcome, cx| {
                        catalog.request_finished(&request);
                        match (&outcome.error, outcome.sets.first()) {
                            (None, Some(set)) => {
                                let rows: Vec<String> =
                                    column_cells(set, "value").into_iter().flatten().collect();
                                catalog.set_functions(parse_function_list(&rows));
                            }
                            _ => catalog.mark_functions_denied(),
                        }
                        this.log.log_verbose(
                            "intellisense",
                            &format!(
                                "Redis function list: {}",
                                outcome.error.as_deref().unwrap_or("loaded")
                            ),
                        );
                        this.refresh_redis_popups(cx);
                    },
                );
            }
        }
    }

    /// The second, type-specific read of a key hover: its first elements.
    #[allow(clippy::too_many_arguments)]
    fn run_redis_key_preview(
        &mut self,
        context: &ToolDialogContext,
        catalog: Arc<ValueCatalog>,
        database: String,
        key: String,
        kind: String,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        crate::tool_dialog::run_query_with_cap(
            context,
            sql,
            PREVIEW_ITEMS,
            cx,
            move |this, outcome, cx| {
                catalog.set_key_preview(&database, &key, preview_from_outcome(&kind, &outcome));
                this.refresh_redis_key_hovers(cx);
            },
        );
    }

    /// A key-detail lookup answered: refill an open key hover card.
    pub(super) fn refresh_redis_key_hovers(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            tab.editor.update(cx, |editor, cx| {
                editor.refresh_redis_key_hover(cx);
            });
        }
    }

    /// A run on `tab_idx` finished: forget the contents and hover details of
    /// the keys its write commands name (every key when it may have touched
    /// ones it does not name), and the function list after a library change.
    pub(super) fn forget_redis_written_details(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(profile) = self
            .active_profile
            .as_ref()
            .filter(|p| p.database_type.is_command_engine())
        else {
            return;
        };
        let Some(catalog) = self.redis_intellisense.values_for(profile.id.0) else {
            return;
        };
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        let database = profile.database.clone().unwrap_or_else(|| "0".into());
        let context = self.redis_completion_context();
        let written = written_keys(tab.editor.read(cx).text(), &context.vocabulary);
        catalog.forget_written(&database, &written);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(columns: &[&str], rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
        ToolQuerySet {
            columns: columns
                .iter()
                .map(|name| sqlly_core::ResultColumn {
                    name: (*name).to_string(),
                    data_type: "string".to_string(),
                    nullable: true,
                })
                .collect(),
            rows,
        }
    }

    fn s(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    #[test]
    fn contents_answers_become_names() {
        let fields = ToolQueryOutcome {
            sets: vec![set(
                &["index", "value"],
                vec![
                    vec![CellValue::I64(0), s("name")],
                    vec![CellValue::I64(1), s("age")],
                ],
            )],
            error: None,
        };
        assert_eq!(
            contents_from_outcome(ContentKind::HashField, &fields),
            ["name", "age"]
        );
        let stream = ToolQueryOutcome {
            sets: vec![set(
                &["id", "fields"],
                vec![vec![s("2-0"), s("{}")], vec![s("1-0"), s("{}")]],
            )],
            error: None,
        };
        assert_eq!(
            contents_from_outcome(ContentKind::StreamId, &stream),
            ["2-0", "1-0"]
        );
        let json = ToolQueryOutcome {
            sets: vec![
                set(
                    &["index", "value"],
                    vec![
                        vec![CellValue::I64(0), s("a")],
                        vec![CellValue::I64(1), s("b")],
                    ],
                ),
                set(
                    &["index", "value"],
                    vec![
                        vec![CellValue::I64(0), CellValue::Null],
                        vec![CellValue::I64(1), s("[\"c\"]")],
                    ],
                ),
            ],
            error: None,
        };
        assert_eq!(
            contents_from_outcome(ContentKind::JsonPath, &json),
            ["$.a", "$.b", "$.b.c"]
        );
        let refused = ToolQueryOutcome {
            sets: Vec::new(),
            error: Some("WRONGTYPE".into()),
        };
        assert!(contents_from_outcome(ContentKind::SetMember, &refused).is_empty());
    }

    #[test]
    fn key_info_answers_become_hover_details() {
        let info = ToolQueryOutcome {
            sets: vec![set(
                &[
                    "key",
                    "type",
                    "ttl_seconds",
                    "encoding",
                    "memory_bytes",
                    "length",
                ],
                vec![vec![
                    s("user:1"),
                    s("hash"),
                    CellValue::Null,
                    s("listpack"),
                    CellValue::I64(96),
                    CellValue::I64(3),
                ]],
            )],
            error: None,
        };
        let KeyDetail::Ready(peek) = key_detail_from_outcome(&info) else {
            panic!("ready");
        };
        assert_eq!(peek.kind, "hash");
        assert_eq!(peek.ttl_seconds, None);
        assert_eq!(peek.memory_bytes, Some(96));
        assert_eq!(peek.length, Some(3));
        assert!(peek.preview_pending);
        let refused = ToolQueryOutcome {
            sets: Vec::new(),
            error: Some("NOPERM this user has no permissions".into()),
        };
        assert_eq!(
            key_detail_from_outcome(&refused),
            KeyDetail::Unavailable("NOPERM this user has no permissions".into())
        );
    }

    #[test]
    fn previews_read_the_columns_of_each_type() {
        let hash = ToolQueryOutcome {
            sets: vec![set(
                &["cursor", "field", "value"],
                vec![
                    vec![s("0"), s("name"), s("Ada")],
                    vec![s("0"), s("age"), s("36")],
                ],
            )],
            error: None,
        };
        assert_eq!(
            preview_from_outcome("hash", &hash),
            [
                ("name".to_string(), "Ada".to_string()),
                ("age".to_string(), "36".to_string())
            ]
        );
        let string = ToolQueryOutcome {
            sets: vec![set(&["result"], vec![vec![s("hello\nworld")]])],
            error: None,
        };
        assert_eq!(
            preview_from_outcome("string", &string),
            [(String::new(), "hello world".to_string())]
        );
        let empty_set = ToolQueryOutcome {
            sets: vec![set(
                &["cursor", "member"],
                vec![vec![s("0"), CellValue::Null]],
            )],
            error: None,
        };
        assert!(preview_from_outcome("set", &empty_set).is_empty());
    }
}
