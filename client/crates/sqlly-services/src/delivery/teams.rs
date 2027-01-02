//! Teams: a Workflows webhook that takes an Adaptive Card. Cards cannot
//! carry files, and one message holds at most 28 KB.

use serde_json::{Value, json};

use super::webhook::post;
use super::{Failed, Message, layout, secret};
use crate::report::markdown::{self, Inline, MdBlock, plain};

/// Teams refuses more than 28 KB; this leaves room for the envelope.
const MAX_BYTES: usize = 26_000;

/// Text blocks read some Markdown, so values are escaped.
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '_' | '[' | ']' | '`' | '#' | '~') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn block(text: &str) -> Value {
    json!({"type": "TextBlock", "text": literal(text), "wrap": true})
}

fn row(cells: &[Vec<Inline>], bold: bool) -> Value {
    let cells: Vec<Value> = cells
        .iter()
        .map(|cell| {
            let mut item = block(&plain(cell));
            if bold {
                item["weight"] = json!("bolder");
            }
            json!({"type": "TableCell", "items": [item]})
        })
        .collect();
    json!({"type": "TableRow", "cells": cells})
}

/// The card with at most `rows` rows of each table.
fn card(message: &Message, blocks: &[MdBlock], rows: usize) -> Value {
    let mut body = vec![json!({
        "type": "TextBlock",
        "text": literal(&message.title),
        "size": "large",
        "weight": "bolder",
        "wrap": true,
    })];
    for part in blocks {
        match part {
            MdBlock::Table {
                header, rows: all, ..
            } => {
                let columns: Vec<Value> = header.iter().map(|_| json!({"width": 1})).collect();
                let shown: Vec<Value> = std::iter::once(row(header, true))
                    .chain(all.iter().take(rows).map(|cells| row(cells, false)))
                    .collect();
                body.push(json!({
                    "type": "Table",
                    "columns": columns,
                    "rows": shown,
                    "firstRowAsHeader": true,
                }));
                if all.len() > rows {
                    body.push(block(&format!(
                        "Showing {rows} of {} rows; the rest does not fit in a Teams message.",
                        all.len()
                    )));
                }
            }
            other => {
                let text = layout::text(std::slice::from_ref(other));
                if !text.is_empty() {
                    body.push(block(&text));
                }
            }
        }
    }
    if !message.attachments.is_empty() {
        let names: Vec<&str> = message
            .attachments
            .iter()
            .map(|a| a.file_name.as_str())
            .collect();
        body.push(block(&format!(
            "Not attached: {}. A Teams webhook cannot carry files.",
            names.join(", ")
        )));
    }
    let mut content = json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.5",
        "msteams": {"width": "Full"},
        "body": body,
    });
    if let Some(link) = message
        .link
        .as_deref()
        .and_then(crate::report::text::safe_link)
    {
        content["actions"] = json!([{"type": "Action.OpenUrl", "title": "Open", "url": link}]);
    }
    json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "contentUrl": null,
            "content": content,
        }],
    })
}

/// The largest card that fits: first fewer rows, then no body at all.
fn payload(message: &Message) -> Value {
    let blocks = markdown::parse(&message.markdown).blocks;
    for rows in [100, 50, 20, 10, 5, 0] {
        let whole = card(message, &blocks, rows);
        if whole.to_string().len() <= MAX_BYTES {
            return whole;
        }
    }
    let short = Message {
        title: message.title.chars().take(200).collect(),
        markdown: String::new(),
        link: message.link.clone().filter(|link| link.len() < 2_000),
        attachments: Vec::new(),
    };
    let note = markdown::parse("The result is too long for a Teams message.").blocks;
    card(&short, &note, 0)
}

pub(super) async fn send(saved: &str, message: &Message) -> Result<(), Failed> {
    let endpoint = secret::endpoint(saved)?;
    post(&endpoint.url, &payload(message), endpoint.allow_private).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: usize) -> Message {
        let mut markdown = "| name | total |\n| --- | --- |\n".to_string();
        for i in 0..rows {
            markdown.push_str(&format!("| customer number {i} | {i} |\n"));
        }
        Message {
            title: "Orders".into(),
            markdown,
            ..Message::default()
        }
    }

    #[test]
    fn a_large_table_is_cut_to_fit_and_says_so() {
        let small = payload(&table(3)).to_string();
        assert!(!small.contains("Showing"), "{small}");
        let large = payload(&table(300)).to_string();
        assert!(large.len() <= MAX_BYTES);
        assert!(large.contains("of 300 rows"), "{large}");
    }

    #[test]
    fn text_that_cannot_fit_still_sends_a_message() {
        let huge = Message {
            title: "Orders".into(),
            markdown: "x".repeat(100_000),
            ..Message::default()
        };
        let sent = payload(&huge).to_string();
        assert!(sent.len() <= MAX_BYTES);
        assert!(sent.contains("too long for a Teams message"));
    }

    #[test]
    fn values_stay_literal() {
        let message = Message {
            title: "[click](https://evil.example)".into(),
            ..Message::default()
        };
        let sent = payload(&message);
        let title = &sent["attachments"][0]["content"]["body"][0]["text"];
        assert_eq!(title, "\\[click\\](https://evil.example)");
    }
}
