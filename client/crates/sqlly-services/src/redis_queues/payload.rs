//! What a job carries, shown without running any of it. JSON is laid out with
//! its values hidden until asked; Python pickles are recognised and never
//! opened, because loading one can run code.

use std::io::Read;

use base64::Engine as _;

use super::json;
use crate::masking::{MASKED, MaskingRules, should_mask};
use sqlly_core::MaskingOverrides;

/// Text larger than this is not fetched or laid out.
pub const MAX_BYTES: usize = 1024 * 1024;
/// A compressed value may not grow past this.
const MAX_INFLATED: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Payload {
    #[default]
    None,
    Json(String),
    /// Text that is not JSON.
    Text(String),
    /// A Python pickle of this many bytes.
    Pickle(usize),
    /// Bytes in a form this tool does not read.
    Binary(usize),
    /// Too large to load.
    TooLarge(usize),
}

impl Payload {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.is_empty() {
            return Self::None;
        }
        if bytes.len() > MAX_BYTES {
            return Self::TooLarge(bytes.len());
        }
        if is_pickle(&bytes) {
            return Self::Pickle(bytes.len());
        }
        match String::from_utf8(bytes) {
            Ok(text) if json::is_valid(&text) => Self::Json(text),
            Ok(text) => Self::Text(text),
            Err(e) => Self::Binary(e.into_bytes().len()),
        }
    }

    /// The payload's text. Until `reveal`, no value is in it; after, a value
    /// under a name the masking rules cover still is not.
    pub fn text(
        &self,
        reveal: bool,
        rules: &MaskingRules,
        own: &MaskingOverrides,
    ) -> Option<String> {
        match self {
            Self::Json(text) => json::render(text, |key| {
                reveal && !key.is_some_and(|key| should_mask(rules, own, key, None))
            }),
            Self::Text(text) if reveal => Some(text.clone()),
            Self::Text(_) => Some(MASKED.to_string()),
            _ => None,
        }
    }

    pub fn hides_values(&self) -> bool {
        matches!(self, Self::Json(_) | Self::Text(_))
    }
}

/// Protocol 2 and later start with the PROTO opcode and end with STOP.
/// Protocols 0 and 1 have no mark, but Celery and RQ never write them.
fn is_pickle(bytes: &[u8]) -> bool {
    matches!(bytes, [0x80, 2..=5, .., b'.'])
}

/// Undo zlib, up to a limit. `None` when it is not zlib or grows past it.
pub fn inflate(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(bytes)
        .take(MAX_INFLATED + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() as u64 <= MAX_INFLATED).then_some(out)
}

pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()
}

/// A stack trace with its frames kept and its messages hidden: a message can
/// quote the data the job worked on, a frame is source code.
pub fn mask_trace(trace: &str) -> String {
    let mut after_file = false;
    trace
        .lines()
        .map(|line| {
            let body = line.trim_start();
            let is_file = body.starts_with("File \"");
            // JavaScript `at f (x.js:1:2)`, Ruby `app/x.rb:12:in 'f'`, Python
            // `File "x.py", line 1, in f` and the source line under it.
            let keep = body.is_empty()
                || is_file
                || is_js_frame(body)
                || is_ruby_frame(body)
                || body == "Traceback (most recent call last):"
                || (after_file && line.starts_with("    "));
            after_file = is_file;
            if keep {
                return line.to_string();
            }
            match body.split_once(": ") {
                Some((name, _)) if is_type_name(name) => format!("{name}: {MASKED}"),
                _ if is_type_name(body) => body.to_string(),
                _ => MASKED.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `at name (place:line:column)` or `at place:line:column`.
fn is_js_frame(body: &str) -> bool {
    body.strip_prefix("at ").is_some_and(|rest| {
        let place = rest.trim_end_matches(')');
        place.ends_with("<anonymous>")
            || place.ends_with("native")
            || (place.matches(':').count() >= 2
                && place
                    .rsplit(':')
                    .take(2)
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
    })
}

fn is_ruby_frame(body: &str) -> bool {
    body.split_once(".rb:").is_some_and(|(path, rest)| {
        !path.contains(' ') && rest.starts_with(|c: char| c.is_ascii_digit())
    })
}

/// `TypeError`, `app.errors.Declined`, `Net::ReadTimeout`: an error's type.
fn is_type_name(text: &str) -> bool {
    let last = text.rsplit(['.', ':']).next().unwrap_or_default();
    last.starts_with(|c: char| c.is_ascii_uppercase())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':'))
        && [
            "Error",
            "Exception",
            "Timeout",
            "Warning",
            "Exit",
            "Interrupt",
        ]
        .iter()
        .any(|end| last.ends_with(end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pickle_is_named_and_never_shown() {
        let pickle = b"\x80\x04\x95\x10\x00\x00\x00cos\nsystem\n.".to_vec();
        let payload = Payload::from_bytes(pickle.clone());
        assert_eq!(payload, Payload::Pickle(pickle.len()));
        assert_eq!(
            payload.text(true, &MaskingRules::default(), &MaskingOverrides::default()),
            None
        );
    }

    #[test]
    fn values_stay_hidden_until_asked_and_rules_still_apply_after() {
        let rules = MaskingRules {
            enabled: true,
            ..Default::default()
        };
        let own = MaskingOverrides {
            include: vec![sqlly_core::MaskRule {
                pattern: "ssn".into(),
                scope: sqlly_core::RuleScope::ColumnName,
            }],
            ..Default::default()
        };
        let payload = Payload::from_bytes(br#"{"city":"Oslo","ssn":"123"}"#.to_vec());
        let hidden = payload.text(false, &rules, &own).unwrap();
        assert!(!hidden.contains("Oslo") && !hidden.contains("123"));
        let shown = payload.text(true, &rules, &own).unwrap();
        assert!(shown.contains("Oslo") && !shown.contains("123"), "{shown}");
        let text = Payload::from_bytes(b"ann@x.org".to_vec());
        assert_eq!(text.text(false, &rules, &own).unwrap(), MASKED);
    }

    #[test]
    fn traces_keep_frames_and_lose_messages() {
        let js = "TypeError: no user ann@x.org\nsecond line 4111\n    at run (/app/a.js:3:9)\n  at the bank of ann";
        let masked = mask_trace(js);
        assert!(masked.contains("at run (/app/a.js:3:9)") && masked.contains("TypeError"));
        assert!(
            !masked.contains("ann") && !masked.contains("4111"),
            "{masked}"
        );
        let py = "Traceback (most recent call last):\n  File \"/app/t.py\", line 3, in f\n    raise ValueError(x)\nValueError: ann";
        let masked = mask_trace(py);
        assert!(masked.contains("raise ValueError(x)") && masked.ends_with("ValueError: [masked]"));
        let ruby = "app/jobs/mail.rb:12:in 'perform'\nann said no";
        assert_eq!(
            mask_trace(ruby),
            format!("app/jobs/mail.rb:12:in 'perform'\n{MASKED}")
        );
        assert_eq!(mask_trace("Ann: 4111"), MASKED);
        assert_eq!(mask_trace("at 4111"), MASKED);
        assert_eq!(
            mask_trace("Net::ReadTimeout: ann"),
            "Net::ReadTimeout: [masked]"
        );
    }

    #[test]
    fn inflating_stops_at_the_limit() {
        use std::io::Write;
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(&vec![0u8; MAX_INFLATED as usize + 10])
            .unwrap();
        assert_eq!(inflate(&encoder.finish().unwrap()), None);
        assert_eq!(inflate(b"not zlib"), None);
    }
}
