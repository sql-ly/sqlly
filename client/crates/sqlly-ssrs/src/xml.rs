//! Bounded XML reading for untrusted definitions, and escaping for writing.

use roxmltree::{Document, Node, ParsingOptions};

use crate::error::{Result, SsrsError};
use crate::say;

/// Real definitions with embedded images reach tens of megabytes.
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024 * 1024;
/// A full catalog listing of a very large server.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
const MAX_DEPTH: usize = 512;
const MAX_NODES: u32 = 8_000_000;

/// XML bytes as text: UTF-8, or UTF-16 with a byte order mark, which Report
/// Builder and older tools both produce.
pub fn decode(bytes: &[u8]) -> Result<String> {
    let utf16 = |bytes: &[u8], read: fn([u8; 2]) -> u16| {
        if !bytes.len().is_multiple_of(2) {
            return Err(SsrsError::Invalid(say!(
                "errors.utf16_short",
                "the UTF-16 file is cut short"
            )));
        }
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(read).collect();
        String::from_utf16(&units)
            .map_err(|_| SsrsError::Invalid(say!("errors.utf16", "the file is not valid UTF-16")))
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => decode_utf8(rest),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => decode_utf8(bytes),
    }
}

fn decode_utf8(bytes: &[u8]) -> Result<String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        SsrsError::Invalid(say!(
            "errors.text_encoding",
            "the file is not valid UTF-8 or UTF-16 text"
        ))
    })
}

/// Parses with no DTD (so no entities, external or expanding), a node limit
/// and a depth limit. The depth is checked first because the tree builder and
/// anything walking the tree may recurse.
pub fn parse(text: &str, max_bytes: usize) -> Result<Document<'_>> {
    if text.len() > max_bytes {
        return Err(SsrsError::Invalid(say!(
            "errors.xml_too_large",
            "the XML is {size} MB, over the {limit} MB limit",
            size = text.len() / (1024 * 1024),
            limit = max_bytes / (1024 * 1024)
        )));
    }
    check_depth(text)?;
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(text, options).map_err(|error| match error {
        roxmltree::Error::DtdDetected => SsrsError::Invalid(say!(
            "errors.xml_dtd",
            "the XML has a DTD, which is not allowed in a definition"
        )),
        other => SsrsError::Invalid(say!(
            "errors.xml_unreadable",
            "the XML cannot be read: {detail}",
            detail = other.to_string()
        )),
    })
}

fn check_depth(text: &str) -> Result<()> {
    let mut depth = 0usize;
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        let skip_to = |rest: &str, end: &str| rest.find(end).map(|i| i + end.len());
        let next = if rest.starts_with("<!--") {
            skip_to(rest, "-->")
        } else if rest.starts_with("<![CDATA[") {
            skip_to(rest, "]]>")
        } else if rest.starts_with("<?") {
            skip_to(rest, "?>")
        } else if rest.starts_with("</") {
            depth = depth.saturating_sub(1);
            skip_to(rest, ">")
        } else {
            let end = tag_end(rest);
            if let Some(end) = end
                && !rest[..end].ends_with("/>")
            {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(SsrsError::Invalid(say!(
                        "errors.xml_too_deep",
                        "the XML is nested more than {limit} levels deep",
                        limit = MAX_DEPTH
                    )));
                }
            }
            end
        };
        match next {
            Some(next) => rest = &rest[next..],
            // Unterminated: the parser reports it properly.
            None => return Ok(()),
        }
    }
    Ok(())
}

/// End of a start tag, skipping `>` inside quoted attribute values.
fn tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (i, b) in tag.bytes().enumerate() {
        match (quote, b) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// First child element by local name, whatever its namespace: the schema year
/// is part of the namespace, so matching it would tie this to one version.
pub fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

pub fn children<'a, 'i: 'a>(
    node: Node<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    node.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == name)
}

/// All text directly inside an element, CDATA included.
pub fn text(node: Node<'_, '_>) -> String {
    node.children()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect()
}

pub fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    child(node, name).map(text)
}

pub fn child_bool(node: Node<'_, '_>, name: &str) -> bool {
    child_text(node, name).is_some_and(|t| is_true(&t))
}

pub fn is_true(text: &str) -> bool {
    let text = text.trim();
    text.eq_ignore_ascii_case("true") || text == "1"
}

/// Escapes text for element content and attribute values, and drops the
/// characters XML 1.0 cannot hold at all.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Kept as references so attribute and line-end normalization
            // cannot change a value.
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// `<name>text</name>`.
pub fn element(name: &str, text: &str) -> String {
    format!("<{name}>{}</{name}>", escape(text))
}

/// Children of `node` as XML with local names only and no attributes. Enough
/// for schedule definitions, which use neither.
pub fn inner_xml_plain(node: Node<'_, '_>) -> String {
    let mut out = String::new();
    write_plain(node, &mut out, 0);
    out
}

fn write_plain(node: Node<'_, '_>, out: &mut String, depth: usize) {
    if depth > 32 {
        return;
    }
    for child in node.children() {
        if child.is_element() {
            let name = child.tag_name().name();
            out.push_str(&format!("<{name}>"));
            write_plain(child, out, depth + 1);
            out.push_str(&format!("</{name}>"));
        } else if let Some(text) = child.text().filter(|_| child.is_text())
            && !text.trim().is_empty()
        {
            out.push_str(&escape(text.trim()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_doctype_and_entities() {
        let bomb =
            r#"<!DOCTYPE a [<!ENTITY x "y"><!ENTITY f SYSTEM "file:///etc/passwd">]><a>&f;</a>"#;
        let error = parse(bomb, 1000).unwrap_err().to_string();
        assert!(error.contains("DTD"), "{error}");
    }

    #[test]
    fn refuses_deep_nesting_without_overflowing() {
        let deep = "<a>".repeat(200_000);
        assert!(
            parse(&deep, MAX_DEFINITION_BYTES)
                .unwrap_err()
                .to_string()
                .contains("levels deep")
        );
        // Siblings, comments, CDATA and `>` in attributes do not count.
        let wide = format!(
            "<r>{}</r>",
            "<a b='x>y'/><!-- <z> --><![CDATA[<q>]]>".repeat(2000)
        );
        assert!(parse(&wide, MAX_DEFINITION_BYTES).is_ok());
    }

    #[test]
    fn refuses_oversized_input() {
        assert!(parse("<a>xxxxxxxxxx</a>", 5).is_err());
    }

    #[test]
    fn decodes_the_encodings_report_tools_write() {
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("<a>é</a>".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode(&le).unwrap(), "<a>é</a>");
        assert_eq!(decode(b"\xEF\xBB\xBF<a/>").unwrap(), "<a/>");
        assert!(decode(&[0xFF, 0xFE, 0x41]).is_err());
        assert!(decode(&[0xC3, 0x28]).is_err());
    }

    #[test]
    fn escaping_round_trips() {
        let value = "a<b>&\"c\"\r\nd\u{1}";
        let doc = element("v", value);
        let parsed = parse(&doc, 1000).unwrap();
        assert_eq!(text(parsed.root_element()), "a<b>&\"c\"\r\nd");
    }
}
