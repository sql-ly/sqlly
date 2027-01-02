//! The message's Markdown in the forms chat and mail understand. Parsing
//! goes through the report parser, which drops raw HTML and unsafe links, so
//! a value from a table cannot add markup to a message.

use crate::report::markdown::{Inline, MdBlock, plain};
use crate::report::text::html_escape;

/// A table as aligned text, for places without tables.
fn text_table(header: &[Vec<Inline>], rows: &[Vec<Vec<Inline>>]) -> String {
    const WIDEST: usize = 40;
    let cell = |content: &Vec<Inline>| -> String {
        let text = plain(content);
        if text.chars().count() > WIDEST {
            text.chars().take(WIDEST - 1).chain(['…']).collect()
        } else {
            text
        }
    };
    let lines: Vec<Vec<String>> = std::iter::once(header.iter().map(cell).collect())
        .chain(rows.iter().map(|row| row.iter().map(cell).collect()))
        .collect();
    let columns = lines.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            lines
                .iter()
                .filter_map(|line| line.get(c))
                .map(|text| text.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        let padded: Vec<String> = line
            .iter()
            .zip(&widths)
            .map(|(text, width)| format!("{text:<width$}"))
            .collect();
        out.push_str(padded.join("  ").trim_end());
        out.push('\n');
        if index == 0 {
            let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            out.push_str(&rule.join("  "));
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

pub(super) fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn slack_inline(content: &[Inline]) -> String {
    let mut out = String::new();
    for part in content {
        match part {
            Inline::Text(text) => out.push_str(&slack_escape(text)),
            Inline::Strong(inner) => out.push_str(&format!("*{}*", slack_inline(inner))),
            Inline::Emphasis(inner) => out.push_str(&format!("_{}_", slack_inline(inner))),
            Inline::Strike(inner) => out.push_str(&format!("~{}~", slack_inline(inner))),
            Inline::Code(text) => out.push_str(&format!("`{}`", slack_escape(text))),
            Inline::Link { url, content } => out.push_str(&format!(
                "<{}|{}>",
                slack_escape(url).replace('|', "%7C"),
                slack_escape(&plain(content)).replace('|', "/")
            )),
            Inline::Image { alt, .. } => out.push_str(&slack_escape(alt)),
            Inline::Break => out.push('\n'),
        }
    }
    out
}

/// A code block: three backticks inside would end it early.
fn slack_code(text: &str) -> String {
    format!("```\n{}\n```", slack_escape(text).replace("```", "'''"))
}

/// Slack's own markup, one string per block.
pub(super) fn slack(blocks: &[MdBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|block| {
            Some(match block {
                MdBlock::Paragraph(content) => slack_inline(content),
                MdBlock::Heading { content, .. } => {
                    format!("*{}*", slack_escape(&plain(content)))
                }
                MdBlock::List {
                    ordered,
                    start,
                    items,
                } => items
                    .iter()
                    .zip(*start..)
                    .map(|(item, number)| {
                        let bullet = if *ordered {
                            format!("{number}.")
                        } else {
                            "•".to_string()
                        };
                        format!("{bullet} {}", slack(&item.blocks).join("\n"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                MdBlock::Quote(inner) => slack(inner)
                    .join("\n")
                    .lines()
                    .map(|line| format!("> {line}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                MdBlock::Code { text, .. } => slack_code(text),
                MdBlock::Table { header, rows, .. } => slack_code(&text_table(header, rows)),
                MdBlock::Rule => return None,
            })
        })
        .collect()
}

/// Plain text for the mail part without HTML.
pub(super) fn text(blocks: &[MdBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| {
            Some(match block {
                MdBlock::Paragraph(content) | MdBlock::Heading { content, .. } => plain(content),
                MdBlock::List { items, .. } => items
                    .iter()
                    .map(|item| format!("- {}", text(&item.blocks)))
                    .collect::<Vec<_>>()
                    .join("\n"),
                MdBlock::Quote(inner) => text(inner),
                MdBlock::Code { text, .. } => text.clone(),
                MdBlock::Table { header, rows, .. } => text_table(header, rows),
                MdBlock::Rule => return None,
            })
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn html_inline(content: &[Inline]) -> String {
    let mut out = String::new();
    for part in content {
        match part {
            Inline::Text(text) => out.push_str(&html_escape(text)),
            Inline::Strong(inner) => out.push_str(&format!("<b>{}</b>", html_inline(inner))),
            Inline::Emphasis(inner) => out.push_str(&format!("<i>{}</i>", html_inline(inner))),
            Inline::Strike(inner) => out.push_str(&format!("<s>{}</s>", html_inline(inner))),
            Inline::Code(text) => out.push_str(&format!("<code>{}</code>", html_escape(text))),
            Inline::Link { url, content } => out.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                html_escape(url),
                html_inline(content)
            )),
            Inline::Image { alt, .. } => out.push_str(&html_escape(alt)),
            Inline::Break => out.push_str("<br>"),
        }
    }
    out
}

/// HTML with inline styles only: mail programs drop style sheets.
pub(super) fn html(blocks: &[MdBlock]) -> String {
    const CELL: &str = "border:1px solid #d0d0d0;padding:4px 8px;text-align:left";
    let mut out = String::new();
    for block in blocks {
        match block {
            MdBlock::Paragraph(content) => {
                out.push_str(&format!("<p>{}</p>\n", html_inline(content)));
            }
            MdBlock::Heading { content, .. } => {
                out.push_str(&format!("<h3>{}</h3>\n", html_inline(content)));
            }
            MdBlock::List { ordered, items, .. } => {
                let tag = if *ordered { "ol" } else { "ul" };
                out.push_str(&format!("<{tag}>"));
                for item in items {
                    out.push_str(&format!("<li>{}</li>", html(&item.blocks)));
                }
                out.push_str(&format!("</{tag}>\n"));
            }
            MdBlock::Quote(inner) => {
                out.push_str(&format!("<blockquote>{}</blockquote>\n", html(inner)));
            }
            MdBlock::Code { text, .. } => {
                out.push_str(&format!("<pre>{}</pre>\n", html_escape(text)));
            }
            MdBlock::Table { header, rows, .. } => {
                out.push_str("<table style=\"border-collapse:collapse\"><tr>");
                for cell in header {
                    out.push_str(&format!("<th style=\"{CELL}\">{}</th>", html_inline(cell)));
                }
                out.push_str("</tr>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str(&format!("<td style=\"{CELL}\">{}</td>", html_inline(cell)));
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</table>\n");
            }
            MdBlock::Rule => out.push_str("<hr>\n"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::markdown::parse;

    const HOSTILE: &str = "Hi <!channel> **there**\n\n| name | total |\n| --- | --- |\n| \\<script\\>x | 5 |\n| ```` ```oops ```` | 6 |\n";

    #[test]
    fn values_cannot_ping_a_channel_or_leave_the_code_block() {
        let text = slack(&parse(HOSTILE).blocks).join("\n");
        assert!(!text.contains("<!channel>"), "{text}");
        assert!(text.contains("*there*"));
        assert!(text.contains("&lt;script&gt;x"), "{text}");
        assert_eq!(text.matches("```").count(), 2, "{text}");
    }

    #[test]
    fn mail_html_escapes_values() {
        let page = html(&parse(HOSTILE).blocks);
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&lt;script&gt;x"), "{page}");
        assert!(page.contains("<b>there</b>"));
    }

    #[test]
    fn plain_tables_line_up() {
        let table = text(&parse("| a | total |\n| --- | --- |\n| long name | 5 |\n").blocks);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0].find("total"), lines[2].find('5'));
    }
}
