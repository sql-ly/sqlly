//! The hover card for a Redis key name: its type, TTL, length, memory,
//! encoding and first few elements, fetched lazily the first time the
//! pointer rests on the key (one bounded lookup, kept for a few seconds)
//! and filled in place when the answer lands.

use gpui::Context;
use sqlly_intel::intellisense::{HoverColumn, HoverInfo};
use sqlly_intel::redis_complete::{KeyDetail, KeyPeek, key_hover_target};

use super::{SqlEditor, SqlEditorEvent};

/// A Redis type as the card's title shows it.
fn kind_title(kind: &str) -> String {
    let shown = match kind {
        "ReJSON-RL" | "json" => "JSON".to_string(),
        "zset" => crate::localization::text("explorer.redis_key_view.sorted_set_kind"),
        other => other.to_string(),
    };
    crate::localization::format(
        "editor.info_cards.redis_key_kind",
        &[("kind", &shown.to_uppercase())],
    )
}

fn fact(label_key: &str, value: &str) -> String {
    crate::localization::format(
        "editor.info_cards.redis_key_fact",
        &[
            ("label", &crate::localization::text(label_key)),
            ("value", &value.to_string()),
        ],
    )
}

fn ready_card(key: &str, peek: &KeyPeek) -> HoverInfo {
    if peek.is_missing() {
        return HoverInfo::Relation {
            kind_label: crate::localization::text("editor.info_cards.redis_key_label"),
            name: key.to_string(),
            details: vec![crate::localization::text(
                "editor.info_cards.redis_key_missing",
            )],
            columns: Vec::new(),
            more_columns: 0,
        };
    }
    let ttl = match peek.ttl_seconds {
        Some(ttl) => crate::localization::format(
            "explorer.redis_key_view.ttl_value",
            &[
                ("duration", &crate::schema_tree::redis::ttl_text(ttl)),
                ("seconds", &ttl.to_string()),
            ],
        ),
        None => crate::localization::text("explorer.redis_key_view.no_expiry"),
    };
    let mut details = vec![fact("explorer.redis_key_view.ttl_label", &ttl)];
    if let Some(length) = peek.length {
        details.push(fact(
            "explorer.redis_key_view.length_label",
            &length.to_string(),
        ));
    }
    if let Some(bytes) = peek.memory_bytes {
        details.push(fact(
            "explorer.redis_key_view.memory_label",
            &crate::background_tasks::human_bytes(bytes.max(0) as u64),
        ));
    }
    if let Some(encoding) = &peek.encoding {
        details.push(fact("explorer.redis_key_view.encoding_label", encoding));
    }
    if peek.preview_pending {
        details.push(crate::localization::text(
            "editor.info_cards.redis_key_preview_loading",
        ));
    }
    let columns: Vec<HoverColumn> = peek
        .preview
        .iter()
        .map(|(name, value)| {
            let (name, data_type) = if name.is_empty() {
                (value.clone(), String::new())
            } else {
                (name.clone(), value.clone())
            };
            HoverColumn {
                name,
                data_type,
                nullable: None,
                is_primary_key: false,
                description: None,
            }
        })
        .collect();
    let more_columns = match peek.length {
        Some(length) if peek.kind != "string" && !columns.is_empty() => {
            (length.max(0) as usize).saturating_sub(columns.len())
        }
        _ => 0,
    };
    HoverInfo::Relation {
        kind_label: kind_title(&peek.kind),
        name: key.to_string(),
        details,
        columns,
        more_columns,
    }
}

/// The card for `key` in its current state.
pub(super) fn key_card(key: &str, detail: &KeyDetail) -> HoverInfo {
    let plain = |details: Vec<String>| HoverInfo::Relation {
        kind_label: crate::localization::text("editor.info_cards.redis_key_label"),
        name: key.to_string(),
        details,
        columns: Vec::new(),
        more_columns: 0,
    };
    match detail {
        KeyDetail::Loading => plain(vec![crate::localization::text(
            "editor.info_cards.redis_key_loading",
        )]),
        KeyDetail::Unavailable(reason) => plain(vec![crate::localization::format(
            "editor.info_cards.redis_key_unavailable",
            &[(
                "reason",
                &if reason.trim().is_empty() {
                    "—".to_string()
                } else {
                    reason.trim().to_string()
                },
            )],
        )]),
        KeyDetail::Ready(peek) => ready_card(key, peek),
    }
}

impl SqlEditor {
    /// The key card for the word at `offset` when it is a key name.
    pub(super) fn redis_key_hover(&self, offset: usize) -> Option<(HoverInfo, (usize, usize))> {
        let (key, span) =
            key_hover_target(&self.content, offset, &self.redis_completion.vocabulary)?;
        let detail = self
            .redis_completion
            .values
            .key_detail(&self.redis_completion.database, &key);
        Some((key_card(&key, &detail), span))
    }

    /// Hand the app every lookup the catalog queued (a hover asked for a
    /// key's details).
    pub(super) fn emit_redis_value_requests(&mut self, cx: &mut Context<Self>) {
        if !self.database_type.is_command_engine() {
            return;
        }
        while let Some(request) = self.redis_completion.values.take_queued() {
            cx.emit(SqlEditorEvent::RedisValuesRequested {
                request,
                catalog: self.redis_completion.values.clone(),
            });
        }
    }

    /// A key-detail lookup answered: refill the key card that is showing.
    pub fn refresh_redis_key_hover(&mut self, cx: &mut Context<Self>) {
        if !self.database_type.is_command_engine() {
            return;
        }
        let Some((HoverInfo::Relation { .. }, (start, _))) = &self.hover_info else {
            return;
        };
        let next = self.hover_at(*start);
        if next != self.hover_info {
            self.hover_info = next;
            cx.notify();
        }
        self.emit_redis_value_requests(cx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn details(card: &HoverInfo) -> (&str, &[String], usize, usize) {
        let HoverInfo::Relation {
            kind_label,
            details,
            columns,
            more_columns,
            ..
        } = card
        else {
            panic!("relation card");
        };
        (kind_label, details, columns.len(), *more_columns)
    }

    #[test]
    fn the_card_says_loading_then_shows_the_key() {
        let loading = key_card("user:1", &KeyDetail::Loading);
        assert_eq!(details(&loading).1.len(), 1);
        let peek = KeyPeek {
            kind: "hash".into(),
            ttl_seconds: None,
            encoding: Some("listpack".into()),
            memory_bytes: Some(96),
            length: Some(12),
            preview: vec![("name".into(), "Ada".into()), ("age".into(), "36".into())],
            preview_pending: false,
        };
        let card = key_card("user:1", &KeyDetail::Ready(Arc::new(peek.clone())));
        let (title, lines, columns, more) = details(&card);
        assert!(title.contains("HASH"), "{title}");
        assert_eq!(lines.len(), 4, "ttl, length, memory, encoding: {lines:?}");
        assert_eq!((columns, more), (2, 10));
        // No memory measurement and no encoding: those lines stay out.
        let bare = KeyPeek {
            memory_bytes: None,
            encoding: None,
            preview_pending: true,
            preview: Vec::new(),
            ..peek
        };
        let card = key_card("user:1", &KeyDetail::Ready(Arc::new(bare)));
        let (_, lines, columns, more) = details(&card);
        assert_eq!(lines.len(), 3, "ttl, length, preview loading: {lines:?}");
        assert_eq!((columns, more), (0, 0));
        let gone = KeyPeek {
            kind: "none".into(),
            ..KeyPeek::default()
        };
        assert_eq!(
            details(&key_card("k", &KeyDetail::Ready(Arc::new(gone))))
                .1
                .len(),
            1
        );
        let refused = key_card("k", &KeyDetail::Unavailable("NOPERM no access".into()));
        assert!(details(&refused).1[0].contains("NOPERM no access"));
    }

    #[gpui::test]
    fn hovering_a_key_asks_once_then_fills_the_card(cx: &mut gpui::TestAppContext) {
        use sqlly_intel::redis_complete::{DetailRequest, ValueCatalog, ValueRequest};
        use sqlly_lang::sqlmodel::DatabaseType;

        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        let catalog = Arc::new(ValueCatalog::new());
        let context = Arc::new(crate::app::RedisCompletionContext {
            values: catalog.clone(),
            ..Default::default()
        });
        let request = ValueRequest::Detail(DetailRequest::Peek {
            database: "0".into(),
            key: "user:1".into(),
        });
        view.update(cx, |editor, cx| {
            editor.set_database_type(DatabaseType::Redis, cx);
            editor.set_redis_completion(context.clone(), cx);
            editor.set_text("HGETALL user:1", cx);
            let (card, span) = editor.hover_at(10).expect("key card");
            assert_eq!(span, (8, 14));
            assert_eq!(card, key_card("user:1", &KeyDetail::Loading));
            // The command word keeps its own card.
            assert!(matches!(
                editor.hover_at(2),
                Some((HoverInfo::Command(_), _))
            ));
            editor.emit_redis_value_requests(cx);
            assert!(catalog.is_pending(&request));
            assert!(catalog.take_queued().is_none(), "handed to the app once");
            editor.hover_info = Some((card, span));
        });
        catalog.request_finished(&request);
        let ready = KeyDetail::Ready(Arc::new(KeyPeek {
            kind: "hash".into(),
            length: Some(2),
            ..KeyPeek::default()
        }));
        catalog.set_key_detail("0", "user:1", ready.clone());
        view.update(cx, |editor, cx| {
            editor.refresh_redis_key_hover(cx);
            let (card, _) = editor.hover_info.clone().expect("still showing");
            assert_eq!(card, key_card("user:1", &ready));
        });
    }

    #[gpui::test]
    fn a_field_slot_fills_the_open_popup_when_the_lookup_answers(cx: &mut gpui::TestAppContext) {
        use sqlly_intel::redis_complete::{ContentKind, ValueCatalog};
        use sqlly_lang::sqlmodel::DatabaseType;

        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        let catalog = Arc::new(ValueCatalog::new());
        let context = Arc::new(crate::app::RedisCompletionContext {
            values: catalog.clone(),
            ..Default::default()
        });
        view.update(cx, |editor, cx| {
            editor.set_database_type(DatabaseType::Redis, cx);
            editor.set_redis_completion(context.clone(), cx);
            editor.set_text("HGET user:1 ", cx);
            editor.place_cursor(editor.content.len(), cx);
            editor.trigger_completions_with_kind(
                super::super::IntelliSenseTriggerKind::AutomaticTyping,
                false,
                cx,
            );
            assert!(editor.completions.is_empty());
        });
        catalog.set_contents("0", "user:1", ContentKind::HashField, vec!["name".into()]);
        view.update(cx, |editor, cx| {
            editor.refresh_redis_completion(&context, cx);
            let labels: Vec<&str> = editor
                .completions
                .iter()
                .map(|i| i.label.as_str())
                .collect();
            assert_eq!(labels, ["name"]);
        });
    }

    #[gpui::test]
    fn feedback_leaves_out_hash_fields_and_set_members(cx: &mut gpui::TestAppContext) {
        use sqlly_intel::redis_complete::{ContentKind, ValueCatalog};
        use sqlly_lang::sqlmodel::DatabaseType;

        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        let catalog = Arc::new(ValueCatalog::new());
        let context = Arc::new(crate::app::RedisCompletionContext {
            values: catalog.clone(),
            ..Default::default()
        });
        for (line, key, kind, value) in [
            (
                "HGET user:1 ",
                "user:1",
                ContentKind::HashField,
                "nick-of-ann",
            ),
            ("SREM team:1 ", "team:1", ContentKind::SetMember, "ann@home"),
        ] {
            catalog.set_contents("0", key, kind, vec![value.into()]);
            view.update(cx, |editor, cx| {
                editor.set_database_type(DatabaseType::Redis, cx);
                editor.set_redis_completion(context.clone(), cx);
                editor.set_text(line, cx);
                editor.place_cursor(editor.content.len(), cx);
                editor.trigger_completions_with_kind(
                    super::super::IntelliSenseTriggerKind::AutomaticTyping,
                    false,
                    cx,
                );
            });
            super::super::tests::feedback_without_values(&view, cx, &[value]);
        }
    }
}
